use crate::client::Client;
use crate::watcher::{self, Msg};
use krab_controllers::util::{name, s};
use krab_runtime::native::net::{Subnet, Subnet6};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::net::Ipv6Addr;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio::sync::{mpsc, watch};

pub const PUBKEY: &str = "krab.io/wg-pubkey";
pub const ENDPOINT: &str = "krab.io/wg-endpoint";

#[derive(Clone)]
pub struct Opts {
    pub cluster_subnet: Subnet,
    pub local_subnet: Subnet,
    pub cluster6: Option<Subnet6>,
    pub local6: Option<Subnet6>,
    pub iface: String,
    pub port: u16,
    pub endpoint: Option<String>,
    pub dir: PathBuf,
    pub node: String,
    pub node_ip: String,
}

#[derive(Debug, PartialEq, Eq, Clone)]
pub struct Peer {
    pub key: String,
    pub endpoint: String,
    pub cidr: String,
    pub cidr6: String,
    pub src: String,
}

#[cfg(test)]
thread_local! {
    pub(crate) static TEST_BIN_PATH: std::cell::RefCell<Option<PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

pub(crate) async fn run_cmd(prog: &str, args: &[&str], stdin: Option<&[u8]>) -> io::Result<String> {
    let mut cmd = Command::new(prog);
    #[cfg(test)]
    if let Some(dir) = TEST_BIN_PATH.with(|p| p.borrow().clone()) {
        cmd.env("PATH", dir);
    }
    cmd.args(args)
        .kill_on_drop(true)
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd
        .spawn()
        .map_err(|e| io::Error::new(e.kind(), format!("{prog}: {e}")))?;
    if let (Some(data), Some(mut si)) = (stdin, child.stdin.take()) {
        si.write_all(data).await?;
    }
    let out = child.wait_with_output().await?;
    if !out.status.success() {
        return Err(io::Error::other(format!(
            "{prog} {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

pub fn peers_from_nodes(nodes: &BTreeMap<String, Value>, me: &str, port: u16) -> Vec<Peer> {
    let mut out: Vec<Peer> = Vec::new();
    for (n, node) in nodes {
        if n == me {
            continue;
        }
        let key = s(
            node,
            &format!("/metadata/annotations/{}", PUBKEY.replace('/', "~1")),
        );
        let cidr = s(node, "/spec/podCIDR");
        if key.is_empty() || cidr.is_empty() {
            continue;
        }
        let cidr6 = node["spec"]["podCIDRs"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter(|c| *c != cidr)
            .find_map(|c| {
                let address = c.split_once('/').map(|(a, _)| a).unwrap_or(c);
                if address.parse::<Ipv6Addr>().is_err() {
                    return None;
                }
                if Subnet6::parse(c).is_some() {
                    Some(c.to_string())
                } else {
                    eprintln!(
                        "krab-agent: wireguard: node {n} has a non-canonical pod IPv6 CIDR {c:?}, ignoring it"
                    );
                    None
                }
            })
            .unwrap_or_default();
        let ips: Vec<&str> = node["status"]["addresses"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|a| a["type"] == "InternalIP")
            .filter_map(|a| a["address"].as_str())
            .collect();
        let src = ips
            .iter()
            .copied()
            .find(|a| a.parse::<std::net::Ipv4Addr>().is_ok())
            .unwrap_or("")
            .to_string();
        let endpoint = match s(
            node,
            &format!("/metadata/annotations/{}", ENDPOINT.replace('/', "~1")),
        ) {
            "" => {
                let ip = ips
                    .iter()
                    .copied()
                    .find(|a| a.parse::<std::net::Ipv4Addr>().is_ok())
                    .or_else(|| ips.first().copied())
                    .unwrap_or("");
                if ip.is_empty() {
                    continue;
                }
                socket_addr(ip, port)
            }
            e => e.to_string(),
        };
        if out
            .iter()
            .any(|p| p.key == key || p.cidr == cidr || (!cidr6.is_empty() && p.cidr6 == cidr6))
        {
            eprintln!(
                "krab-agent: wireguard: node {n} repeats the key or pod CIDR of another node, ignoring it"
            );
            continue;
        }
        out.push(Peer {
            key: key.to_string(),
            endpoint,
            cidr: cidr.to_string(),
            cidr6,
            src,
        });
    }
    out
}

pub fn apply_pins(
    nodes: &mut BTreeMap<String, Value>,
    pins: &mut BTreeMap<String, String>,
    me: &str,
) -> bool {
    let ptr = format!("/metadata/annotations/{}", PUBKEY.replace('/', "~1"));
    let mut changed = false;
    for (n, node) in nodes.iter_mut() {
        if n == me {
            continue;
        }
        let key = s(node, &ptr).to_string();
        if key.is_empty() {
            continue;
        }
        match pins.get(n) {
            None => {
                pins.insert(n.clone(), key);
                changed = true;
            }
            Some(pinned) if *pinned != key => {
                eprintln!(
                    "krab-agent: wireguard: node {n} announced a different public key, keeping the pinned one (remove its entry from wg-pins.json to accept the new key)"
                );
                node["metadata"]["annotations"][PUBKEY] = json!(pinned);
            }
            Some(_) => {}
        }
    }
    changed
}

fn load_pins(path: &std::path::Path) -> BTreeMap<String, String> {
    std::fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

fn key_ok(k: &str) -> bool {
    k.len() == 44
        && k.ends_with('=')
        && k.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='))
}

fn socket_addr(ip: &str, port: u16) -> String {
    if ip.parse::<std::net::Ipv6Addr>().is_ok() {
        format!("[{ip}]:{port}")
    } else {
        format!("{ip}:{port}")
    }
}

fn endpoint_ok(e: &str) -> bool {
    e.parse::<std::net::SocketAddr>().is_ok()
}

fn cidr_ok(c: &str) -> bool {
    c.split_once('/').is_some_and(|(a, p)| {
        a.parse::<std::net::Ipv4Addr>().is_ok() && p.parse::<u8>().is_ok_and(|p| p <= 32)
    })
}

fn peer_cidr_ok(cidr: &str, cluster: Subnet, local: Subnet) -> bool {
    Subnet::parse_pod(cidr).is_ok_and(|peer| {
        peer.prefix >= cluster.prefix
            && cluster.contains(peer.base.into())
            && !local.overlaps(&peer)
    })
}

/// A peer's pod IPv6 CIDR may only be routed when the operator configured
/// both ends of the supernet (`--cluster-cidr6` and this node's
/// `--native-pod6-cidr`): inside the cluster, no wider than the cluster, and
/// never overlapping the node's own pod subnet.
fn peer_cidr6_ok(cidr6: &str, cluster: Subnet6, local: Subnet6) -> bool {
    Subnet6::parse(cidr6).is_some_and(|peer| {
        peer.prefix >= cluster.prefix
            && cluster.contains(Ipv6Addr::from(peer.base))
            && !local.overlaps(&peer)
    })
}

/// Without both configured supernets the v6 routes would hijack traffic the
/// operator did not ask to carry, and an out-of-cluster or self-overlapping
/// peer subnet would blackhole or loop the mesh. Drop those routes so the
/// tunnel stays v4-only for that peer, exactly as before the flag existed.
fn gate_v6(peers: &mut [Peer], cluster6: Option<Subnet6>, local6: Option<Subnet6>) {
    let keep = match (cluster6, local6) {
        (Some(c), Some(l)) => Some((c, l)),
        _ => None,
    };
    for p in peers {
        if !p.cidr6.is_empty() && !keep.is_some_and(|(c, l)| peer_cidr6_ok(&p.cidr6, c, l)) {
            p.cidr6.clear();
        }
    }
}

fn rp_filter_path(dev: &str) -> PathBuf {
    std::path::Path::new("/proc/sys/net/ipv4/conf")
        .join(dev)
        .join("rp_filter")
}

fn rp_state_path(dir: &std::path::Path) -> PathBuf {
    dir.join("wg-rp-filter.json")
}

/// Strict `rp_filter` is the effective value of `all` and the incoming
/// device. A node-IP flow arriving decrypted on the tunnel is rejected
/// before netfilter ever sees it because its reverse route leaves on the
/// default interface, which breaks the [Conformance] "node-pod
/// communication" checks. Record the value unless the tunnel already runs
/// relaxed or the agent already owns it, so a crash mid-session never
/// buries the operator's own setting under ours.
fn should_record_rp(current: &str, already_saved: bool) -> bool {
    current.trim() != "0" && !already_saved
}

/// Return the previous value only while the tunnel's `0` is still there;
/// if the operator changed it meanwhile, their value wins.
fn should_restore_rp(current: &str) -> bool {
    current.trim() == "0"
}

/// WireGuard already authenticates every inner source through each peer's
/// cryptographically verified allowed-ips whitelist, a strictly stronger
/// anti-spoofing check than `rp_filter`, while the tunnel's routes are
/// asymmetric by design. Relax the filter for the tunnel like other CNIs
/// (ADR 0017) and restore it on teardown.
fn disable_rp_filter(iface: &str, dir: &std::path::Path) -> io::Result<()> {
    if !std::path::Path::new("/proc/sys/net/ipv4/conf").is_dir() {
        return Ok(());
    }
    let state = rp_state_path(dir);
    let mut saved: BTreeMap<String, String> = fs::read(&state)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    for dev in ["all", iface] {
        let cur = fs::read_to_string(rp_filter_path(dev))?;
        if should_record_rp(&cur, saved.contains_key(dev)) {
            saved.insert(dev.to_string(), cur.trim().to_string());
        }
    }
    crate::kubelet_api::write_private(
        &state,
        &serde_json::to_vec(&saved).map_err(io::Error::other)?,
    )?;
    for dev in saved.keys() {
        fs::write(rp_filter_path(dev), "0")?;
    }
    Ok(())
}

pub async fn setup(o: &Opts) -> io::Result<String> {
    let keyfile = o.dir.join("wg.key");
    let key = match std::fs::read_to_string(&keyfile) {
        Ok(k) if key_ok(k.trim()) => k.trim().to_string(),
        _ => {
            let k = run_cmd("wg", &["genkey"], None).await?.trim().to_string();
            std::fs::create_dir_all(&o.dir)?;
            crate::kubelet_api::write_private(&keyfile, k.as_bytes())?;
            k
        }
    };
    let public = run_cmd("wg", &["pubkey"], Some(key.as_bytes()))
        .await?
        .trim()
        .to_string();
    if run_cmd("ip", &["link", "show", &o.iface], None)
        .await
        .is_err()
    {
        run_cmd(
            "ip",
            &["link", "add", "dev", &o.iface, "type", "wireguard"],
            None,
        )
        .await?;
    }
    run_cmd(
        "wg",
        &[
            "set",
            &o.iface,
            "private-key",
            "/dev/stdin",
            "listen-port",
            &o.port.to_string(),
        ],
        Some(key.as_bytes()),
    )
    .await?;
    run_cmd("ip", &["link", "set", &o.iface, "up"], None).await?;
    disable_rp_filter(&o.iface, &o.dir)?;
    Ok(public)
}

pub async fn teardown(iface: &str, dir: &std::path::Path) {
    let state = rp_state_path(dir);
    if let Ok(b) = fs::read(&state) {
        if let Ok(m) = serde_json::from_slice::<BTreeMap<String, String>>(&b) {
            for (dev, v) in m {
                if fs::read_to_string(rp_filter_path(&dev)).is_ok_and(|c| should_restore_rp(&c)) {
                    let _ = fs::write(rp_filter_path(&dev), v);
                }
            }
        }
        let _ = fs::remove_file(&state);
    }
    let _ = run_cmd("ip", &["link", "del", iface], None).await;
}

fn apply_msg(m: Msg, nodes: &mut BTreeMap<String, Value>, pins: &mut BTreeMap<String, String>) {
    match m {
        Msg::Reset(items) => {
            *nodes = items
                .into_iter()
                .map(|n| (name(&n).to_string(), n))
                .collect();
        }
        Msg::Upsert(n) => {
            nodes.insert(name(&n).to_string(), n);
        }
        Msg::Delete(n) => {
            let n = name(&n);
            nodes.remove(n);
            pins.remove(n);
        }
        Msg::Stale => {}
    }
}

async fn current(
    iface: &str,
) -> io::Result<(BTreeSet<String>, BTreeSet<String>, BTreeSet<String>)> {
    let peers: BTreeSet<String> = run_cmd("wg", &["show", iface, "peers"], None)
        .await?
        .lines()
        .map(str::to_string)
        .collect();
    let routes: BTreeSet<String> = run_cmd("ip", &["-4", "route", "show", "dev", iface], None)
        .await?
        .lines()
        .filter_map(|l| l.split_whitespace().next())
        .filter(|c| cidr_ok(c))
        .map(str::to_string)
        .collect();
    // A kernel booted with ipv6.disable=1 fails every AF_INET6 query. An
    // unreadable v6 route table is honestly the empty set: the v4 mesh must
    // keep reconciling there, there are no v6 routes to delete, and a
    // configured v6 route still fails in the replace loop of reconcile.
    let routes6: BTreeSet<String> = run_cmd("ip", &["-6", "route", "show", "dev", iface], None)
        .await
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.split_whitespace().next())
        // The kernel keeps an fe80::/64 route on every up interface; it
        // is not a pod route and must survive reconciliation.
        .filter(|c| {
            Subnet6::parse(c).is_some_and(|n| !Ipv6Addr::from(n.base).is_unicast_link_local())
        })
        .map(str::to_string)
        .collect();
    Ok((peers, routes, routes6))
}

fn endpoint_host(endpoint: &str) -> String {
    endpoint
        .parse::<std::net::SocketAddr>()
        .map(|a| a.ip().to_string())
        .unwrap_or_default()
}

/// WireGuard treats allowed-ips as the inner source whitelist for a peer: a
/// packet whose source is not listed is dropped once decrypted, before any
/// netfilter rule can see it. Peer pod CIDRs alone drop node-originated
/// flows (the [Conformance] "node-pod communication" checks), so each peer
/// also pins its own node address.
fn allowed_ips(p: &Peer) -> String {
    let ep = endpoint_host(&p.endpoint);
    let mut out = vec![p.cidr.clone()];
    if !p.cidr6.is_empty() {
        out.push(p.cidr6.clone());
    }
    for host in [p.src.as_str(), ep.as_str()] {
        if host.is_empty()
            || host.parse::<std::net::Ipv4Addr>().is_err()
            || out.iter().any(|e| e.starts_with(&format!("{host}/")))
        {
            continue;
        }
        out.push(format!("{host}/32"));
    }
    out.join(",")
}

fn split_valid(want: &[Peer]) -> (Vec<&Peer>, Vec<&Peer>) {
    want.iter()
        .partition(|p| key_ok(&p.key) && endpoint_ok(&p.endpoint) && cidr_ok(&p.cidr))
}

/// A peer whose pod CIDR sits outside the cluster supernet or overlaps this
/// node's own subnet stays unrouted, so pods there are unreachable from here.
/// Report each such peer once, until its node annotation turns routable or
/// the peer leaves the mesh.
fn keep_routable(
    want: Vec<Peer>,
    cluster: Subnet,
    local: Subnet,
    reported: &mut BTreeSet<String>,
) -> Vec<Peer> {
    let previously = std::mem::take(reported);
    let mut out = Vec::new();
    for p in want {
        if peer_cidr_ok(&p.cidr, cluster, local) {
            out.push(p);
        } else if reported.insert(p.key.clone()) && !previously.contains(&p.key) {
            eprintln!(
                "krab-agent: wireguard: peer {} publishes pod CIDR {:?} outside the cluster \
                 mesh or overlapping this node, it stays unrouted until the node annotation \
                 is fixed",
                p.key, p.cidr
            );
        }
    }
    out
}

/// Two nodes claiming overlapping pod CIDRs split the mesh: WireGuard and
/// the kernel both send traffic to the more specific prefix, so a node that
/// annotates a prefix nested in another node's range would capture that
/// node's pod traffic. Only the widest claim keeps its route; ties go to the
/// first key. Report each loser once, until its annotation stops overlapping
/// or the peer leaves the mesh.
fn keep_disjoint(want: Vec<Peer>, reported: &mut BTreeSet<String>) -> Vec<Peer> {
    let previously = std::mem::take(reported);
    let mut order: Vec<&Peer> = want.iter().collect();
    order.sort_by_key(|p| {
        (
            Subnet::parse_pod(&p.cidr).map_or(0, |s| s.prefix),
            p.key.clone(),
        )
    });
    let mut adopted: Vec<Subnet> = Vec::new();
    let mut out = Vec::new();
    for p in order {
        let Ok(net) = Subnet::parse_pod(&p.cidr) else {
            out.push(p.clone());
            continue;
        };
        if adopted.iter().any(|a| a.overlaps(&net)) {
            if reported.insert(p.key.clone()) && !previously.contains(&p.key) {
                eprintln!(
                    "krab-agent: wireguard: peer {} publishes pod CIDR {:?} overlapping another \
                     peer, it stays unrouted until the node annotations stop overlapping",
                    p.key, p.cidr
                );
            }
            continue;
        }
        adopted.push(net);
        out.push(p.clone());
    }
    out
}

pub async fn reconcile(
    iface: &str,
    want: &[Peer],
    warned: &mut BTreeSet<String>,
) -> io::Result<()> {
    let (have_peers, have_routes, have_routes6) = current(iface).await?;
    let (want, bad) = split_valid(want);
    let previously = std::mem::take(warned);
    for p in bad
        .iter()
        .filter(|p| warned.insert(p.key.clone()) && !previously.contains(&p.key))
    {
        eprintln!(
            "krab-agent: wireguard: peer {} has an unusable endpoint {:?} or pod CIDR {:?}, \
             ignoring it until the node annotation is fixed",
            p.key, p.endpoint, p.cidr
        );
    }
    for p in &want {
        let allowed = allowed_ips(p);
        run_cmd(
            "wg",
            &[
                "set",
                iface,
                "peer",
                &p.key,
                "endpoint",
                &p.endpoint,
                "allowed-ips",
                &allowed,
                "persistent-keepalive",
                "25",
            ],
            None,
        )
        .await?;
        run_cmd("ip", &["route", "replace", &p.cidr, "dev", iface], None).await?;
    }
    let keys: BTreeSet<&str> = want.iter().map(|p| p.key.as_str()).collect();
    for k in have_peers.iter().filter(|k| !keys.contains(k.as_str())) {
        run_cmd("wg", &["set", iface, "peer", k, "remove"], None).await?;
    }
    let cidrs: BTreeSet<&str> = want.iter().map(|p| p.cidr.as_str()).collect();
    for c in have_routes.iter().filter(|c| !cidrs.contains(c.as_str())) {
        run_cmd("ip", &["route", "del", c, "dev", iface], None).await?;
    }
    // v6 routes ride last so that a kernel without IPv6 cannot stop the v4
    // mesh from converging; a broken v6 route still fails the tick, after
    // every v4 peer and route has been applied.
    for p in want.iter().filter(|p| !p.cidr6.is_empty()) {
        run_cmd(
            "ip",
            &["-6", "route", "replace", &p.cidr6, "dev", iface],
            None,
        )
        .await?;
    }
    let cidrs6: BTreeSet<&str> = want
        .iter()
        .map(|p| p.cidr6.as_str())
        .filter(|c| !c.is_empty())
        .collect();
    for c in have_routes6.iter().filter(|c| !cidrs6.contains(c.as_str())) {
        run_cmd("ip", &["-6", "route", "del", c, "dev", iface], None).await?;
    }
    Ok(())
}

async fn annotate_node(c: &Client, o: &Opts, public: &str, endpoint: &str) -> bool {
    let patch = json!({"metadata": {"annotations": {PUBKEY: public, ENDPOINT: endpoint}}});
    match c
        .patch(
            &format!("/api/v1/nodes/{}", o.node),
            "application/merge-patch+json",
            &patch,
        )
        .await
    {
        Ok((200, _)) => true,
        other => {
            eprintln!("krab-agent: annotate node: {other:?}");
            false
        }
    }
}

pub async fn run(c: Arc<Client>, o: Opts, addr: watch::Receiver<String>) -> Result<(), String> {
    let public = setup(&o).await.map_err(|e| format!("wireguard: {e}"))?;
    mesh(c, o, public, addr).await
}

async fn mesh(
    c: Arc<Client>,
    o: Opts,
    public: String,
    mut addr: watch::Receiver<String>,
) -> Result<(), String> {
    let endpoint = o
        .endpoint
        .clone()
        .unwrap_or_else(|| socket_addr(&o.node_ip, o.port));
    while !annotate_node(&c, &o, &public, &endpoint).await {
        tokio::time::sleep(Duration::from_secs(3)).await;
    }
    let mut annotated = o.node_ip.clone();
    let mut track_addr = o.endpoint.is_none();
    let (tx, mut rx) = mpsc::channel(64);
    tokio::spawn(watcher::run(c.clone(), "/api/v1/nodes".into(), tx));
    let mut nodes: BTreeMap<String, Value> = BTreeMap::new();
    let pins_path = o.dir.join("wg-pins.json");
    let mut pins = load_pins(&pins_path);
    let mut warned: BTreeSet<String> = BTreeSet::new();
    let mut unroutable: BTreeSet<String> = BTreeSet::new();
    let mut overlapping: BTreeSet<String> = BTreeSet::new();
    let mut tick = tokio::time::interval(Duration::from_secs(30));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            m = rx.recv() => {
                match m {
                    Some(m) => apply_msg(m, &mut nodes, &mut pins),
                    None => return Ok(()),
                }
                tokio::time::sleep(Duration::from_millis(300)).await;
                while let Ok(m) = rx.try_recv() {
                    apply_msg(m, &mut nodes, &mut pins);
                }
            }
            _ = tick.tick() => {}
            r = addr.changed(), if track_addr => {
                if r.is_err() {
                    track_addr = false;
                }
            }
        }
        if track_addr {
            let ip = addr.borrow_and_update().clone();

            if ip != annotated {
                let endpoint = socket_addr(&ip, o.port);
                if annotate_node(&c, &o, &public, &endpoint).await {
                    annotated = ip;
                }
            }
        }
        if apply_pins(&mut nodes, &mut pins, &o.node)
            && let Ok(text) = serde_json::to_vec(&pins)
        {
            let _ = crate::kubelet_api::write_private(&pins_path, &text);
        }
        let mut peers = keep_disjoint(
            keep_routable(
                peers_from_nodes(&nodes, &o.node, o.port),
                o.cluster_subnet,
                o.local_subnet,
                &mut unroutable,
            ),
            &mut overlapping,
        );
        gate_v6(&mut peers, o.cluster6, o.local6);
        if let Err(e) = reconcile(&o.iface, &peers, &mut warned).await {
            eprintln!("krab-agent: wireguard: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const K: &str = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";

    fn node(n: &str, key: &str, cidr: &str, ip: &str, ep: Option<&str>) -> Value {
        let mut a = json!({ PUBKEY: key });
        if let Some(e) = ep {
            a[ENDPOINT] = json!(e);
        }
        json!({"metadata": {"name": n, "annotations": a}, "spec": {"podCIDR": cidr},
            "status": {"addresses": [{"type": "InternalIP", "address": ip}]}})
    }

    #[test]
    fn selects_peers_with_key_and_cidr() {
        let mut m = BTreeMap::new();
        m.insert("me".into(), node("me", K, "10.42.0.0/24", "10.0.0.1", None));
        m.insert("b".into(), node("b", K, "10.42.1.0/24", "10.0.0.2", None));
        m.insert(
            "c".into(),
            node(
                "c",
                "BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB=",
                "10.42.2.0/24",
                "10.0.0.3",
                Some("1.2.3.4:5000"),
            ),
        );
        m.insert(
            "k3s".into(),
            json!({"metadata": {"name": "k3s"}, "spec": {"podCIDR": "10.42.3.0/24"}}),
        );
        m.insert(
            "nocidr".into(),
            json!({"metadata": {"name": "nocidr", "annotations": {PUBKEY: K}}}),
        );
        let p = peers_from_nodes(&m, "me", 51820);
        assert_eq!(p.len(), 2);
        assert_eq!(p[0].endpoint, "10.0.0.2:51820");
        assert_eq!(p[0].src, "10.0.0.2");
        assert_eq!(p[1].endpoint, "1.2.3.4:5000");
        assert_eq!(p[1].src, "10.0.0.3");
    }

    #[test]
    fn node_address_without_a_v4_internal_ip_stays_empty() {
        let mut m = BTreeMap::new();
        m.insert(
            "b".into(),
            json!({"metadata": {"name": "b", "annotations": {PUBKEY: K}},
            "spec": {"podCIDR": "10.42.1.0/24"},
            "status": {"addresses": [
                {"type": "InternalIP", "address": "fd00::2"},
                {"type": "Hostname", "address": "host"}
            ]}}),
        );
        let p = peers_from_nodes(&m, "me", 51820);
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].src, "");
    }

    #[test]
    fn endpoints_format_ipv6_in_brackets_and_prefer_the_v4_address() {
        let mut m = BTreeMap::new();
        m.insert(
            "v6".into(),
            json!({"metadata": {"name": "v6", "annotations": {PUBKEY: K}},
            "spec": {"podCIDR": "10.42.1.0/24"},
            "status": {"addresses": [{"type": "InternalIP", "address": "fd00::2"}]}}),
        );
        m.insert(
            "dual".into(),
            json!({"metadata": {"name": "dual", "annotations": {PUBKEY: "BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB="}},
            "spec": {"podCIDR": "10.42.2.0/24"},
            "status": {"addresses": [
                {"type": "InternalIP", "address": "fd00::3"},
                {"type": "InternalIP", "address": "10.0.0.3"}
            ]}}),
        );
        let p = peers_from_nodes(&m, "me", 51820);
        assert_eq!(p.len(), 2);
        assert_eq!(p[0].endpoint, "10.0.0.3:51820");
        assert_eq!(p[1].endpoint, "[fd00::2]:51820");
        assert!(endpoint_ok(&p[1].endpoint));
    }

    #[test]
    fn split_valid_separates_peers_with_unusable_endpoints() {
        let mk = |k: &str, cidr: &str, endpoint: &str| Peer {
            key: k.into(),
            endpoint: endpoint.into(),
            cidr: cidr.into(),
            cidr6: String::new(),
            src: String::new(),
        };
        let peers = vec![
            mk(K, "10.42.1.0/24", "[fd00::2]:51820"),
            mk(
                "BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB=",
                "10.42.2.0/24",
                "fd00::2:51820",
            ),
        ];
        let (ok, bad) = split_valid(&peers);
        assert_eq!(ok.len(), 1);
        assert_eq!(bad.len(), 1);
        assert_eq!(bad[0].endpoint, "fd00::2:51820");
    }

    #[test]
    fn allowed_ips_add_the_peer_node_address() {
        let peer = |cidr: &str, src: &str, endpoint: &str| Peer {
            key: K.into(),
            endpoint: endpoint.into(),
            cidr: cidr.into(),
            cidr6: String::new(),
            src: src.into(),
        };
        assert_eq!(
            allowed_ips(&peer("10.42.1.0/24", "10.0.0.2", "10.0.0.2:51820")),
            "10.42.1.0/24,10.0.0.2/32"
        );
        assert_eq!(
            allowed_ips(&peer("10.42.1.0/24", "10.0.0.2", "1.2.3.4:5000")),
            "10.42.1.0/24,10.0.0.2/32,1.2.3.4/32"
        );
        assert_eq!(
            allowed_ips(&peer("10.42.1.0/24", "", "1.2.3.4:5000")),
            "10.42.1.0/24,1.2.3.4/32"
        );
        assert_eq!(allowed_ips(&peer("10.42.1.0/24", "", "")), "10.42.1.0/24");
        assert_eq!(
            allowed_ips(&peer("10.42.1.0/24", "fd00::2", "")),
            "10.42.1.0/24"
        );
    }

    #[test]
    fn allowed_ips_carry_the_pod_v6_cidr_too() {
        let p = Peer {
            key: K.into(),
            endpoint: "10.0.0.2:51820".into(),
            cidr: "10.42.1.0/24".into(),
            cidr6: "fd00:10:244:1::/64".into(),
            src: "10.0.0.2".into(),
        };
        assert_eq!(
            allowed_ips(&p),
            "10.42.1.0/24,fd00:10:244:1::/64,10.0.0.2/32"
        );
    }

    #[test]
    fn pod_cidr6_follows_the_nodes_dual_stack_assignment() {
        let k2 = "BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB=";
        let k3 = "CCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCC=";
        let mut m = BTreeMap::new();
        m.insert(
            "dual".into(),
            json!({"metadata": {"name": "dual", "annotations": {PUBKEY: K}},
                "spec": {"podCIDR": "10.42.1.0/24", "podCIDRs": ["10.42.1.0/24", "fd00:10:244:1::/64"]},
                "status": {"addresses": [{"type": "InternalIP", "address": "10.0.0.2"}]}}),
        );
        m.insert(
            "v4only".into(),
            node("v4only", k2, "10.42.2.0/24", "10.0.0.3", None),
        );
        m.insert(
            "broken6".into(),
            json!({"metadata": {"name": "broken6", "annotations": {PUBKEY: k3}},
                "spec": {"podCIDR": "10.42.3.0/24", "podCIDRs": ["10.42.3.0/24", "fd00:10:244:1:80::/64"]},
                "status": {"addresses": [{"type": "InternalIP", "address": "10.0.0.4"}]}}),
        );
        let p = peers_from_nodes(&m, "me", 51820);
        assert_eq!(p.len(), 3);
        assert_eq!(p[0].cidr, "10.42.3.0/24");
        assert_eq!(
            p[0].cidr6, "",
            "a non-canonical v6 CIDR must not ride the tunnel"
        );
        assert_eq!(p[1].cidr6, "fd00:10:244:1::/64");
        assert_eq!(p[2].cidr6, "");
    }

    #[test]
    fn duplicate_pod_v6_cidrs_are_dropped() {
        let k2 = "BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB=";
        let mut m = BTreeMap::new();
        m.insert(
            "a".into(),
            json!({"metadata": {"name": "a", "annotations": {PUBKEY: K}},
                "spec": {"podCIDR": "10.42.1.0/24", "podCIDRs": ["10.42.1.0/24", "fd00:10:244:1::/64"]},
                "status": {"addresses": [{"type": "InternalIP", "address": "10.0.0.2"}]}}),
        );
        m.insert(
            "b".into(),
            json!({"metadata": {"name": "b", "annotations": {PUBKEY: k2}},
                "spec": {"podCIDR": "10.42.2.0/24", "podCIDRs": ["10.42.2.0/24", "fd00:10:244:1::/64"]},
                "status": {"addresses": [{"type": "InternalIP", "address": "10.0.0.3"}]}}),
        );
        let p = peers_from_nodes(&m, "me", 51820);
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].cidr, "10.42.1.0/24");
    }

    #[test]
    fn peer_v6_routes_stay_in_the_cluster_and_avoid_the_local_subnet() {
        let cluster = Subnet6::parse("fd00:10:244::/48").unwrap();
        let local = Subnet6::parse("fd00:10:244:1::/64").unwrap();
        assert!(peer_cidr6_ok("fd00:10:244:2::/64", cluster, local));
        assert!(peer_cidr6_ok("fd00:10:244:2::/70", cluster, local));
        for prefix in [
            "fd00:10:244:1::/64",
            "fd00:10:244:1::/65",
            "fd00:10:245::/48",
            "fd00:10::/32",
            "::/0",
            "fd00:10:244:1:80::/64",
            "10.42.1.0/24",
        ] {
            assert!(!peer_cidr6_ok(prefix, cluster, local), "{prefix}");
        }
    }

    #[test]
    fn unroutable_peers_are_reported_until_their_cidr_is_fixed() {
        let cluster = Subnet::parse_pod("10.42.0.0/16").unwrap();
        let local = Subnet::parse_pod("10.42.7.0/24").unwrap();
        let mk = |key: &str, cidr: &str| Peer {
            key: key.into(),
            endpoint: "10.0.0.2:51820".into(),
            cidr: cidr.into(),
            cidr6: String::new(),
            src: "10.0.0.2".into(),
        };
        let want = vec![
            mk("good", "10.42.9.0/24"),
            mk("outside", "10.99.0.0/24"),
            mk("overlap", "10.42.7.128/25"),
        ];
        let mut reported = BTreeSet::new();
        let kept = keep_routable(want, cluster, local, &mut reported);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].cidr, "10.42.9.0/24");
        assert_eq!(
            reported,
            ["outside".to_string(), "overlap".to_string()].into()
        );
        let kept = keep_routable(
            vec![
                mk("good", "10.42.9.0/24"),
                mk("outside", "10.42.8.0/24"),
                mk("overlap", "10.42.7.128/25"),
            ],
            cluster,
            local,
            &mut reported,
        );
        assert_eq!(kept.len(), 2);
        assert_eq!(reported, ["overlap".to_string()].into());
    }

    #[test]
    fn overlapping_peer_cidrs_keep_the_widest_claim() {
        let mk = |key: &str, cidr: &str| Peer {
            key: key.into(),
            endpoint: "10.0.0.2:51820".into(),
            cidr: cidr.into(),
            cidr6: String::new(),
            src: "10.0.0.2".into(),
        };
        let mut reported = BTreeSet::new();
        let kept = keep_disjoint(
            vec![
                mk("nested", "10.42.1.128/25"),
                mk("claim", "10.42.1.0/24"),
                mk("good", "10.42.9.0/24"),
                mk("twin", "10.42.1.0/24"),
            ],
            &mut reported,
        );
        let kept_cidrs: Vec<&str> = kept.iter().map(|p| p.cidr.as_str()).collect();
        assert_eq!(kept_cidrs, ["10.42.1.0/24", "10.42.9.0/24"]);
        assert_eq!(reported, ["nested".to_string(), "twin".to_string()].into());
        let kept = keep_disjoint(
            vec![
                mk("nested", "10.42.5.0/24"),
                mk("wide", "10.42.1.0/24"),
                mk("good", "10.42.9.0/24"),
            ],
            &mut reported,
        );
        assert_eq!(kept.len(), 3);
        assert!(reported.is_empty());
    }

    #[test]
    fn warning_records_drop_peers_that_left_the_mesh() {
        let cluster = Subnet::parse_pod("10.42.0.0/16").unwrap();
        let local = Subnet::parse_pod("10.42.7.0/24").unwrap();
        let mk = |key: &str, cidr: &str| Peer {
            key: key.into(),
            endpoint: "10.0.0.2:51820".into(),
            cidr: cidr.into(),
            cidr6: String::new(),
            src: "10.0.0.2".into(),
        };
        let mut reported = BTreeSet::new();
        let kept = keep_routable(
            vec![mk("gone", "10.99.0.0/24")],
            cluster,
            local,
            &mut reported,
        );
        assert!(kept.is_empty());
        assert_eq!(reported, ["gone".to_string()].into());
        let kept = keep_routable(
            vec![mk("good", "10.42.9.0/24")],
            cluster,
            local,
            &mut reported,
        );
        assert_eq!(kept.len(), 1);
        assert!(reported.is_empty());
        let kept = keep_routable(
            vec![mk("gone", "10.99.0.0/24")],
            cluster,
            local,
            &mut reported,
        );
        assert!(kept.is_empty());
        assert_eq!(reported, ["gone".to_string()].into());
    }

    #[test]
    fn gate_v6_strips_routes_without_the_configured_supernets() {
        let mk = |cidr6: &str| Peer {
            key: K.into(),
            endpoint: "10.0.0.2:51820".into(),
            cidr: "10.42.1.0/24".into(),
            cidr6: cidr6.into(),
            src: "10.0.0.2".into(),
        };
        let cluster = Subnet6::parse("fd00:10:244::/48");
        let local = Subnet6::parse("fd00:10:244:1::/64");

        // Both supernets configured: the in-cluster route survives, the
        // out-of-cluster and self-overlapping ones are dropped.
        let mut peers = vec![
            mk("fd00:10:244:2::/64"),
            mk("fd00:10:245::/48"),
            mk("fd00:10:244:1::/64"),
        ];
        gate_v6(&mut peers, cluster, local);
        assert_eq!(peers[0].cidr6, "fd00:10:244:2::/64");
        assert_eq!(peers[1].cidr6, "");
        assert_eq!(peers[2].cidr6, "");

        // Missing either end of the supernet keeps the mesh purely v4.
        for pair in [(cluster, None), (None, local), (None, None)] {
            let mut peers = vec![mk("fd00:10:244:2::/64")];
            gate_v6(&mut peers, pair.0, pair.1);
            assert_eq!(peers[0].cidr6, "", "{pair:?}");
        }

        // A peer with no IPv6 at all is untouched.
        let mut peers = vec![mk("")];
        gate_v6(&mut peers, cluster, local);
        assert_eq!(peers[0].cidr6, "");
    }

    #[test]
    fn subnet6_parses_canonical_networks_only() {
        assert_eq!(
            Subnet6::parse("fd00:10:244:1::/64").map(|n| n.to_string()),
            Some("fd00:10:244:1::/64".into())
        );
        assert_eq!(
            Subnet6::parse("FD00::/8").map(|n| n.to_string()),
            Some("fd00::/8".into())
        );
        assert!(Subnet6::parse("::/0").is_some());
        assert!(Subnet6::parse("::1/128").is_some());
        for bad in [
            "fd00::1/64",
            "fd00::/129",
            "fd00::",
            "10.0.0.0/8",
            "fd00:10:244:1:80::/64",
            "fd00::-/8",
        ] {
            assert_eq!(Subnet6::parse(bad), None, "{bad}");
        }
        let cluster = Subnet6::parse("fd00:10:244::/48").unwrap();
        assert!(cluster.contains("fd00:10:244:ff::9".parse().unwrap()));
        assert!(!cluster.contains("fd00:10:245::1".parse().unwrap()));
        assert!(cluster.overlaps(&Subnet6::parse("fd00:10:244:9::/64").unwrap()));
        assert!(Subnet6::parse("fd00:10::/32").unwrap().overlaps(&cluster));
        assert!(!cluster.overlaps(&Subnet6::parse("fd00:11::/48").unwrap()));
    }

    #[test]
    fn peer_routes_stay_in_the_cluster_and_avoid_the_local_subnet() {
        let cluster = Subnet::parse("10.42.0.0/16").unwrap();
        let local = Subnet::parse_pod("10.42.0.0/24").unwrap();
        assert!(peer_cidr_ok("10.42.1.0/24", cluster, local));
        for prefix in [
            "0.0.0.0/0",
            "10.0.0.0/8",
            "10.43.0.0/24",
            "10.42.0.0/16",
            "10.42.0.128/25",
            "10.42.1.1/24",
        ] {
            assert!(!peer_cidr_ok(prefix, cluster, local), "{prefix}");
        }
    }

    #[test]
    fn duplicate_keys_and_cidrs_are_dropped() {
        let mut m = BTreeMap::new();
        m.insert("a".into(), node("a", K, "10.42.1.0/24", "10.0.0.2", None));
        m.insert("b".into(), node("b", K, "10.42.2.0/24", "10.0.0.3", None));
        let k2 = "BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB=";
        m.insert("c".into(), node("c", k2, "10.42.1.0/24", "10.0.0.4", None));
        m.insert("d".into(), node("d", k2, "10.42.3.0/24", "10.0.0.5", None));
        let p = peers_from_nodes(&m, "me", 51820);
        assert_eq!(p.len(), 2);
        assert_eq!(p[0].cidr, "10.42.1.0/24");
        assert_eq!(p[1].cidr, "10.42.3.0/24");
    }

    #[test]
    fn first_seen_key_is_pinned() {
        let k2 = "BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB=";
        let mut m = BTreeMap::new();
        m.insert("a".into(), node("a", K, "10.42.1.0/24", "10.0.0.2", None));
        let mut pins = BTreeMap::new();
        assert!(apply_pins(&mut m, &mut pins, "me"));
        assert_eq!(pins["a"], K);
        m.insert("a".into(), node("a", k2, "10.42.1.0/24", "10.0.0.2", None));
        assert!(!apply_pins(&mut m, &mut pins, "me"));
        assert_eq!(peers_from_nodes(&m, "me", 51820)[0].key, K);
        assert!(!apply_pins(&mut m, &mut pins, "a"));
    }

    #[test]
    fn delete_releases_the_pin_for_a_recreated_node() {
        let k2 = "BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB=";
        let mut m = BTreeMap::new();
        let mut pins = BTreeMap::new();
        let a = node("a", K, "10.42.1.0/24", "10.0.0.2", None);
        m.insert("a".into(), a.clone());
        apply_pins(&mut m, &mut pins, "me");
        assert_eq!(pins["a"], K);
        apply_msg(Msg::Delete(a), &mut m, &mut pins);
        assert!(!m.contains_key("a"));
        assert!(!pins.contains_key("a"));
        m.insert("a".into(), node("a", k2, "10.42.1.0/24", "10.0.0.3", None));
        assert!(apply_pins(&mut m, &mut pins, "me"));
        assert_eq!(peers_from_nodes(&m, "me", 51820)[0].key, k2);
    }

    #[test]
    fn validates_inputs() {
        assert!(key_ok(K));
        assert!(!key_ok("short"));
        assert!(!key_ok(&K.replace('A', ";")));
        assert!(endpoint_ok("10.0.0.2:51820"));
        assert!(!endpoint_ok("host:1"));
        assert!(cidr_ok("10.42.1.0/24"));
        assert!(!cidr_ok("10.42.1.0/33"));
        assert!(!cidr_ok("--evil/1"));
    }

    #[test]
    fn rp_filter_records_only_a_foreign_value() {
        assert!(should_record_rp("1", false));
        assert!(should_record_rp(" 2\n", false));
        assert!(!should_record_rp("0", false));
        assert!(!should_record_rp(" 0\n", false));
        assert!(!should_record_rp("2", true));
    }

    #[test]
    fn rp_filter_is_restored_only_while_ours() {
        assert!(should_restore_rp("0"));
        assert!(should_restore_rp("0\n"));
        assert!(!should_restore_rp("1"));
        assert!(!should_restore_rp("2"));
    }
}

#[cfg(test)]
mod mesh_tests {
    use super::*;
    use http_body_util::BodyExt;
    use std::sync::Mutex;

    const K: &str = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";

    #[derive(Clone)]
    struct Api {
        patches: Arc<Mutex<Vec<Value>>>,
    }

    /// Body for faked answers: either one complete JSON frame or a held
    /// watch that never yields and never ends, like a live apiserver. A
    /// completing watch would let the node watcher's retry traffic wake the
    /// mesh loop on its own and blind the test to the real trigger.
    enum TestBody {
        Done(Option<bytes::Bytes>),
        Held,
    }

    impl hyper::body::Body for TestBody {
        type Data = bytes::Bytes;
        type Error = std::io::Error;

        fn poll_frame(
            mut self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Option<Result<hyper::body::Frame<bytes::Bytes>, std::io::Error>>>
        {
            match &mut *self {
                TestBody::Done(data) => std::task::Poll::Ready(
                    data.take().map(|data| Ok(hyper::body::Frame::data(data))),
                ),
                TestBody::Held => std::task::Poll::Pending,
            }
        }
    }

    type Res = hyper::Response<TestBody>;

    fn json_response(code: u16, body: &Value) -> Res {
        hyper::Response::builder()
            .status(code)
            .header("content-type", "application/json")
            .body(TestBody::Done(Some(bytes::Bytes::from(body.to_string()))))
            .unwrap()
    }

    async fn handle(api: Api, req: hyper::Request<hyper::body::Incoming>) -> std::io::Result<Res> {
        let method = req.method().to_string();
        let path = req.uri().path().to_string();
        let watching = req.uri().query().is_some_and(|q| q.contains("watch=1"));
        let mut body = Vec::new();
        if let Ok(collected) = req.into_body().collect().await {
            use bytes::Buf;
            let mut buf = collected.aggregate();
            body.resize(buf.remaining(), 0);
            buf.copy_to_slice(&mut body);
        }
        let body: Value = if body.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&body).unwrap_or(Value::Null)
        };
        match (method.as_str(), path.as_str()) {
            ("GET", "/api/v1/nodes") if watching => Ok(hyper::Response::builder()
                .status(200)
                .header("content-type", "application/json")
                .body(TestBody::Held)
                .unwrap()),
            ("GET", "/api/v1/nodes") => Ok(json_response(
                200,
                &json!({"apiVersion": "v1", "kind": "NodeList",
                    "metadata": {"resourceVersion": "1"}, "items": []}),
            )),
            ("PATCH", "/api/v1/nodes/n1") => {
                api.patches.lock().unwrap().push(body);
                Ok(json_response(
                    200,
                    &json!({"kind": "Node", "metadata": {"name": "n1"}}),
                ))
            }
            _ => Ok(json_response(404, &json!({"kind": "Status", "code": 404}))),
        }
    }

    async fn serve_api(
        listener: tokio::net::TcpListener,
        acceptor: tokio_rustls::TlsAcceptor,
        api: Api,
    ) {
        loop {
            let Ok((tcp, _)) = listener.accept().await else {
                return;
            };
            let (acc, api) = (acceptor.clone(), api.clone());
            tokio::spawn(async move {
                let Ok(tls) = acc.accept(tcp).await else {
                    return;
                };
                let io = hyper_util::rt::TokioIo::new(tls);
                let svc = hyper::service::service_fn(move |req| {
                    let api = api.clone();
                    async move { handle(api, req).await }
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(io, svc)
                    .await;
            });
        }
    }

    async fn fixture() -> (tempfile::TempDir, Arc<Client>, Api) {
        let dir = tempfile::tempdir().unwrap();
        let pki = krab_tls::pki::ensure(dir.path(), "agent", &[]).unwrap();
        let acceptor = krab_tls::tls::acceptor(&pki).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let api = Api {
            patches: Arc::new(Mutex::new(Vec::new())),
        };
        tokio::spawn(serve_api(listener, acceptor, api.clone()));
        let kc = format!(
            "apiVersion: v1\nclusters:\n- cluster:\n    certificate-authority-data: {}\n    server: https://127.0.0.1:{}\n  name: k\ncontexts:\n- context:\n    cluster: k\n    user: u\n  name: k\ncurrent-context: k\nkind: Config\nusers:\n- name: u\n  user:\n    token: test\n",
            krab_tls::b64::encode_std(pki.ca_cert_pem.as_bytes()),
            port
        );
        std::fs::write(dir.path().join("kc"), kc).unwrap();
        let client = Arc::new(Client::from_kubeconfig(&dir.path().join("kc")).unwrap());
        (dir, client, api)
    }

    fn opts(dir: &std::path::Path, endpoint: Option<&str>) -> Opts {
        Opts {
            cluster_subnet: Subnet::parse_pod("10.42.0.0/16").unwrap(),
            local_subnet: Subnet::parse_pod("10.1.0.0/16").unwrap(),
            cluster6: None,
            local6: None,
            iface: "krab-wg9".into(),
            port: 51820,
            endpoint: endpoint.map(str::to_string),
            dir: dir.to_path_buf(),
            node: "n1".into(),
            node_ip: "10.0.0.1".into(),
        }
    }

    fn annotated_endpoints(api: &Api) -> Vec<String> {
        api.patches
            .lock()
            .unwrap()
            .iter()
            .map(|p| {
                p["metadata"]["annotations"][ENDPOINT]
                    .as_str()
                    .unwrap_or_default()
                    .to_string()
            })
            .collect()
    }

    async fn wait_for(what: impl Fn() -> bool) {
        for _ in 0..100 {
            if what() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("condition not reached in 5 s");
    }

    #[tokio::test]
    async fn a_confirmed_address_change_republishes_the_endpoint_annotation() {
        let (dir, client, api) = fixture().await;
        let (tx, rx) = watch::channel("10.0.0.1".to_string());
        let task = tokio::spawn(mesh(
            client.clone(),
            opts(dir.path(), None),
            K.to_string(),
            rx,
        ));
        wait_for(|| annotated_endpoints(&api).contains(&"10.0.0.1:51820".to_string())).await;
        // Let the node watcher's opening Reset message land first: it is the
        // only traffic allowed to wake the loop before the address changes,
        // so the republish below is attributed to the watch channel alone.
        tokio::time::sleep(Duration::from_millis(800)).await;
        tx.send("10.0.0.9".to_string()).unwrap();
        wait_for(|| annotated_endpoints(&api).contains(&"10.0.0.9:51820".to_string())).await;
        let patches = api.patches.lock().unwrap().clone();
        for patch in patches.iter() {
            assert_eq!(patch["metadata"]["annotations"][PUBKEY], K);
        }
        task.abort();
    }

    #[tokio::test]
    async fn an_explicit_endpoint_ignores_address_changes() {
        let (dir, client, api) = fixture().await;
        let (tx, rx) = watch::channel("10.0.0.1".to_string());
        let task = tokio::spawn(mesh(
            client.clone(),
            opts(dir.path(), Some("203.0.113.9:51820")),
            K.to_string(),
            rx,
        ));
        wait_for(|| annotated_endpoints(&api).contains(&"203.0.113.9:51820".to_string())).await;
        tx.send("10.0.0.9".to_string()).unwrap();
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(
            &annotated_endpoints(&api),
            &["203.0.113.9:51820".to_string()]
        );
        task.abort();
    }
}

#[cfg(test)]
mod reconcile_tests {
    use super::{Peer, TEST_BIN_PATH, reconcile};
    use std::collections::BTreeSet;
    use std::fs;
    use std::path::Path;

    const K: &str = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
    const K2: &str = "BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB=";
    const IFACE: &str = "krab-wg9";

    /// A stateful stand-in for `ip`: it keeps the interface's route tables in
    /// files next to the script. The `no_v6` marker makes every AF_INET6 call
    /// fail like a kernel booted with `ipv6.disable=1`, and every invocation
    /// is recorded so the test can tell attempted from skipped. Only POSIX
    /// builtins run: PATH points at the fake directory, so no real tool is
    /// installed for the script.
    const IP_SH: &str = r#"#!/bin/sh
d=${0%/*}
printf 'ip %s\n' "$*" >>"$d/log"
family=4
if [ "$1" = "-6" ]; then
  family=6
  shift
elif [ "$1" = "-4" ]; then
  shift
fi
f="$d/routes4"
if [ "$family" = 6 ]; then
  if [ -f "$d/no_v6" ]; then
    echo 'RTNETLINK answers: Address family not supported by protocol' >&2
    exit 1
  fi
  f="$d/routes6"
fi
if [ "$1" = route ]; then
  case "$2" in
  show)
    if [ -f "$f" ]; then
      while read -r line; do
        printf '%s\n' "$line"
      done <"$f"
    fi
    exit 0
    ;;
  replace)
    new=""
    if [ -f "$f" ]; then
      while read -r line; do
        case "$line" in
        "$3 "*) ;;
        *) new="$new$line
" ;;
        esac
      done <"$f"
    fi
    printf '%s' "$new" >"$f"
    printf '%s dev %s\n' "$3" "$5" >>"$f"
    exit 0
    ;;
  del)
    new=""
    if [ -f "$f" ]; then
      while read -r line; do
        case "$line" in
        "$3 "*) ;;
        *) new="$new$line
" ;;
        esac
      done <"$f"
    fi
    printf '%s' "$new" >"$f"
    exit 0
    ;;
  esac
fi
exit 0
"#;

    /// A stand-in for `wg`: `show ... peers` reads the peer keys from a file
    /// and `set` adds or removes one key, so reconciliation converges over
    /// repeated passes like the real tunnel.
    const WG_SH: &str = r#"#!/bin/sh
d=${0%/*}
printf 'wg %s\n' "$*" >>"$d/log"
if [ "$1" = show ]; then
  if [ -f "$d/peers" ]; then
    while read -r line; do
      printf '%s\n' "$line"
    done <"$d/peers"
  fi
  exit 0
fi
if [ "$1" = set ]; then
  key="$4"
  new=""
  if [ -f "$d/peers" ]; then
    while read -r line; do
      case "$line" in
      "$key") ;;
      *) new="$new$line
" ;;
      esac
    done <"$d/peers"
  fi
  if [ "$5" != remove ]; then
    new="$new$key
"
  fi
  printf '%s' "$new" >"$d/peers"
  exit 0
fi
exit 0
"#;

    fn fake_bin(dir: &Path) {
        use std::os::unix::fs::PermissionsExt;
        for (name, body) in [("ip", IP_SH), ("wg", WG_SH)] {
            let p = dir.join(name);
            fs::write(&p, body).unwrap();
            fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    struct FakePath;

    impl FakePath {
        fn new(dir: &Path) -> Self {
            TEST_BIN_PATH.with(|p| *p.borrow_mut() = Some(dir.to_path_buf()));
            FakePath
        }
    }

    impl Drop for FakePath {
        fn drop(&mut self) {
            TEST_BIN_PATH.with(|p| *p.borrow_mut() = None);
        }
    }

    fn read(dir: &Path, name: &str) -> String {
        fs::read_to_string(dir.join(name)).unwrap_or_default()
    }

    fn peer(key: &str, cidr: &str, cidr6: &str) -> Peer {
        Peer {
            key: key.into(),
            endpoint: "10.0.0.2:51820".into(),
            cidr: cidr.into(),
            cidr6: cidr6.into(),
            src: "10.0.0.2".into(),
        }
    }

    /// The stale state a live tunnel carries into every pass below: one
    /// foreign peer and one foreign v4 route that reconciliation must evict.
    fn stale_tunnel(dir: &Path) {
        fs::write(dir.join("routes4"), format!("10.42.9.0/24 dev {IFACE}\n")).unwrap();
        fs::write(dir.join("peers"), format!("{K2}\n")).unwrap();
    }

    #[tokio::test]
    async fn a_warning_record_drops_when_the_misformed_peer_leaves() {
        let dir = tempfile::tempdir().unwrap();
        fake_bin(dir.path());
        let _path = FakePath::new(dir.path());
        let mut warned: BTreeSet<String> = BTreeSet::new();
        let broken = Peer {
            key: K.into(),
            endpoint: "unresolved-host:51820".into(),
            cidr: "10.42.1.0/24".into(),
            cidr6: String::new(),
            src: "10.0.0.2".into(),
        };
        reconcile(IFACE, std::slice::from_ref(&broken), &mut warned)
            .await
            .expect("a misformed peer is skipped, not failed");
        assert_eq!(warned, [K.to_string()].into());
        reconcile(IFACE, &[], &mut warned)
            .await
            .expect("an empty mesh converges");
        assert!(warned.is_empty());
    }

    #[tokio::test]
    async fn the_v4_mesh_converges_on_a_kernel_without_ipv6() {
        let dir = tempfile::tempdir().unwrap();
        fake_bin(dir.path());
        stale_tunnel(dir.path());
        fs::write(dir.path().join("no_v6"), "").unwrap();
        let _path = FakePath::new(dir.path());
        let mut warned: BTreeSet<String> = BTreeSet::new();
        reconcile(IFACE, &[peer(K, "10.42.1.0/24", "")], &mut warned)
            .await
            .expect("a v4-only mesh must converge without an IPv6 stack");
        let log = read(dir.path(), "log");
        assert!(
            log.contains(format!("ip -6 route show dev {IFACE}").as_str()),
            "{log}"
        );
        assert!(!log.contains("-6 route replace"), "{log}");
        assert!(!log.contains("-6 route del"), "{log}");
        let routes4 = read(dir.path(), "routes4");
        assert!(routes4.contains("10.42.1.0/24"), "{routes4}");
        assert!(!routes4.contains("10.42.9.0/24"), "{routes4}");
        assert!(!read(dir.path(), "peers").contains(K2));
    }

    #[tokio::test]
    async fn a_broken_ipv6_route_fails_after_the_v4_mesh_converged() {
        let dir = tempfile::tempdir().unwrap();
        fake_bin(dir.path());
        stale_tunnel(dir.path());
        fs::write(dir.path().join("no_v6"), "").unwrap();
        let _path = FakePath::new(dir.path());
        let mut warned: BTreeSet<String> = BTreeSet::new();
        let err = reconcile(
            IFACE,
            &[peer(K, "10.42.1.0/24", "fd00:10:244:2::/64")],
            &mut warned,
        )
        .await
        .expect_err("a configured v6 route on a kernel without IPv6 must fail loudly");
        assert!(err.to_string().contains("-6 route replace"), "{err}");
        let routes4 = read(dir.path(), "routes4");
        assert!(routes4.contains("10.42.1.0/24"), "{routes4}");
        assert!(!routes4.contains("10.42.9.0/24"), "{routes4}");
        assert!(!read(dir.path(), "peers").contains(K2));
    }

    #[tokio::test]
    async fn v6_routes_are_applied_and_only_stale_v6_routes_are_removed() {
        let dir = tempfile::tempdir().unwrap();
        fake_bin(dir.path());
        stale_tunnel(dir.path());
        fs::write(
            dir.path().join("routes6"),
            format!("fe80::/64 dev {IFACE} proto kernel metric 256 pref medium\nfd00:10:244:9::/64 dev {IFACE} metric 1024 pref medium\n"),
        )
        .unwrap();
        let _path = FakePath::new(dir.path());
        let mut warned: BTreeSet<String> = BTreeSet::new();
        reconcile(
            IFACE,
            &[peer(K, "10.42.1.0/24", "fd00:10:244:2::/64")],
            &mut warned,
        )
        .await
        .expect("a kernel with IPv6 must apply the pod v6 routes");
        let routes6 = read(dir.path(), "routes6");
        assert!(routes6.contains("fd00:10:244:2::/64"), "{routes6}");
        assert!(!routes6.contains("fd00:10:244:9::/64"), "{routes6}");
        assert!(routes6.contains("fe80::/64"), "{routes6}");
        let log = read(dir.path(), "log");
        assert!(
            log.contains(format!("ip -6 route del fd00:10:244:9::/64 dev {IFACE}").as_str()),
            "{log}"
        );
        assert!(!log.contains("route del fe80"), "{log}");
    }
}
