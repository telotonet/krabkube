use crate::client::Client;
use crate::watcher::{self, Msg};
use krab_controllers::util::{self, name, ns, s};
use krab_dns::{Config as DnsConfig, Records, SrvRecord, Upstream, reverse_name};
use krab_store::MemStore;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::UdpSocket;
use tokio::sync::mpsc;

pub const TABLE: &str = "krab_svc";

#[derive(Clone)]
pub struct Opts {
    pub proxy: bool,
    pub dns: Option<(Ipv4Addr, String)>,
    pub dns6: Option<Ipv6Addr>,
    pub node: String,
}

/// What kube-proxy's nft proxier does with packets to a NodePort that has no
/// endpoint to DNAT to on this node: `Reject` when the service has no ready
/// endpoint at all in this address family, `Drop` when `externalTrafficPolicy:
/// Local` hides the endpoints running on other nodes.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum NodePortGap {
    Reject,
    Drop,
}

/// One NodePort service port on this node's own addresses.
/// `externalTrafficPolicy: Cluster` maps every ready endpoint and masquerades
/// the flow, `Local` only those running on this node and keeps the client
/// source. With no endpoint to serve here `eps` is empty and `gap` carries the
/// verdict, as the upstream `@no-endpoint-nodeports` map does; without one the
/// packet would reach a listening host process instead of the service.
/// `svc` and `svc_port` identify the ServicePort the NodePort forwards to
/// (the upstream `ServicePortName` without the port name, which the number
/// replaces); `aff` is that service's stickiness age, so the NodePort path
/// shares the endpoint chains and affinity sets of the ClusterIP path.
#[derive(Debug, PartialEq, Eq, Clone)]
pub struct NodeRule {
    pub svc: String,
    pub proto: &'static str,
    pub port: u16,
    pub svc_port: u16,
    pub v6: bool,
    pub masq: bool,
    pub aff: Option<u32>,
    pub eps: Vec<(IpAddr, u16)>,
    pub gap: Option<NodePortGap>,
}

/// One ClusterIP service port. Empty `eps` marks a port with no ready
/// endpoints: traffic to the VIP is refused there, as kube-proxy's REJECT does.
/// `aff` carries the `sessionAffinity: ClientIP` sticky age in seconds, as
/// kube-proxy's `StickyMaxAgeSeconds` does, which the nft proxier takes
/// straight from `sessionAffinityConfig.clientIP.timeoutSeconds`.
#[derive(Debug, PartialEq, Eq, Clone)]
pub struct Rule {
    pub svc: String,
    pub ip: IpAddr,
    pub proto: &'static str,
    pub port: u16,
    pub eps: Vec<(IpAddr, u16)>,
    pub aff: Option<u32>,
}

/// `SessionAffinityConfig.clientIP.timeoutSeconds` as kube-proxy reads it:
/// the apiserver defaults it to 10800 (three hours) and `validateAffinityTimeout`
/// rejects anything outside 1..=86400 (one day), so values from valid objects
/// always pass through; the fallback covers missing or unusable fields. The
/// value reaches the nft set timeout verbatim, and the kernel keeps set
/// timeouts as `u64` milliseconds, so every non-negative `int32` the API can
/// carry would fit even unvalidated.
fn affinity(svc: &Value) -> Option<u32> {
    if s(svc, "/spec/sessionAffinity") != "ClientIP" {
        return None;
    }
    match svc["spec"]["sessionAffinityConfig"]["clientIP"]["timeoutSeconds"].as_u64() {
        Some(t) if (1..=u64::from(u32::MAX)).contains(&t) => Some(t as u32),
        _ => Some(10_800),
    }
}

/// The identity of one affinity object as a hash. kube-proxy names its nft
/// objects with the readable name prefixed by base32(SHA-256(name)) truncated
/// to 8 characters (~40 bits), used only to keep truncated names unique and
/// visually distinguishable. krab names objects by the hash alone, so it keeps
/// the first 128 bits of SHA-256 over the NUL-terminated parts. The parts
/// encode the identity injectively, so only a hash collision can merge two
/// objects: two different (service, proto, port, endpoint) tuples would share
/// one chain and route one's clients to the other's endpoint. Per-node object
/// counts stay far below the 2^64 birthday bound, and Service names are
/// user-chosen, so what matters is a crafted second preimage: at 128 bits that
/// costs about 2^128 evaluations, and the effect of a deliberate collision
/// would still be cross-service sticky-merge (misrouting between the two
/// services), not a confidentiality loss. Truncation keeps the nft object
/// names short.
fn object_hash(parts: &[String]) -> String {
    let joined: Vec<u8> = parts
        .iter()
        .flat_map(|part| part.as_bytes().iter().copied().chain(std::iter::once(0)))
        .collect();
    krab_runtime::native::registry::sha256_hex(&joined)[..32].to_string()
}

/// Names of the affinity set and endpoint chain of one endpoint of one
/// service port. Like the upstream `newEndpointInfo` the identity is the
/// ServicePort (`namespace/name`, protocol, service port) plus the endpoint,
/// not the address the client used: the ClusterIP and NodePort paths of one
/// service share the recorded clients, as they do in kube-proxy ("without
/// regard to which service IP was used"). Adding or removing an endpoint
/// never re-points the stickiness recorded for another one; the timeout
/// enters the set name (the chain needs none), so a timeout change rotates
/// the set and resets the recorded clients, the way replacing the set does
/// in kube-proxy.
fn affinity_names(
    svc: &str,
    proto: &str,
    port: u16,
    ep: &(IpAddr, u16),
    aff: Option<u32>,
) -> (String, String) {
    let chain = format!(
        "a-{}",
        object_hash(&[
            svc.to_string(),
            proto.to_string(),
            port.to_string(),
            ep.0.to_string(),
            ep.1.to_string(),
        ])
    );
    let set = format!(
        "aff-{}",
        object_hash(&[chain.clone(), aff.unwrap_or(0).to_string()])
    );
    (set, chain)
}

/// Whether one rule (ClusterIP or NodePort) owns affinity objects.
fn sticky<S: AsRef<str>>(
    svc: S,
    proto: &str,
    port: u16,
    aff: Option<u32>,
    eps: &[(IpAddr, u16)],
) -> Vec<((String, String), (IpAddr, u16))> {
    match aff {
        Some(timeout) if !eps.is_empty() => eps
            .iter()
            .map(|ep| {
                (
                    affinity_names(svc.as_ref(), proto, port, ep, Some(timeout)),
                    *ep,
                )
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// Every (family, chain, set) an applied rule list owns, sorted. The same
/// object can be claimed by a service's ClusterIP rule and its NodePort rule;
/// the set collapses them to one owner.
fn affinity_objects(rules: &[Rule], nodes: &[NodeRule]) -> BTreeSet<(bool, String, String)> {
    let mut out: BTreeSet<(bool, String, String)> = rules
        .iter()
        .flat_map(|r| {
            sticky(&r.svc, r.proto, r.port, r.aff, &r.eps)
                .into_iter()
                .map(move |((set, chain), _)| (is_v6(&r.ip), chain, set))
        })
        .collect();
    out.extend(nodes.iter().flat_map(|n| {
        sticky(&n.svc, n.proto, n.svc_port, n.aff, &n.eps)
            .into_iter()
            .map(move |((set, chain), _)| (n.v6, chain, set))
    }));
    out
}

/// Delete lines for affinity objects the previous apply owned but the new
/// rule list does not. Chains and sets are compared independently: a timeout
/// change rotates only the set, while the chain the new rules still goto must
/// survive. Endpoint chains go before sets: a chain holds one of the only
/// references (`update @set`) an affinity set can have, the other ones living
/// in service rules this reconciliation has just rebuilt.
fn stale_affinity_lines(
    previous_rules: &[Rule],
    previous_nodes: &[NodeRule],
    rules: &[Rule],
    nodes: &[NodeRule],
    ip6_table: bool,
) -> Vec<String> {
    let current = affinity_objects(rules, nodes);
    let mut chains = Vec::new();
    let mut sets = Vec::new();
    for (v6, chain, set) in affinity_objects(previous_rules, previous_nodes) {
        if v6 && !ip6_table {
            continue;
        }
        let family = if v6 { "ip6" } else { "ip" };
        if !current.iter().any(|(c6, c, _)| *c6 == v6 && *c == chain) {
            chains.push(format!("delete chain {family} {TABLE} {chain}"));
        }
        if !current.iter().any(|(c6, _, s)| *c6 == v6 && *s == set) {
            sets.push(format!("delete set {family} {TABLE} {set}"));
        }
    }
    chains.append(&mut sets);
    chains
}

/// Delete lines for affinity objects left in the tables by a previous agent
/// process, parsed out of `nft -t list chains|sets` output: terse lines carry
/// the table name flanked by its family and the object name (and may carry a
/// leading kind word), and the unqualified list is the grammar every nft
/// accepts, a table spec is not. After a restart there is no history to diff,
/// and entries of a service deleted while the agent was down, or a timeout
/// changed then, must not survive into the new ruleset.
fn listed_stale_lines(
    listing: &str,
    kind: &str,
    prefix: &str,
    keep: &BTreeSet<&str>,
) -> Vec<String> {
    let mut lines = Vec::new();
    for term in listing.lines() {
        let tokens: Vec<&str> = term.split_whitespace().collect();
        let Some(at) = tokens.iter().position(|t| *t == TABLE) else {
            continue;
        };
        let (Some(family), Some(name)) = (at.checked_sub(1).map(|i| tokens[i]), tokens.get(at + 1))
        else {
            continue;
        };
        if !name.starts_with(prefix) || keep.contains(name) {
            continue;
        }
        lines.push(format!("delete {kind} {family} {TABLE} {name}"));
    }
    lines
}

async fn listed_stale_affinity_lines(rules: &[Rule], nodes: &[NodeRule]) -> Vec<String> {
    let current = affinity_objects(rules, nodes);
    let chains: BTreeSet<&str> = current.iter().map(|(_, c, _)| c.as_str()).collect();
    let sets: BTreeSet<&str> = current.iter().map(|(_, _, s)| s.as_str()).collect();
    let mut lines = Vec::new();
    for (kind, prefix, keep) in [("chain", "a-", &chains), ("set", "aff-", &sets)] {
        let plural = format!("{kind}s");
        let out = crate::wg::run_cmd("nft", &["-t", "list", &plural], None).await;
        match out {
            Ok(out) => lines.extend(listed_stale_lines(&out, kind, prefix, keep)),
            Err(e) if !missing_binary(&e) => {
                eprintln!("krab-agent: service proxy: affinity listing failed, retrying: {e}");
            }
            Err(_) => {}
        }
    }
    lines
}

fn is_v6(ip: &IpAddr) -> bool {
    matches!(ip, IpAddr::V6(_))
}

fn key(o: &Value) -> String {
    format!("{}/{}", ns(o), name(o))
}

type SlicePort = (String, u16, String);

fn publish_not_ready(svc: &Value) -> bool {
    svc["spec"]["publishNotReadyAddresses"].as_bool() == Some(true)
}

fn ready_addrs(
    slices: &BTreeMap<String, Value>,
    namespace: &str,
    svc: &str,
    address_type: &str,
    publish: bool,
) -> Vec<(IpAddr, Vec<SlicePort>)> {
    let mut out = Vec::new();
    for sl in slices.values() {
        if ns(sl) != namespace
            || s(sl, "/metadata/labels/kubernetes.io~1service-name") != svc
            || s(sl, "/addressType") != address_type
        {
            continue;
        }
        let ports: Vec<SlicePort> = sl["ports"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|p| {
                Some((
                    p["name"].as_str().unwrap_or("").to_string(),
                    u16::try_from(p["port"].as_u64()?).ok()?,
                    p["protocol"].as_str().unwrap_or("TCP").to_string(),
                ))
            })
            .collect();
        for e in sl["endpoints"].as_array().into_iter().flatten() {
            if e["conditions"]["ready"] == false && !publish {
                continue;
            }
            if let Some(ip) = e["addresses"][0]
                .as_str()
                .and_then(|a| a.parse::<IpAddr>().ok())
            {
                out.push((ip, ports.clone()));
            }
        }
    }
    out.sort_by_key(|(ip, _)| *ip);
    out
}

pub fn build_rules(
    services: &BTreeMap<String, Value>,
    slices: &BTreeMap<String, Value>,
) -> Vec<Rule> {
    let mut rules = Vec::new();
    for svc in services.values() {
        let mut vips: Vec<IpAddr> = match svc["spec"]["clusterIPs"].as_array() {
            Some(list) => list
                .iter()
                .filter_map(Value::as_str)
                .filter_map(|a| a.parse::<IpAddr>().ok())
                .collect(),
            None => s(svc, "/spec/clusterIP")
                .parse::<IpAddr>()
                .ok()
                .into_iter()
                .collect(),
        };
        vips.sort();
        vips.dedup();
        if vips.is_empty() {
            continue;
        }
        if s(svc, "/spec/type") == "ExternalName" {
            continue;
        }
        let publish = publish_not_ready(svc);
        let v4: Vec<(IpAddr, Vec<SlicePort>)> =
            ready_addrs(slices, ns(svc), name(svc), "IPv4", publish)
                .into_iter()
                .filter(|(ip, _)| !is_v6(ip))
                .collect();
        let v6: Vec<(IpAddr, Vec<SlicePort>)> =
            ready_addrs(slices, ns(svc), name(svc), "IPv6", publish)
                .into_iter()
                .filter(|(ip, _)| is_v6(ip))
                .collect();
        for sp in svc["spec"]["ports"].as_array().into_iter().flatten() {
            let proto = match sp["protocol"].as_str().unwrap_or("TCP") {
                "TCP" => "tcp",
                "UDP" => "udp",
                _ => continue,
            };
            let Some(port) = sp["port"].as_u64().and_then(|p| u16::try_from(p).ok()) else {
                continue;
            };
            let pname = sp["name"].as_str().unwrap_or("");
            let want_proto = proto.to_uppercase();
            let aff = affinity(svc);
            for vip in &vips {
                let addrs = if is_v6(vip) { &v6 } else { &v4 };
                let mut eps: Vec<(IpAddr, u16)> = addrs
                    .iter()
                    .filter_map(|(ip, ports)| {
                        ports
                            .iter()
                            .find(|(n, _, p)| n == pname && *p == want_proto)
                            .map(|(_, tp, _)| (*ip, *tp))
                    })
                    .collect();
                eps.sort();
                eps.dedup();
                rules.push(Rule {
                    svc: key(svc),
                    ip: *vip,
                    proto,
                    port,
                    eps,
                    aff,
                });
            }
        }
    }
    rules.sort_by_key(|r| (r.ip, r.proto, r.port));
    rules
}

fn node_port_addrs(
    slices: &BTreeMap<String, Value>,
    namespace: &str,
    svc: &str,
    local_node: &str,
    local_only: bool,
    publish: bool,
) -> Vec<(IpAddr, Vec<SlicePort>)> {
    let mut out = Vec::new();
    for sl in slices.values() {
        if ns(sl) != namespace || s(sl, "/metadata/labels/kubernetes.io~1service-name") != svc {
            continue;
        }
        let ports: Vec<SlicePort> = sl["ports"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|p| {
                Some((
                    p["name"].as_str().unwrap_or("").to_string(),
                    u16::try_from(p["port"].as_u64()?).ok()?,
                    p["protocol"].as_str().unwrap_or("TCP").to_string(),
                ))
            })
            .collect();
        for e in sl["endpoints"].as_array().into_iter().flatten() {
            if e["conditions"]["ready"] == false && !publish {
                continue;
            }
            if local_only && e["nodeName"].as_str().unwrap_or("") != local_node {
                continue;
            }
            if let Some(ip) = e["addresses"][0]
                .as_str()
                .and_then(|a| a.parse::<IpAddr>().ok())
            {
                out.push((ip, ports.clone()));
            }
        }
    }
    out.sort_by_key(|(ip, _)| *ip);
    out
}

pub fn build_node_rules(
    services: &BTreeMap<String, Value>,
    slices: &BTreeMap<String, Value>,
    local_node: &str,
) -> Vec<NodeRule> {
    let mut rules = Vec::new();
    // Upstream runs one proxier per family and only that family's table can
    // hold a no-endpoint verdict. A family no ready endpoint uses is not
    // served here at all, so skip it rather than open its nft table on a
    // single-stack node.
    let fam_ready = [false, true].map(|v6| {
        slices.values().any(|sl| {
            sl["endpoints"].as_array().into_iter().flatten().any(|e| {
                e["conditions"]["ready"] != false
                    && e["addresses"][0]
                        .as_str()
                        .and_then(|a| a.parse::<IpAddr>().ok())
                        .is_some_and(|ip| is_v6(&ip) == v6)
            })
        })
    });
    for svc in services.values() {
        if s(svc, "/spec/type") == "ExternalName" {
            continue;
        }
        let local_only = s(svc, "/spec/externalTrafficPolicy") == "Local";
        let publish = publish_not_ready(svc);
        let svc_id = key(svc);
        let aff = affinity(svc);
        let addrs = node_port_addrs(slices, ns(svc), name(svc), local_node, local_only, publish);
        let all_addrs = if local_only {
            node_port_addrs(slices, ns(svc), name(svc), local_node, false, publish)
        } else {
            addrs.clone()
        };
        for sp in svc["spec"]["ports"].as_array().into_iter().flatten() {
            let proto = match sp["protocol"].as_str().unwrap_or("TCP") {
                "TCP" => "tcp",
                "UDP" => "udp",
                _ => continue,
            };
            let Some(port) = sp["nodePort"].as_u64().and_then(|p| u16::try_from(p).ok()) else {
                continue;
            };
            let Some(svc_port) = sp["port"].as_u64().and_then(|p| u16::try_from(p).ok()) else {
                continue;
            };
            let pname = sp["name"].as_str().unwrap_or("");
            let want_proto = proto.to_uppercase();
            for v6 in [false, true] {
                let mut eps: Vec<(IpAddr, u16)> = addrs
                    .iter()
                    .filter(|(ip, _)| is_v6(ip) == v6)
                    .filter_map(|(ip, ports)| {
                        ports
                            .iter()
                            .find(|(n, _, p)| n == pname && *p == want_proto)
                            .map(|(_, tp, _)| (*ip, *tp))
                    })
                    .collect();
                eps.sort();
                eps.dedup();
                if eps.is_empty() {
                    if !fam_ready[usize::from(v6)] {
                        continue;
                    }
                    let has_cluster_eps = all_addrs.iter().any(|(ip, ports)| {
                        is_v6(ip) == v6
                            && ports.iter().any(|(n, _, p)| n == pname && *p == want_proto)
                    });
                    rules.push(NodeRule {
                        svc: svc_id.clone(),
                        proto,
                        port,
                        svc_port,
                        v6,
                        masq: false,
                        aff: None,
                        eps: Vec::new(),
                        gap: Some(if has_cluster_eps {
                            NodePortGap::Drop
                        } else {
                            NodePortGap::Reject
                        }),
                    });
                    continue;
                }
                rules.push(NodeRule {
                    svc: svc_id.clone(),
                    proto,
                    port,
                    svc_port,
                    v6,
                    masq: !local_only,
                    aff,
                    eps,
                    gap: None,
                });
            }
        }
    }
    rules.sort_by_key(|r| (r.v6, r.proto, r.port));
    rules
}

fn target(eps: &[(IpAddr, u16)], v6: bool) -> String {
    if eps.len() == 1 {
        let (ip, port) = &eps[0];
        return if v6 {
            format!("dnat to [{ip}]:{port}")
        } else {
            format!("dnat to {ip}:{port}")
        };
    }
    let map: Vec<String> = eps
        .iter()
        .enumerate()
        .map(|(i, (ip, p))| format!("{i} : {ip} . {p}"))
        .collect();
    if v6 {
        format!(
            "dnat ip6 addr . port to numgen random mod {} map {{ {} }}",
            eps.len(),
            map.join(", ")
        )
    } else {
        format!(
            "dnat to numgen random mod {} map {{ {} }}",
            eps.len(),
            map.join(", ")
        )
    }
}

type AffObject = (String, u32, &'static str, (IpAddr, u16));

fn table_script(family: &str, rules: &[&Rule], nodes: &[&NodeRule], adopt: bool) -> String {
    let v6 = family == "ip6";
    let key = if v6 { "ip6 daddr" } else { "ip daddr" };
    let saddr = if v6 { "ip6 saddr" } else { "ip saddr" };
    let atype = if v6 { "ipv6_addr" } else { "ipv4_addr" };
    let mut dnat = Vec::new();
    // Endpoint chains and affinity sets, keyed by chain name. One ServicePort
    // is claimed by its ClusterIP rule and, when it has a NodePort, by the
    // NodePort rule too; the map emits each object once, as upstream writes
    // one endpoint chain per endpoint that every service path jumps into.
    let mut aff_objects: BTreeMap<String, AffObject> = BTreeMap::new();
    let mut gaps = Vec::new();
    let mut masq = false;
    for n in nodes {
        if let Some(gap) = n.gap {
            let loopback = if v6 { "::1" } else { "127.0.0.0/8" };
            let verdict = match gap {
                NodePortGap::Drop => "drop",
                NodePortGap::Reject => "reject",
            };
            gaps.push(format!(
                "ct state new {key} != {loopback} {} dport {} {verdict}",
                n.proto, n.port
            ));
            continue;
        }
        let mark = if n.masq {
            masq = true;
            "meta mark set mark or 0x4000 "
        } else {
            ""
        };
        let head = format!("fib daddr type local {} dport {} {}", n.proto, n.port, mark);
        let Some(timeout) = n.aff else {
            dnat.push(format!("{head}{}", target(&n.eps, v6)));
            continue;
        };
        let mut pick = Vec::new();
        for (i, ep) in n.eps.iter().enumerate() {
            let (set, chain) = affinity_names(&n.svc, n.proto, n.svc_port, ep, Some(timeout));
            aff_objects.insert(chain.clone(), (set.clone(), timeout, n.proto, *ep));
            dnat.push(format!("{head}{saddr} @{set} goto {chain}"));
            pick.push(format!("{i} : goto {chain}"));
        }
        dnat.push(format!(
            "{head}numgen random mod {} vmap {{ {} }}",
            n.eps.len(),
            pick.join(", ")
        ));
    }
    for r in rules.iter().filter(|r| !r.eps.is_empty()) {
        let Some(timeout) = r.aff else {
            dnat.push(format!(
                "{key} {} {} dport {} {}",
                r.ip,
                r.proto,
                r.port,
                target(&r.eps, v6)
            ));
            continue;
        };
        let mut pick = Vec::new();
        for (i, ep) in r.eps.iter().enumerate() {
            let (set, chain) = affinity_names(&r.svc, r.proto, r.port, ep, Some(timeout));
            aff_objects.insert(chain.clone(), (set.clone(), timeout, r.proto, *ep));
            dnat.push(format!(
                "{key} {} {} dport {} {saddr} @{set} goto {chain}",
                r.ip, r.proto, r.port
            ));
            pick.push(format!("{i} : goto {chain}"));
        }
        dnat.push(format!(
            "{key} {} {} dport {} numgen random mod {} vmap {{ {} }}",
            r.ip,
            r.proto,
            r.port,
            r.eps.len(),
            pick.join(", ")
        ));
    }
    let mut aff_setup = String::new();
    let mut aff_chains = String::new();
    for (chain, (set, timeout, proto, ep)) in &aff_objects {
        let chain_ref = format!("{family} {TABLE} {chain}");
        aff_setup.push_str(&format!(
            "add set {family} {TABLE} {set} {{ type {atype}; flags dynamic, timeout; timeout {timeout}s; }}\nadd chain {chain_ref}\n"
        ));
        aff_chains.push_str(&format!(
            "flush chain {chain_ref}\nadd rule {chain_ref} update @{set} {{ {saddr} }}\nadd rule {chain_ref} meta l4proto {proto} {}\n",
            target(&[*ep], v6)
        ));
    }
    let mut vips: Vec<IpAddr> = rules.iter().map(|r| r.ip).collect();
    vips.sort();
    vips.dedup();
    let reject = if vips.is_empty() {
        Vec::new()
    } else {
        let list = vips
            .iter()
            .map(|ip| ip.to_string())
            .collect::<Vec<_>>()
            .join(", ");
        vec![format!("ct state new {key} {{ {list} }} reject")]
    };
    let mut reject_input = reject.clone();
    reject_input.extend(gaps);
    let postrouting = if masq {
        let mcast = if v6 { "ff00::/8" } else { "224.0.0.0/4" };
        vec![
            format!(
                "meta mark and 0x4000 == 0x4000 {key} != {mcast} meta mark set mark xor 0x4000 masquerade"
            ),
            format!(
                "meta mark and 0x4000 == 0x4000 {key} == {mcast} meta mark set mark xor 0x4000"
            ),
        ]
    } else {
        Vec::new()
    };
    let mut script = format!("table {family} {TABLE} {{}}\n");
    if adopt {
        for hook in ["input", "forward", "output"] {
            let chain = format!("{family} {TABLE} filter-{hook}");
            script.push_str(&format!(
                "add chain {chain} {{ type filter hook {hook} priority filter; policy accept; }}\nflush chain {chain}\ndelete chain {chain}\n"
            ));
        }
    }
    script.push_str(&aff_setup);
    script.push_str(&aff_chains);
    for (chain, hook, rules) in [
        ("prerouting", "nat hook prerouting priority dstnat", &dnat),
        ("output", "nat hook output priority -100", &dnat),
        (
            "postrouting",
            "nat hook postrouting priority srcnat",
            &postrouting,
        ),
        (
            "reject-input",
            "filter hook input priority filter - 10",
            &reject_input,
        ),
        (
            "reject-forward",
            "filter hook forward priority filter - 10",
            &reject,
        ),
        (
            "reject-output",
            "filter hook output priority filter - 10",
            &reject,
        ),
    ] {
        let chain = format!("{family} {TABLE} {chain}");
        script.push_str(&format!(
            "add chain {chain} {{ type {hook}; policy accept; }}\nflush chain {chain}\n"
        ));
        for rule in rules {
            script.push_str(&format!("add rule {chain} {rule}\n"));
        }
    }
    script
}

pub fn nft_script(rules: &[Rule]) -> String {
    nft_script_with_nodes(rules, &[])
}

pub fn nft_script_with_nodes(rules: &[Rule], nodes: &[NodeRule]) -> String {
    proxy_script(rules, nodes, false)
}

pub fn proxy_script(rules: &[Rule], nodes: &[NodeRule], adopt: bool) -> String {
    let v4: Vec<&Rule> = rules.iter().filter(|r| !is_v6(&r.ip)).collect();
    let n4: Vec<&NodeRule> = nodes.iter().filter(|n| !n.v6).collect();
    let mut out = table_script("ip", &v4, &n4, adopt);
    let v6: Vec<&Rule> = rules.iter().filter(|r| is_v6(&r.ip)).collect();
    let n6: Vec<&NodeRule> = nodes.iter().filter(|n| n.v6).collect();
    if !v6.is_empty() || !n6.is_empty() {
        out.push_str(&table_script("ip6", &v6, &n6, adopt));
    }
    out
}

fn has_ip6_table(tables: &str) -> bool {
    tables.lines().any(|line| {
        let mut words = line.split_whitespace();
        words.next() == Some("table") && words.next() == Some("ip6") && words.next() == Some(TABLE)
    })
}

fn script_with_cleanup(had_ip6: bool, script: &str) -> std::borrow::Cow<'_, str> {
    if had_ip6 && !has_ip6_table(script) {
        format!("destroy table ip6 {TABLE}\n{script}").into()
    } else {
        script.into()
    }
}

async fn apply_proxy_rules(
    previous: Option<(&[Rule], &[NodeRule])>,
    rules: &[Rule],
    nodes: &[NodeRule],
) -> std::io::Result<()> {
    let had_ip6 = match previous {
        Some((previous_rules, previous_nodes)) => {
            previous_rules.iter().any(|rule| is_v6(&rule.ip))
                || previous_nodes.iter().any(|rule| rule.v6)
        }
        None => has_ip6_table(&crate::wg::run_cmd("nft", &["list", "tables"], None).await?),
    };
    let script = proxy_script(rules, nodes, previous.is_none());
    let transaction = script_with_cleanup(had_ip6, &script);
    crate::wg::run_cmd("nft", &["-f", "-"], Some(transaction.as_bytes())).await?;
    let stale = match previous {
        Some((previous_rules, previous_nodes)) => stale_affinity_lines(
            previous_rules,
            previous_nodes,
            rules,
            nodes,
            has_ip6_table(&script),
        ),
        None => listed_stale_affinity_lines(rules, nodes).await,
    };
    if !stale.is_empty() {
        let cleanup = format!("{}\n", stale.join("\n"));
        if let Err(e) = crate::wg::run_cmd("nft", &["-f", "-"], Some(cleanup.as_bytes())).await
            && !missing_binary(&e)
        {
            eprintln!(
                "krab-agent: service proxy: affinity cleanup rolled back, {} stale objects retried at the next resync: {e}",
                stale.len()
            );
        }
    }
    Ok(())
}

/// One DNATed UDP service flow as conntrack records it: the client's original
/// tuple (service address and port) plus the reply tuple the NAT produced
/// (endpoint address and target port). Same k-tuple kube-proxy matches on in
/// pkg/proxy/conntrack/cleanup.go.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct UdpFlow {
    pub vip: IpAddr,
    pub port: u16,
    pub eip: IpAddr,
    pub tport: u16,
}

/// UDP flows whose backend vanished: present in the previously applied rules
/// but not served by the new ones. Backends that briefly disappeared and
/// returned are still served and stay untouched; TCP flows are never cleaned,
/// exactly like kube-proxy.
fn removed_udp_flows(previous: &[Rule], rules: &[Rule]) -> Vec<UdpFlow> {
    let mut out = BTreeSet::new();
    for prev in previous.iter().filter(|r| r.proto == "udp") {
        for (eip, tport) in &prev.eps {
            let served = rules.iter().any(|r| {
                r.proto == "udp"
                    && r.ip == prev.ip
                    && r.port == prev.port
                    && r.eps.contains(&(*eip, *tport))
            });
            if !served {
                out.insert(UdpFlow {
                    vip: prev.ip,
                    port: prev.port,
                    eip: *eip,
                    tport: *tport,
                });
            }
        }
    }
    out.into_iter().collect()
}

/// Serving UDP endpoints per NodePort the way CleanStaleEntries maps
/// `*:NodePort` to them: every ready endpoint of the service, ready in either
/// address family, traffic policies and topology ignored, so a service change
/// does not kill existing flows. A service without a ready endpoint is absent:
/// its flows age out instead of being cleared.
fn served_udp_nodeports(
    services: &BTreeMap<String, Value>,
    slices: &BTreeMap<String, Value>,
) -> BTreeMap<u16, BTreeSet<(IpAddr, u16)>> {
    let mut out: BTreeMap<u16, BTreeSet<(IpAddr, u16)>> = BTreeMap::new();
    for svc in services.values() {
        if s(svc, "/spec/type") == "ExternalName" {
            continue;
        }
        let addrs = node_port_addrs(
            slices,
            ns(svc),
            name(svc),
            "",
            false,
            publish_not_ready(svc),
        );
        for sp in svc["spec"]["ports"].as_array().into_iter().flatten() {
            if sp["protocol"].as_str().unwrap_or("TCP") != "UDP" {
                continue;
            }
            let Some(port) = sp["nodePort"].as_u64().and_then(|p| u16::try_from(p).ok()) else {
                continue;
            };
            let pname = sp["name"].as_str().unwrap_or("");
            let eps: BTreeSet<(IpAddr, u16)> = addrs
                .iter()
                .filter_map(|(ip, ports)| {
                    ports
                        .iter()
                        .find(|(n, _, p)| n == pname && p == "UDP")
                        .map(|(_, tp, _)| (*ip, *tp))
                })
                .collect();
            if eps.is_empty() {
                continue;
            }
            out.entry(port).or_default().extend(eps);
        }
    }
    out
}

/// Kernel UDP flows that hit a ClusterIP:port this proxy serves but are not
/// DNATed to one of its current endpoints, plus flows a NodePort still sticks
/// to although that endpoint no longer serves the service. NodePort flows are
/// matched by port alone, without the service address, as `filterForPortNAT`
/// does. Flows of services without serving endpoints and of addresses outside
/// the proxy are left alone, as in CleanStaleEntries.
fn stale_udp_flows(
    rules: &[Rule],
    nodeports: &BTreeMap<u16, BTreeSet<(IpAddr, u16)>>,
    flows: &[UdpFlow],
) -> Vec<UdpFlow> {
    let mut out = BTreeSet::new();
    for r in rules.iter().filter(|r| r.proto == "udp") {
        if r.eps.is_empty() {
            continue;
        }
        for f in flows {
            if f.vip == r.ip && f.port == r.port && !r.eps.contains(&(f.eip, f.tport)) {
                out.insert(*f);
            }
        }
    }
    for f in flows {
        if let Some(served) = nodeports.get(&f.port)
            && !served.contains(&(f.eip, f.tport))
        {
            out.insert(*f);
        }
    }
    out.into_iter().collect()
}

/// Parses one `conntrack -L` line: the first dst/dport tokens are the original
/// tuple (pre-NAT service address), the second src/sport the reply tuple
/// (post-NAT endpoint). Markers like `[UNREPLIED]` carry no `=` and are skipped.
fn parse_conntrack_line(line: &str) -> Option<UdpFlow> {
    let (mut srcs, mut dsts, mut sports, mut dports) = (0, 0, 0, 0);
    let (mut vip, mut port, mut eip, mut tport) = (None, None, None, None);
    for token in line.split_whitespace() {
        let Some((key, value)) = token.split_once('=') else {
            continue;
        };
        match key {
            "src" => {
                if srcs == 1 {
                    eip = value.parse().ok();
                }
                srcs += 1;
            }
            "dst" => {
                if dsts == 0 {
                    vip = value.parse().ok();
                }
                dsts += 1;
            }
            "sport" => {
                if sports == 1 {
                    tport = value.parse().ok();
                }
                sports += 1;
            }
            "dport" => {
                if dports == 0 {
                    port = value.parse().ok();
                }
                dports += 1;
            }
            _ => {}
        }
    }
    Some(UdpFlow {
        vip: vip?,
        port: port?,
        eip: eip?,
        tport: tport?,
    })
}

fn conntrack_delete_args(flow: &UdpFlow) -> Vec<String> {
    vec![
        "-D".into(),
        "-p".into(),
        "udp".into(),
        "--orig-dst".into(),
        flow.vip.to_string(),
        "--orig-port-dst".into(),
        flow.port.to_string(),
        "--reply-src".into(),
        flow.eip.to_string(),
        "--reply-port-src".into(),
        flow.tport.to_string(),
    ]
}

async fn list_udp_flows() -> std::io::Result<Vec<UdpFlow>> {
    let out = crate::wg::run_cmd("conntrack", &["-L", "-p", "udp"], None).await?;
    Ok(out.lines().filter_map(parse_conntrack_line).collect())
}

async fn delete_udp_flow(flow: &UdpFlow) -> std::io::Result<()> {
    let args = conntrack_delete_args(flow);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    crate::wg::run_cmd("conntrack", &args, None)
        .await
        .map(|_| ())
}

fn missing_binary(e: &std::io::Error) -> bool {
    e.kind() == std::io::ErrorKind::NotFound
}

/// conntrack exits non-zero when its filter matched nothing; that means the
/// flow is already gone, not that the deletion failed. conntrack-tools 1.4.9
/// (Alpine) reports "0 flow entries have been deleted." while older 1.4.x
/// printed "such conntrack doesn't exist".
fn flow_already_gone(e: &std::io::Error) -> bool {
    let m = e.to_string();
    m.contains("not found")
        || m.contains("does not exist")
        || m.contains("such conntrack doesn't exist")
        || m.contains("0 flow entries have been deleted")
}

fn cluster_ips(svc: &Value) -> Vec<IpAddr> {
    match svc["spec"]["clusterIPs"].as_array() {
        Some(list) => list
            .iter()
            .filter_map(Value::as_str)
            .filter_map(|a| a.parse::<IpAddr>().ok())
            .collect(),
        None => s(svc, "/spec/clusterIP")
            .parse::<IpAddr>()
            .ok()
            .into_iter()
            .collect(),
    }
}

pub fn dns_records(
    services: &BTreeMap<String, Value>,
    slices: &BTreeMap<String, Value>,
    domain: &str,
) -> BTreeMap<String, Vec<IpAddr>> {
    let mut out: BTreeMap<String, Vec<IpAddr>> = BTreeMap::new();
    for svc in services.values() {
        if s(svc, "/spec/type") == "ExternalName" {
            continue;
        }
        let fqdn = format!("{}.{}.svc.{domain}", name(svc), ns(svc));
        match s(svc, "/spec/clusterIP") {
            "None" => {
                let publish = publish_not_ready(svc);
                let ips: BTreeSet<IpAddr> = ["IPv4", "IPv6"]
                    .iter()
                    .flat_map(|t| ready_addrs(slices, ns(svc), name(svc), t, publish))
                    .map(|(ip, _)| ip)
                    .collect();
                if !ips.is_empty() {
                    out.insert(fqdn.clone(), ips.into_iter().collect());
                }
                for (ip, host) in endpoint_hosts(slices, ns(svc), name(svc), publish) {
                    out.entry(format!("{host}.{fqdn}")).or_default().push(ip);
                }
            }
            _ => {
                let ips: BTreeSet<IpAddr> = cluster_ips(svc).into_iter().collect();
                if !ips.is_empty() {
                    out.insert(fqdn, ips.into_iter().collect());
                }
            }
        }
    }
    out
}

pub fn dns_ptr_records(
    services: &BTreeMap<String, Value>,
    domain: &str,
) -> BTreeMap<String, Vec<String>> {
    let mut out = BTreeMap::new();
    for svc in services.values() {
        if s(svc, "/spec/type") == "ExternalName" || s(svc, "/spec/clusterIP") == "None" {
            continue;
        }
        let fqdn = format!("{}.{}.svc.{domain}", name(svc), ns(svc));
        for ip in cluster_ips(svc) {
            out.insert(reverse_name(&ip), vec![fqdn.clone()]);
        }
    }
    out
}

pub fn dns_cname_records(
    services: &BTreeMap<String, Value>,
    domain: &str,
) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for svc in services.values() {
        if s(svc, "/spec/type") != "ExternalName" {
            continue;
        }
        let target = s(svc, "/spec/externalName");
        if target.is_empty() {
            continue;
        }
        out.insert(
            format!("{}.{}.svc.{domain}", name(svc), ns(svc)),
            target.to_string(),
        );
    }
    out
}

fn endpoint_hosts(
    slices: &BTreeMap<String, Value>,
    namespace: &str,
    svc: &str,
    publish: bool,
) -> Vec<(IpAddr, String)> {
    let mut out: Vec<(IpAddr, String)> = Vec::new();
    for sl in slices.values() {
        if ns(sl) != namespace || s(sl, "/metadata/labels/kubernetes.io~1service-name") != svc {
            continue;
        }
        for e in sl["endpoints"].as_array().into_iter().flatten() {
            if e["conditions"]["ready"] == false && !publish {
                continue;
            }
            let host = e["hostname"]
                .as_str()
                .filter(|h| !h.is_empty())
                .map(str::to_string);
            for a in e["addresses"].as_array().into_iter().flatten() {
                let Some(a) = a.as_str() else { continue };
                let Ok(ip) = a.parse::<IpAddr>() else {
                    continue;
                };
                out.push((
                    ip,
                    host.clone().unwrap_or_else(|| a.replace(['.', ':'], "-")),
                ));
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

fn headless_targets(
    slices: &BTreeMap<String, Value>,
    namespace: &str,
    svc: &str,
    publish: bool,
) -> Vec<(String, SlicePort)> {
    let mut out: Vec<(String, SlicePort)> = Vec::new();
    for sl in slices.values() {
        if ns(sl) != namespace || s(sl, "/metadata/labels/kubernetes.io~1service-name") != svc {
            continue;
        }
        let ports: Vec<SlicePort> = sl["ports"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|p| {
                Some((
                    p["name"].as_str().unwrap_or("").to_string(),
                    u16::try_from(p["port"].as_u64()?).ok()?,
                    p["protocol"].as_str().unwrap_or("TCP").to_string(),
                ))
            })
            .collect();
        for e in sl["endpoints"].as_array().into_iter().flatten() {
            if e["conditions"]["ready"] == false && !publish {
                continue;
            }
            let Some(addr) = e["addresses"][0].as_str() else {
                continue;
            };
            let host = e["hostname"]
                .as_str()
                .filter(|h| !h.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| addr.replace(['.', ':'], "-"));
            for p in &ports {
                out.push((host.clone(), p.clone()));
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

pub fn dns_srv_records(
    services: &BTreeMap<String, Value>,
    slices: &BTreeMap<String, Value>,
    domain: &str,
) -> BTreeMap<String, Vec<SrvRecord>> {
    let mut out = BTreeMap::new();
    for svc in services.values() {
        if s(svc, "/spec/type") == "ExternalName" {
            continue;
        }
        let fqdn = format!("{}.{}.svc.{domain}", name(svc), ns(svc));
        let headless = s(svc, "/spec/clusterIP") == "None";
        let targets = if headless {
            Some(headless_targets(
                slices,
                ns(svc),
                name(svc),
                publish_not_ready(svc),
            ))
        } else {
            None
        };
        for sp in svc["spec"]["ports"].as_array().into_iter().flatten() {
            let Some(pname) = sp["name"].as_str().filter(|n| !n.is_empty()) else {
                continue;
            };
            let want_proto = sp["protocol"]
                .as_str()
                .unwrap_or("TCP")
                .to_ascii_uppercase();
            let proto = want_proto.to_ascii_lowercase();
            let key = format!("_{pname}._{proto}.{fqdn}");
            let mut recs: Vec<SrvRecord> = match &targets {
                Some(targets) => targets
                    .iter()
                    .filter(|(_, (n, _, p))| n.eq_ignore_ascii_case(pname) && *p == want_proto)
                    .map(|(host, (_, port, _))| SrvRecord {
                        priority: 0,
                        weight: 100,
                        port: *port,
                        target: format!("{host}.{fqdn}"),
                    })
                    .collect(),
                None => sp["port"]
                    .as_u64()
                    .and_then(|p| u16::try_from(p).ok())
                    .map(|port| {
                        vec![SrvRecord {
                            priority: 0,
                            weight: 100,
                            port,
                            target: fqdn.clone(),
                        }]
                    })
                    .unwrap_or_default(),
            };
            recs.sort_by(|a, b| (&a.target, a.port).cmp(&(&b.target, b.port)));
            recs.dedup();
            if recs.len() > 1 {
                let weight = (100 / recs.len()).max(1) as u16;
                for rec in &mut recs {
                    rec.weight = weight;
                }
            }
            if !recs.is_empty() {
                out.insert(key, recs);
            }
        }
    }
    out
}

/// The node's own resolver, read the way glibc reads it: whitespace after
/// `nameserver` (tabs included), IPv4 preferred, IPv6 accepted.
fn pick_resolver(text: &str) -> Option<SocketAddr> {
    let mut v6 = None;
    for line in text.lines() {
        let mut fields = line.split_whitespace();
        if fields.next() != Some("nameserver") {
            continue;
        }
        // A scoped address (fe80::1%eth0) is not a valid send-to target.
        let Some(raw) = fields.next() else { continue };
        if raw.contains('%') {
            continue;
        }
        if let Ok(a) = raw.parse::<Ipv4Addr>() {
            if !a.is_unspecified() {
                return Some((a, 53).into());
            }
        } else if v6.is_none()
            && let Ok(a) = raw.parse::<Ipv6Addr>()
            && !a.is_unspecified()
            // Link-local without a scope is not a send-to target either (Linux
            // wants `%iface`).
            && !a.is_unicast_link_local()
        {
            v6 = Some(a);
        }
    }
    v6.map(|a| (a, 53).into())
}

fn host_resolver(path: &Path) -> Option<SocketAddr> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|t| pick_resolver(&t))
}

/// Out-of-cluster DNS upstream, in the spirit of kubelet's ClusterDNS: while
/// the kube-dns service has ready endpoints, forward there so a changed
/// cluster DNS configuration (Corefile forwards, stub domains) reaches Pods
/// served by krab-dns. Without those endpoints — a cluster without cluster
/// DNS, or one whose DNS is not up yet — the node's own resolver answers, as
/// before. Ready endpoints are the pod IPs the service proxy already DNATs
/// to, so they are reachable from the node.
fn cluster_upstream(
    services: &BTreeMap<String, Value>,
    slices: &BTreeMap<String, Value>,
) -> Option<SocketAddr> {
    let svc = services.get("kube-system/kube-dns")?;
    if s(svc, "/spec/type") == "ExternalName" {
        return None;
    }
    ["IPv4", "IPv6"].iter().find_map(|family| {
        ready_addrs(slices, "kube-system", "kube-dns", family, false)
            .first()
            .map(|(ip, _)| (*ip, 53).into())
    })
}

async fn serve_dns(bind: IpAddr, domain: String, records: Records, upstream: Upstream) {
    let sock = loop {
        match UdpSocket::bind(SocketAddr::new(bind, 53)).await {
            Ok(s) => break s,
            Err(_) => tokio::time::sleep(Duration::from_secs(2)).await,
        }
    };
    krab_dns::serve(
        sock,
        records,
        DnsConfig {
            zone_suffix: domain,
            upstream,
            upstream_timeout: Duration::from_secs(3),
            ..DnsConfig::default()
        },
    )
    .await;
}

fn apply_all(m: &mut BTreeMap<String, Value>, msg: Msg) -> bool {
    match msg {
        Msg::Reset(items) => {
            *m = items.into_iter().map(|o| (key(&o), o)).collect();
            return true;
        }
        Msg::Upsert(o) => {
            m.insert(key(&o), o);
        }
        Msg::Delete(o) => {
            m.remove(&key(&o));
        }
        Msg::Stale => {}
    }
    false
}

fn sync_store(store: &MemStore, services: &BTreeMap<String, Value>) {
    let mut keep = BTreeSet::new();
    for (k, svc) in services {
        let skey = format!("services/{k}");
        keep.insert(skey.clone());
        let mut o = svc.clone();
        if let Some(m) = o["metadata"].as_object_mut() {
            m.remove("managedFields");
        }
        o["metadata"]["annotations"] = json!({"krab.io/routed-clusterip": "true"});
        match util::get(store, &skey) {
            Some(cur) if cur["spec"] == o["spec"] => {}
            Some(_) => {
                util::update(store, &skey, |c| {
                    c["spec"] = o["spec"].clone();
                    true
                });
            }
            None => {
                util::create(store, &skey, o);
            }
        }
    }
    for (k, _) in util::list(store, "services/") {
        if !keep.contains(&k) {
            util::delete(store, &k);
        }
    }
}

fn sync_endpoints(store: &MemStore, endpoints: &BTreeMap<String, Value>) {
    let mut keep = BTreeSet::new();
    for (k, ep) in endpoints {
        let skey = format!("endpoints/{k}");
        keep.insert(skey.clone());
        match util::get(store, &skey) {
            Some(cur) if cur["subsets"] == ep["subsets"] => {}
            Some(_) => {
                util::update(store, &skey, |c| {
                    c["subsets"] = ep["subsets"].clone();
                    true
                });
            }
            None => {
                util::create(store, &skey, ep.clone());
            }
        }
    }
    for (k, _) in util::list(store, "endpoints/") {
        if !keep.contains(&k) {
            util::delete(store, &k);
        }
    }
}

/// Mirrors core/v1 Endpoints into the agent store so the kubelet can derive
/// per-Pod service aliases. Only run when service aliases are enabled.
pub async fn mirror_endpoints(c: Arc<Client>, store: Arc<MemStore>) {
    let (tx, mut rx) = mpsc::channel(64);
    tokio::spawn(watcher::run(c, "/api/v1/endpoints".into(), tx));
    let mut items: BTreeMap<String, Value> = BTreeMap::new();
    loop {
        let Some(m) = rx.recv().await else { return };
        apply_all(&mut items, m);
        while let Ok(m) = rx.try_recv() {
            apply_all(&mut items, m);
        }
        sync_endpoints(&store, &items);
    }
}

pub async fn run(c: Arc<Client>, store: Arc<MemStore>, o: Opts) {
    let (stx, mut srx) = mpsc::channel(64);
    let (etx, mut erx) = mpsc::channel(64);
    tokio::spawn(watcher::run(c.clone(), "/api/v1/services".into(), stx));
    if o.proxy || o.dns.is_some() {
        tokio::spawn(watcher::run(
            c.clone(),
            "/apis/discovery.k8s.io/v1/endpointslices".into(),
            etx,
        ));
    }
    let records = Records::new();
    let domain = o.dns.as_ref().map(|(_, d)| d.clone()).unwrap_or_default();
    let resolv_conf = Path::new("/etc/resolv.conf");
    let dns_upstream = o
        .dns
        .as_ref()
        .and_then(|_| host_resolver(resolv_conf))
        .map(Upstream::new)
        .unwrap_or_default();
    if let Some((bind, d)) = &o.dns {
        tokio::spawn(serve_dns(
            IpAddr::V4(*bind),
            d.clone(),
            records.clone(),
            dns_upstream.clone(),
        ));
    }
    if let (Some((_, d)), Some(gw6)) = (&o.dns, &o.dns6) {
        tokio::spawn(serve_dns(
            IpAddr::V6(*gw6),
            d.clone(),
            records.clone(),
            dns_upstream.clone(),
        ));
    }
    let mut services: BTreeMap<String, Value> = BTreeMap::new();
    let mut slices: BTreeMap<String, Value> = BTreeMap::new();
    let mut services_loaded = false;
    let mut slices_loaded = false;
    let mut applied: Option<(Vec<Rule>, Vec<NodeRule>)> = None;
    let mut pending_flows: Vec<UdpFlow> = Vec::new();
    let mut reconcile_flows = false;
    let mut list_fails = 0u32;
    let mut flush_fails = 0u32;
    let mut conntrack_off = false;
    let mut last_dns: BTreeMap<String, Vec<IpAddr>> = BTreeMap::new();
    let mut last_srv: BTreeMap<String, Vec<SrvRecord>> = BTreeMap::new();
    let mut last_ptr: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut last_cname: BTreeMap<String, String> = BTreeMap::new();
    let mut last_up: Option<SocketAddr> = dns_upstream.addr();
    let mut tick = tokio::time::interval(Duration::from_secs(30));
    loop {
        tokio::select! {
            m = srx.recv() => match m { Some(m) => services_loaded |= apply_all(&mut services, m), None => return },
            m = erx.recv(), if o.proxy || o.dns.is_some() => match m { Some(m) => slices_loaded |= apply_all(&mut slices, m), None => return },
            _ = tick.tick() => applied = None,
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        while let Ok(m) = srx.try_recv() {
            services_loaded |= apply_all(&mut services, m);
        }
        while let Ok(m) = erx.try_recv() {
            slices_loaded |= apply_all(&mut slices, m);
        }
        sync_store(&store, &services);
        if o.proxy && services_loaded && slices_loaded {
            let next = (
                build_rules(&services, &slices),
                build_node_rules(&services, &slices, &o.node),
            );
            if applied.as_ref() != Some(&next) {
                match apply_proxy_rules(
                    applied.as_ref().map(|(r, n)| (r.as_slice(), n.as_slice())),
                    &next.0,
                    &next.1,
                )
                .await
                {
                    Ok(()) => {
                        match applied.as_ref() {
                            Some((previous, _)) => {
                                pending_flows.extend(removed_udp_flows(previous, &next.0))
                            }
                            None => reconcile_flows = true,
                        }
                        pending_flows.sort();
                        pending_flows.dedup();
                        applied = Some(next);
                    }
                    Err(e) => eprintln!("krab-agent: service proxy: {e}"),
                }
            }
            if reconcile_flows && !conntrack_off {
                match list_udp_flows().await {
                    Ok(flows) => {
                        list_fails = 0;
                        if let Some((rules, _)) = applied.as_ref() {
                            let nodeports = served_udp_nodeports(&services, &slices);
                            pending_flows.extend(stale_udp_flows(rules, &nodeports, &flows));
                            pending_flows.sort();
                            pending_flows.dedup();
                        }
                        reconcile_flows = false;
                    }
                    Err(e) if missing_binary(&e) => {
                        conntrack_off = true;
                        reconcile_flows = false;
                        eprintln!(
                            "krab-agent: service proxy: {e}; stale UDP service flows will age out on their own"
                        );
                    }
                    Err(e) => {
                        list_fails += 1;
                        if list_fails >= 5 {
                            conntrack_off = true;
                            reconcile_flows = false;
                            eprintln!(
                                "krab-agent: service proxy: conntrack list kept failing ({e}); giving up, stale UDP service flows will age out on their own"
                            );
                        } else {
                            eprintln!(
                                "krab-agent: service proxy: conntrack list failed, retrying: {e}"
                            );
                        }
                    }
                }
            }
            if !pending_flows.is_empty() && !conntrack_off {
                let (mut removed_ok, mut any_fail) = (0usize, false);
                let mut i = 0;
                while i < pending_flows.len() {
                    let flow = pending_flows[i];
                    match delete_udp_flow(&flow).await {
                        Ok(()) => {
                            removed_ok += 1;
                            pending_flows.remove(i);
                        }
                        Err(e) if missing_binary(&e) => {
                            conntrack_off = true;
                            pending_flows.clear();
                            eprintln!(
                                "krab-agent: service proxy: {e}; stale UDP service flows will age out on their own"
                            );
                            break;
                        }
                        Err(e) if flow_already_gone(&e) => {
                            removed_ok += 1;
                            pending_flows.remove(i);
                        }
                        Err(e) => {
                            any_fail = true;
                            eprintln!(
                                "krab-agent: service proxy: conntrack delete udp {}:{} -> {}:{} failed, retrying: {e}",
                                flow.vip, flow.port, flow.eip, flow.tport
                            );
                            i += 1;
                        }
                    }
                }
                if any_fail && removed_ok == 0 && !conntrack_off {
                    flush_fails += 1;
                    if flush_fails >= 5 {
                        conntrack_off = true;
                        pending_flows.clear();
                        eprintln!(
                            "krab-agent: service proxy: conntrack deletes kept failing; giving up, stale UDP service flows will age out on their own"
                        );
                    }
                } else if removed_ok > 0 {
                    flush_fails = 0;
                }
            }
        }
        if o.dns.is_some() {
            let want_up =
                cluster_upstream(&services, &slices).or_else(|| host_resolver(resolv_conf));
            if last_up != want_up {
                match want_up {
                    Some(addr) => dns_upstream.set(addr),
                    None => dns_upstream.clear(),
                }
                last_up = want_up;
            }
            let want = dns_records(&services, &slices, &domain);
            for (n, ips) in &want {
                if last_dns.get(n) != Some(ips) {
                    records.set(n, ips.clone()).await;
                }
            }
            for n in last_dns.keys().filter(|n| !want.contains_key(*n)) {
                records.remove(n).await;
            }
            last_dns = want;
            let want_srv = dns_srv_records(&services, &slices, &domain);
            for (n, recs) in &want_srv {
                if last_srv.get(n) != Some(recs) {
                    records.set_srv(n, recs.clone()).await;
                }
            }
            for n in last_srv.keys().filter(|n| !want_srv.contains_key(*n)) {
                records.remove_srv(n).await;
            }
            last_srv = want_srv;
            let want_ptr = dns_ptr_records(&services, &domain);
            for (n, targets) in &want_ptr {
                if last_ptr.get(n) != Some(targets) {
                    records.set_ptr(n, targets.clone()).await;
                }
            }
            for n in last_ptr.keys().filter(|n| !want_ptr.contains_key(*n)) {
                records.remove_ptr(n).await;
            }
            last_ptr = want_ptr;
            let want_cname = dns_cname_records(&services, &domain);
            for (n, target) in &want_cname {
                if last_cname.get(n) != Some(target) {
                    records.set_cname(n, target.clone()).await;
                }
            }
            for n in last_cname.keys().filter(|n| !want_cname.contains_key(*n)) {
                records.remove_cname(n).await;
            }
            last_cname = want_cname;
        }
    }
}

pub async fn teardown() {
    let _ = crate::wg::run_cmd("nft", &["delete", "table", "ip", TABLE], None).await;
    let _ = crate::wg::run_cmd("nft", &["delete", "table", "ip6", TABLE], None).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::net::Ipv6Addr;

    fn svc(n: &str, ip: &str, ports: Value) -> Value {
        json!({"metadata": {"name": n, "namespace": "d"}, "spec": {"clusterIP": ip, "ports": ports}})
    }

    fn ep(n: &str, ip: &str) -> Value {
        json!({"metadata": {"name": n, "namespace": "d", "resourceVersion": "1"},
               "subsets": [{"addresses": [{"ip": ip}], "ports": [{"port": 80}]}]})
    }

    #[test]
    fn sync_endpoints_mirrors_updates_and_prunes() {
        let store = MemStore::new(1 << 20, 64);
        util::create(&store, "services/d/web", svc("web", "10.0.0.1", json!([])));
        let mut eps = BTreeMap::new();
        eps.insert("d/web".to_string(), ep("web", "10.42.0.5"));
        sync_endpoints(&store, &eps);
        let stored = util::get(&store, "endpoints/d/web").unwrap();
        assert_eq!(s(&stored, "/metadata/name"), "web");
        assert_eq!(stored["subsets"][0]["addresses"][0]["ip"], "10.42.0.5");
        // Unchanged subsets are not rewritten.
        util::update(&store, "endpoints/d/web", |c| {
            c["marker"] = json!("keep");
            true
        });
        sync_endpoints(&store, &eps);
        let stored = util::get(&store, "endpoints/d/web").unwrap();
        assert_eq!(stored["marker"], "keep");
        // A subset change is mirrored.
        eps.insert("d/web".to_string(), ep("web", "10.42.0.9"));
        sync_endpoints(&store, &eps);
        let stored = util::get(&store, "endpoints/d/web").unwrap();
        assert_eq!(stored["subsets"][0]["addresses"][0]["ip"], "10.42.0.9");
        // Endpoints gone from the API are removed; other prefixes survive.
        eps.remove("d/web");
        sync_endpoints(&store, &eps);
        assert!(util::get(&store, "endpoints/d/web").is_none());
        assert!(util::get(&store, "services/d/web").is_some());
    }

    #[test]
    fn pick_resolver_matches_glibc_whitespace_and_families() {
        assert_eq!(
            pick_resolver("nameserver\t1.1.1.1\n").unwrap(),
            SocketAddr::from((Ipv4Addr::new(1, 1, 1, 1), 53))
        );
        // v4 wins even when listed second.
        assert_eq!(
            pick_resolver("nameserver fe80:1::9\nnameserver\t9.9.9.9\n").unwrap(),
            SocketAddr::from((Ipv4Addr::new(9, 9, 9, 9), 53))
        );
        assert_eq!(
            pick_resolver("nameserver fe80::1%eth0\nnameserver 2001:db8::1\noptions edns0\n")
                .unwrap(),
            SocketAddr::from((Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1), 53))
        );
        assert_eq!(pick_resolver("nameserver 0.0.0.0\nnameserver ::\n"), None);
        assert_eq!(pick_resolver("nameserver fe80::1%eth0\n"), None);
        assert_eq!(pick_resolver("nameserver fe80::1\n"), None);
        assert_eq!(
            pick_resolver("nameserver fe80::abcd\nnameserver 2001:db8::1\n").unwrap(),
            SocketAddr::from((Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1), 53))
        );
        assert_eq!(pick_resolver(""), None);
    }

    #[test]
    fn host_resolver_requires_a_usable_nameserver() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("resolv.conf");
        assert_eq!(host_resolver(&path), None);
        std::fs::write(&path, "nameserver ::\nnameserver fe80::1%eth0\n").unwrap();
        assert_eq!(host_resolver(&path), None);
        std::fs::write(&path, "nameserver 192.0.2.53\n").unwrap();
        assert_eq!(host_resolver(&path), Some("192.0.2.53:53".parse().unwrap()));
    }

    fn slice(n: &str, svcname: &str, eps: Value, ports: Value) -> Value {
        json!({"metadata": {"name": n, "namespace": "d", "labels": {"kubernetes.io/service-name": svcname}},
            "addressType": "IPv4", "endpoints": eps, "ports": ports})
    }

    fn maps() -> (BTreeMap<String, Value>, BTreeMap<String, Value>) {
        let mut sv = BTreeMap::new();
        sv.insert(
            "d/web".into(),
            svc(
                "web",
                "10.43.0.5",
                json!([{"name": "http", "port": 80, "protocol": "TCP", "targetPort": "p"}]),
            ),
        );
        sv.insert(
            "d/none".into(),
            svc("none", "10.43.0.6", json!([{"port": 80}])),
        );
        sv.insert("d/hl".into(), svc("hl", "None", json!([{"port": 80}])));
        let mut sl = BTreeMap::new();
        sl.insert(
            "d/web-a".into(),
            slice(
                "web-a",
                "web",
                json!([
                    {"addresses": ["10.42.1.3"], "conditions": {"ready": true}},
                    {"addresses": ["10.42.2.4"]},
                    {"addresses": ["10.42.2.9"], "conditions": {"ready": false}}
                ]),
                json!([{"name": "http", "port": 8080, "protocol": "TCP"}]),
            ),
        );
        sl.insert(
            "d/hl-a".into(),
            slice(
                "hl-a",
                "hl",
                json!([{"addresses": ["10.42.1.7"]}]),
                json!([{"port": 80}]),
            ),
        );
        (sv, sl)
    }

    #[test]
    fn rules_use_ready_endpoints_and_target_ports() {
        let (sv, sl) = maps();
        let r = build_rules(&sv, &sl);
        assert_eq!(r.len(), 2);
        assert_eq!(
            r[0].eps,
            vec![
                (IpAddr::from(Ipv4Addr::new(10, 42, 1, 3)), 8080),
                (IpAddr::from(Ipv4Addr::new(10, 42, 2, 4)), 8080)
            ]
        );
        assert_eq!(
            r[1],
            Rule {
                svc: "d/none".into(),
                ip: IpAddr::from(Ipv4Addr::new(10, 43, 0, 6)),
                proto: "tcp",
                port: 80,
                eps: vec![],
                aff: None,
            }
        );
        let s = nft_script(&r);
        assert!(s.contains("ip daddr 10.43.0.5 tcp dport 80 dnat to numgen random mod 2 map { 0 : 10.42.1.3 . 8080, 1 : 10.42.2.4 . 8080 }"));
        assert!(s.starts_with("table ip krab_svc {}\nadd chain ip krab_svc prerouting"));
        assert_eq!(s.matches("dnat to numgen").count(), 2);
        assert!(!s.contains("ip6"));
    }

    fn np_svc(n: &str, policy: &str) -> Value {
        let mut s = json!({"metadata": {"name": n, "namespace": "d"}, "spec": {
            "clusterIP": "10.43.0.9", "type": "NodePort",
            "ports": [{"name": "http", "port": 80, "protocol": "TCP", "nodePort": 30080}]}});
        if !policy.is_empty() {
            s["spec"]["externalTrafficPolicy"] = json!(policy);
        }
        s
    }

    fn np_slice(svcname: &str, addrs: Value) -> Value {
        slice(
            "np-a",
            svcname,
            addrs,
            json!([{"name": "http", "port": 8080, "protocol": "TCP"}]),
        )
    }

    fn np_maps(policy: &str) -> (BTreeMap<String, Value>, BTreeMap<String, Value>) {
        let mut sv = BTreeMap::new();
        sv.insert("d/web".into(), np_svc("web", policy));
        let mut sl = BTreeMap::new();
        sl.insert(
            "d/np-a".into(),
            np_slice(
                "web",
                json!([
                    {"addresses": ["10.42.1.3"], "conditions": {"ready": true}, "nodeName": "n1"},
                    {"addresses": ["10.42.2.4"], "conditions": {"ready": true}, "nodeName": "n2"},
                    {"addresses": ["10.42.2.9"], "conditions": {"ready": false}, "nodeName": "n1"}
                ]),
            ),
        );
        (sv, sl)
    }

    #[test]
    fn node_port_rules_follow_traffic_policy_and_ready_state() {
        let (sv, sl) = np_maps("");
        let all = build_node_rules(&sv, &sl, "n1");
        assert_eq!(
            all,
            // The slices are IPv4-only: no v6 rule, so the ip6 table stays
            // closed on a single-stack node, as without the v6 proxier.
            vec![NodeRule {
                svc: "d/web".into(),
                proto: "tcp",
                port: 30080,
                svc_port: 80,
                v6: false,
                masq: true,
                aff: None,
                eps: vec![
                    (IpAddr::from(Ipv4Addr::new(10, 42, 1, 3)), 8080),
                    (IpAddr::from(Ipv4Addr::new(10, 42, 2, 4)), 8080),
                ],
                gap: None,
            }]
        );
        let (sv, sl) = np_maps("Local");
        let local = build_node_rules(&sv, &sl, "n1");
        assert_eq!(
            local[0].eps,
            vec![(IpAddr::from(Ipv4Addr::new(10, 42, 1, 3)), 8080)]
        );
        assert!(!local[0].masq, "Local keeps the client source");
        // Local on a node without a ready endpoint drops instead of letting
        // the packet reach the host stack, as the upstream no-endpoint-nodeports
        // map does when endpoints exist elsewhere.
        assert_eq!(
            build_node_rules(&sv, &sl, "n3"),
            vec![NodeRule {
                svc: "d/web".into(),
                proto: "tcp",
                port: 30080,
                svc_port: 80,
                v6: false,
                masq: false,
                aff: None,
                eps: vec![],
                gap: Some(NodePortGap::Drop),
            }]
        );
        // With no ready endpoint for the service anywhere the verdict is
        // reject; another service keeps the address family served here.
        for policy in ["", "Local"] {
            let (sv, mut sl) = np_maps(policy);
            let np_sl = sl.get_mut("d/np-a").unwrap();
            for ep in np_sl["endpoints"].as_array_mut().unwrap() {
                ep["conditions"]["ready"] = json!(false);
            }
            sl.insert(
                "d/other-a".to_string(),
                slice(
                    "other-a",
                    "other",
                    json!([{"addresses": ["10.42.5.5"], "conditions": {"ready": true}}]),
                    json!([{"name": "http", "port": 9090, "protocol": "TCP"}]),
                ),
            );
            assert_eq!(
                build_node_rules(&sv, &sl, "n1"),
                vec![NodeRule {
                    svc: "d/web".into(),
                    proto: "tcp",
                    port: 30080,
                    svc_port: 80,
                    v6: false,
                    masq: false,
                    aff: None,
                    eps: vec![],
                    gap: Some(NodePortGap::Reject),
                }]
            );
        }
    }

    #[test]
    fn node_port_gaps_apply_on_input_only() {
        let (sv, mut sl) = np_maps("Local");
        let np_sl = sl.get_mut("d/np-a").unwrap();
        for ep in np_sl["endpoints"].as_array_mut().unwrap() {
            if ep["nodeName"] == "n1" {
                ep["nodeName"] = json!("n2");
            }
        }
        // No local endpoint on n1 but ready endpoints exist: drop on input.
        let nodes = build_node_rules(&sv, &sl, "n1");
        assert_eq!(nodes[0].gap, Some(NodePortGap::Drop));
        let s = nft_script_with_nodes(&[], &nodes);
        assert!(
            s.contains("add rule ip krab_svc reject-input ct state new ip daddr != 127.0.0.0/8 tcp dport 30080 drop\n"),
            "missing input drop in\n{s}"
        );
        // Each verdict line exists exactly once in the whole script: the
        // forward and output chains must not carry the NodePort verdict.
        assert_eq!(
            s.matches("daddr != 127.0.0.0/8 tcp dport 30080 drop")
                .count(),
            1
        );
        assert!(!s.contains("ip6"), "single-stack slices open no ip6 table");
        let (mut sv, mut sl) = np_maps("");
        let np_sl = sl.get_mut("d/np-a").unwrap();
        for ep in np_sl["endpoints"].as_array_mut().unwrap() {
            ep["conditions"]["ready"] = json!(false);
        }
        sl.insert(
            "d/other-a".to_string(),
            slice(
                "other-a",
                "other",
                json!([{"addresses": ["10.42.5.5"], "conditions": {"ready": true}}]),
                json!([{"name": "http", "port": 9090, "protocol": "TCP"}]),
            ),
        );
        // A headless service renders no VIP set, only the nodeport verdict.
        sv.get_mut("d/web").unwrap()["spec"]["clusterIP"] = json!("None");
        let nodes = build_node_rules(&sv, &sl, "n1");
        assert_eq!(nodes[0].gap, Some(NodePortGap::Reject));
        let s = nft_script_with_nodes(&[], &nodes);
        assert!(
            s.contains("add rule ip krab_svc reject-input ct state new ip daddr != 127.0.0.0/8 tcp dport 30080 reject\n"),
            "missing input reject in\n{s}"
        );
        assert_eq!(
            s.matches("daddr != 127.0.0.0/8 tcp dport 30080 reject")
                .count(),
            1,
            "the verdict belongs to the input chain only, as upstream"
        );
    }

    #[test]
    fn node_port_rules_render_with_fib_local_before_cluster_ips() {
        let (sv, sl) = np_maps("");
        let nodes = build_node_rules(&sv, &sl, "n1");
        let s = nft_script_with_nodes(&build_rules(&sv, &sl), &nodes);
        let node_line = "add rule ip krab_svc prerouting fib daddr type local tcp dport 30080 meta mark set mark or 0x4000 dnat to numgen random mod 2 map { 0 : 10.42.1.3 . 8080, 1 : 10.42.2.4 . 8080 }\n";
        let masq_chain = "add chain ip krab_svc postrouting { type nat hook postrouting priority srcnat; policy accept; }\nflush chain ip krab_svc postrouting\nadd rule ip krab_svc postrouting meta mark and 0x4000 == 0x4000 ip daddr != 224.0.0.0/4 meta mark set mark xor 0x4000 masquerade\nadd rule ip krab_svc postrouting meta mark and 0x4000 == 0x4000 ip daddr == 224.0.0.0/4 meta mark set mark xor 0x4000\n";
        assert!(s.contains(node_line), "missing node line in\n{s}");
        assert!(
            s.contains(masq_chain),
            "Cluster NodePort must masquerade in a postrouting chain (the kernel rejects it elsewhere) in\n{s}"
        );
        let vip_line = s.find("ip daddr 10.43.0.9 tcp dport 80").expect("vip line");
        let node_at = s.find(node_line).unwrap();
        assert!(
            node_at < vip_line,
            "a post-DNAT local endpoint could be re-matched otherwise"
        );
        assert_eq!(s.matches("fib daddr type local").count(), 2);
        let (sv_l, sl_l) = np_maps("Local");
        let local = build_node_rules(&sv_l, &sl_l, "n1");
        let s_local = nft_script_with_nodes(&[], &local);
        assert!(
            !s_local.contains("masquerade") && !s_local.contains("mark"),
            "Local keeps the client source"
        );
        // NodePort services without ClusterIP endpoints still publish the port.
        let only = nft_script_with_nodes(&[], &nodes);
        assert!(only.contains(node_line));
        // An empty node list keeps the script byte-identical to nft_script.
        assert_eq!(
            nft_script_with_nodes(&build_rules(&sv, &sl), &[]),
            nft_script(&build_rules(&sv, &sl))
        );
    }

    #[test]
    fn v6_only_node_port_opens_the_ip6_table() {
        let mut sv = BTreeMap::new();
        sv.insert(
            "d/web".into(),
            json!({"metadata": {"name": "web", "namespace": "d"}, "spec": {
                "clusterIP": "None", "type": "ClusterIP",
                "ports": [{"name": "http", "port": 80, "protocol": "TCP", "nodePort": 30081}]}}),
        );
        let mut sl = BTreeMap::new();
        sl.insert(
            "d/web-a".into(),
            json!({"metadata": {"name": "web-a", "namespace": "d",
                    "labels": {"kubernetes.io/service-name": "web"}},
                "addressType": "IPv6",
                "endpoints": [{"addresses": ["fd00:42::3"], "conditions": {"ready": true}}],
                "ports": [{"name": "http", "port": 8080, "protocol": "TCP"}]}),
        );
        let nodes = build_node_rules(&sv, &sl, "n1");
        // Only the v6 family is served here: no v4 verdict rule is rendered
        // and the unconditional ip table stays free of NodePort entries.
        assert_eq!(nodes.len(), 1);
        assert!(nodes[0].v6 && nodes[0].gap.is_none());
        let s = nft_script_with_nodes(&build_rules(&sv, &sl), &nodes);
        assert!(s.contains("table ip6 krab_svc"));
        assert!(s.contains("fib daddr type local tcp dport 30081 meta mark set mark or 0x4000 dnat to [fd00:42::3]:8080"));
        assert!(
            s.contains("meta mark and 0x4000 == 0x4000 ip6 daddr != ff00::/8 meta mark set mark xor 0x4000 masquerade"),
            "the v6 table needs its own postrouting masquerade in\n{s}"
        );
        assert!(
            s.contains(
                "meta mark and 0x4000 == 0x4000 ip6 daddr == ff00::/8 meta mark set mark xor 0x4000"
            ),
            "the v6 table must clear the mark on marked multicast too in\n{s}"
        );
    }

    #[test]
    fn ports_without_ready_endpoints_are_rejected_before_masquerade() {
        let (sv, sl) = maps();
        let s = nft_script(&build_rules(&sv, &sl));
        let reject = "ct state new ip daddr { 10.43.0.5, 10.43.0.6 } reject\n";
        for hook in ["input", "forward", "output"] {
            assert!(
                s.contains(&format!(
                    "add chain ip krab_svc reject-{hook} {{ type filter hook {hook} priority filter - 10; policy accept; }}\nflush chain ip krab_svc reject-{hook}\nadd rule ip krab_svc reject-{hook} {reject}"
                )),
                "expected a reject chain on the {hook} hook"
            );
        }
    }

    #[test]
    fn single_endpoint_is_plain_dnat() {
        let s = nft_script(&[Rule {
            svc: "d/dns".into(),
            ip: IpAddr::from(Ipv4Addr::new(10, 43, 0, 1)),
            proto: "udp",
            port: 53,
            eps: vec![(IpAddr::from(Ipv4Addr::new(10, 42, 0, 2)), 53)],
            aff: None,
        }]);
        assert!(s.contains("ip daddr 10.43.0.1 udp dport 53 dnat to 10.42.0.2:53\n"));
    }

    #[test]
    fn v6_single_endpoint_uses_brackets() {
        let s = nft_script(&[Rule {
            svc: "d/dns".into(),
            ip: IpAddr::from(Ipv6Addr::new(0xfd00, 0x96, 0, 0, 0, 0, 0, 5)),
            proto: "udp",
            port: 53,
            eps: vec![(
                IpAddr::from(Ipv6Addr::new(0xfd00, 0x42, 0, 0, 0, 0, 0, 2)),
                5353,
            )],
            aff: None,
        }]);
        assert!(s.contains("ip6 daddr fd00:96::5 udp dport 53 dnat to [fd00:42::2]:5353\n"));
        assert!(s.contains("table ip6 krab_svc {}\nadd chain ip6 krab_svc prerouting"));
        assert!(!s.contains("delete table"));
        assert!(s.starts_with("table ip krab_svc"));
    }

    fn sticky_rule(eps: Vec<(IpAddr, u16)>, timeout: Option<u32>) -> Rule {
        Rule {
            svc: "d/sticky".into(),
            ip: IpAddr::from(Ipv4Addr::new(10, 43, 0, 9)),
            proto: "tcp",
            port: 80,
            eps,
            aff: timeout,
        }
    }

    fn names(r: &Rule, ep: &(IpAddr, u16)) -> (String, String) {
        affinity_names(&r.svc, r.proto, r.port, ep, r.aff)
    }

    fn stale(previous: &[Rule], current: &[Rule]) -> Vec<String> {
        stale_affinity_lines(previous, &[], current, &[], false)
    }

    #[test]
    fn session_affinity_reads_the_sticky_age() {
        let (mut sv, sl) = maps();
        for (name, ip, timeout) in [
            ("sticky", "10.43.0.20", json!(60)),
            ("defaulted", "10.43.0.21", Value::Null),
            ("clamped", "10.43.0.22", json!(0)),
            ("pastms", "10.43.0.23", json!(4_294_968)),
            ("int32max", "10.43.0.24", json!(2_147_483_647)),
            ("pastu32", "10.43.0.25", json!(4_294_967_296u64)),
        ] {
            let mut spec = json!({"metadata": {"name": name, "namespace": "d"},
                "spec": {"clusterIP": ip, "sessionAffinity": "ClientIP",
                    "ports": [{"port": 80, "protocol": "TCP"}]}});
            if !timeout.is_null() {
                spec["spec"]["sessionAffinityConfig"]["clientIP"]["timeoutSeconds"] = timeout;
            }
            sv.insert(format!("d/{name}"), spec);
        }
        let r = build_rules(&sv, &sl);
        let aff = |ip: &str| {
            r.iter()
                .find(|x| x.ip.to_string() == ip)
                .unwrap_or_else(|| panic!("no rule for {ip}"))
                .aff
        };
        assert_eq!(aff("10.43.0.20"), Some(60));
        assert_eq!(aff("10.43.0.21"), Some(10_800));
        assert_eq!(aff("10.43.0.22"), Some(10_800));
        assert_eq!(aff("10.43.0.23"), Some(4_294_968));
        assert_eq!(aff("10.43.0.24"), Some(2_147_483_647));
        assert_eq!(aff("10.43.0.25"), Some(10_800));
        assert_eq!(aff("10.43.0.5"), None);
    }

    #[test]
    fn affinity_names_are_truncated_sha256_of_the_identity() {
        // Vectors computed outside this crate: sha256 over the NUL-terminated
        // parts (shasum -a 256), cut to the first 32 hex digits. The set name
        // hashes the chain name plus the timeout, so a timeout change rotates
        // the set (covered again by
        // timeout_change_rotates_the_set_but_keeps_the_chain) while the chain
        // survives.
        let ep: (IpAddr, u16) = ("10.42.0.2".parse().unwrap(), 80);
        let (set, chain) = affinity_names("d/sticky", "tcp", 80, &ep, Some(30));
        assert_eq!(chain, "a-5df32f5e1b8d3ed55ceb796822f2e759");
        assert_eq!(set, "aff-2a717bf26b609f8d60618112b8c581cc");
    }

    #[test]
    fn sticky_service_renders_sets_membership_and_pick() {
        let eps = vec![
            (IpAddr::from(Ipv4Addr::new(10, 42, 0, 2)), 80),
            (IpAddr::from(Ipv4Addr::new(10, 42, 0, 3)), 80),
        ];
        let r = sticky_rule(eps.clone(), Some(30));
        let names: Vec<(String, String)> = eps.iter().map(|ep| names(&r, ep)).collect();
        let s = nft_script(&[r]);
        for (ep, (set, chain)) in eps.iter().zip(&names) {
            assert!(
                s.contains(&format!(
                    "add set ip krab_svc {set} {{ type ipv4_addr; flags dynamic, timeout; timeout 30s; }}\nadd chain ip krab_svc {chain}\n"
                )),
                "missing set and chain creation for {set} in\n{s}"
            );
            assert!(
                s.contains(&format!(
                    "flush chain ip krab_svc {chain}\nadd rule ip krab_svc {chain} update @{set} {{ ip saddr }}\nadd rule ip krab_svc {chain} meta l4proto tcp dnat to {ep0}:{ep1}\n",
                    ep0 = ep.0,
                    ep1 = ep.1
                )),
                "missing stickiness update in the endpoint chain in\n{s}"
            );
            assert!(
                s.contains(&format!(
                    "ip daddr 10.43.0.9 tcp dport 80 ip saddr @{set} goto {chain}\n"
                )),
                "missing membership rule for {set} in\n{s}"
            );
        }
        assert!(
            s.contains(&format!(
                "ip daddr 10.43.0.9 tcp dport 80 numgen random mod 2 vmap {{ 0 : goto {c0}, 1 : goto {c1} }}\n",
                c0 = names[0].1,
                c1 = names[1].1
            )),
            "missing the affinity pick rule in\n{s}"
        );
        assert!(
            !s.contains("ip daddr 10.43.0.9 tcp dport 80 dnat to"),
            "a sticky port must not also balance with a plain dnat in\n{s}"
        );
    }

    #[test]
    fn sticky_v6_rule_uses_the_ip6_table() {
        let ep = (
            IpAddr::from(Ipv6Addr::new(0xfd00, 0x42, 0, 0, 0, 0, 0, 2)),
            8080,
        );
        let r = Rule {
            svc: "d/sticky".into(),
            ip: IpAddr::from(Ipv6Addr::new(0xfd00, 0x96, 0, 0, 0, 0, 0, 9)),
            proto: "tcp",
            port: 80,
            eps: vec![ep],
            aff: Some(60),
        };
        let (set, chain) = names(&r, &ep);
        let s = nft_script(&[r]);
        assert!(s.contains(&format!(
            "add set ip6 krab_svc {set} {{ type ipv6_addr; flags dynamic, timeout; timeout 60s; }}\nadd chain ip6 krab_svc {chain}\n"
        )));
        assert!(s.contains(&format!(
            "add rule ip6 krab_svc {chain} update @{set} {{ ip6 saddr }}\nadd rule ip6 krab_svc {chain} meta l4proto tcp dnat to [fd00:42::2]:8080\n"
        )));
        assert!(s.contains(&format!(
            "ip6 daddr fd00:96::9 tcp dport 80 ip6 saddr @{set} goto {chain}\n"
        )));
    }

    #[test]
    fn dropped_endpoints_take_their_affinity_objects_with_them() {
        let kept = (IpAddr::from(Ipv4Addr::new(10, 42, 0, 2)), 80);
        let gone = (IpAddr::from(Ipv4Addr::new(10, 42, 0, 3)), 80);
        let previous = sticky_rule(vec![kept, gone], Some(30));
        let (gone_set, gone_chain) = names(&previous, &gone);
        let (kept_set, kept_chain) = names(&previous, &kept);
        let current = sticky_rule(vec![kept], Some(30));
        assert_eq!(
            stale(&[previous], &[current]),
            vec![
                format!("delete chain ip krab_svc {gone_chain}"),
                format!("delete set ip krab_svc {gone_set}"),
            ]
        );
        let lines = stale(
            &[sticky_rule(vec![kept, gone], Some(30))],
            &[sticky_rule(vec![kept], Some(30))],
        );
        assert!(
            lines
                .iter()
                .all(|l| !l.contains(&kept_chain) && !l.contains(&kept_set)),
            "the surviving endpoint must keep its objects: {lines:?}"
        );
    }

    #[test]
    fn timeout_change_rotates_the_set_but_keeps_the_chain() {
        let eps = vec![(IpAddr::from(Ipv4Addr::new(10, 42, 0, 2)), 80)];
        let (old_set, chain) = names(&sticky_rule(eps.clone(), Some(60)), &eps[0]);
        let (new_set, _) = names(&sticky_rule(eps.clone(), Some(30)), &eps[0]);
        assert_ne!(old_set, new_set, "the timeout must enter the set name");
        let lines = stale(
            &[sticky_rule(eps.clone(), Some(60))],
            &[sticky_rule(eps, Some(30))],
        );
        assert_eq!(lines, vec![format!("delete set ip krab_svc {old_set}")]);
        assert!(
            !lines.iter().any(|l| l.contains(&chain)),
            "the chain the new rules goto must survive: {lines:?}"
        );
    }

    #[test]
    fn clearing_affinity_clears_its_objects() {
        let eps = vec![(IpAddr::from(Ipv4Addr::new(10, 42, 0, 2)), 80)];
        let (set, chain) = names(&sticky_rule(eps.clone(), Some(30)), &eps[0]);
        assert_eq!(
            stale(
                &[sticky_rule(eps.clone(), Some(30))],
                &[sticky_rule(eps, None)],
            ),
            vec![
                format!("delete chain ip krab_svc {chain}"),
                format!("delete set ip krab_svc {set}"),
            ]
        );
    }

    #[test]
    fn node_port_stickiness_shares_the_service_port_objects() {
        let mut svc = np_svc("web", "");
        svc["spec"]["sessionAffinity"] = json!("ClientIP");
        svc["spec"]["sessionAffinityConfig"]["clientIP"]["timeoutSeconds"] = json!(60);
        let (mut sv, sl) = np_maps("");
        sv.insert("d/web".to_string(), svc);
        let rules = build_rules(&sv, &sl);
        let nodes = build_node_rules(&sv, &sl, "n1");
        assert_eq!(
            (nodes[0].svc.as_str(), nodes[0].svc_port, nodes[0].aff),
            ("d/web", 80, Some(60)),
            "the NodePort rule carries the ServicePort identity kube-proxy names by"
        );
        let eps = nodes[0].eps.clone();
        assert_eq!(eps, rules[0].eps, "Cluster policy serves both paths");
        let s = nft_script_with_nodes(&rules, &nodes);
        let vip_vmap = "ip daddr 10.43.0.9 tcp dport 80 numgen random mod 2 vmap {";
        let node_vmap = "fib daddr type local tcp dport 30080 meta mark set mark or 0x4000 numgen random mod 2 vmap {";
        assert!(s.contains(vip_vmap), "missing the VIP pick in\n{s}");
        assert!(s.contains(node_vmap), "missing the NodePort pick in\n{s}");
        let mut pick = String::new();
        for (i, ep) in eps.iter().enumerate() {
            let (set, chain) = affinity_names("d/web", "tcp", 80, ep, Some(60));
            assert_eq!(
                s.matches(&format!("add set ip krab_svc {set} ")).count(),
                1,
                "both paths claim one object: it must be created once"
            );
            assert_eq!(
                s.matches(&format!("flush chain ip krab_svc {chain}"))
                    .count(),
                1,
                "one endpoint chain serves both paths in\n{s}"
            );
            assert!(
                s.contains(&format!(
                    "ip daddr 10.43.0.9 tcp dport 80 ip saddr @{set} goto {chain}\n"
                )),
                "the VIP path must consult the recorded clients of {set}"
            );
            assert!(
                s.contains(&format!(
                    "fib daddr type local tcp dport 30080 meta mark set mark or 0x4000 ip saddr @{set} goto {chain}\n"
                )),
                "the NodePort path must consult the same set {set}"
            );
            pick.push_str(&format!("{i} : goto {chain}"));
            if i + 1 < eps.len() {
                pick.push_str(", ");
            }
        }
        assert!(s.contains(&format!("{node_vmap} {pick} }}")));
        assert!(s.contains(&format!("{vip_vmap} {pick} }}")));
    }

    #[test]
    fn losing_either_path_of_a_sticky_service_keeps_the_shared_objects() {
        let eps = vec![(IpAddr::from(Ipv4Addr::new(10, 42, 0, 2)), 80)];
        let (set, chain) = affinity_names("d/sticky", "tcp", 80, &eps[0], Some(30));
        let rule = sticky_rule(eps.clone(), Some(30));
        let node = NodeRule {
            svc: "d/sticky".into(),
            proto: "tcp",
            port: 30080,
            svc_port: 80,
            v6: false,
            masq: true,
            aff: Some(30),
            eps: eps.clone(),
            gap: None,
        };
        // The NodePort goes away (type back to ClusterIP): the VIP still
        // records the same clients, so nothing may be deleted.
        assert_eq!(
            stale_affinity_lines(
                std::slice::from_ref(&rule),
                std::slice::from_ref(&node),
                std::slice::from_ref(&rule),
                &[],
                false,
            ),
            Vec::<String>::new()
        );
        // The whole service goes away: each shared object is deleted once.
        let lines = stale_affinity_lines(&[rule], &[node], &[], &[], false);
        assert_eq!(
            lines,
            vec![
                format!("delete chain ip krab_svc {chain}"),
                format!("delete set ip krab_svc {set}"),
            ],
            "one owner, one delete line per object"
        );
    }

    #[test]
    fn affinity_cleanup_skips_the_ipv6_objects_after_its_table_is_removed() {
        let v4 = sticky_rule(vec![("10.42.0.2".parse().unwrap(), 80)], Some(30));
        let mut v6 = sticky_rule(vec![("fd00:42::2".parse().unwrap(), 80)], Some(30));
        v6.ip = "fd00:96::9".parse().unwrap();
        let previous = [v4, v6];
        let cleanup = stale(&previous, &[]);
        assert_eq!(cleanup.len(), 2);
        assert!(cleanup.iter().all(|line| line.contains(" ip krab_svc ")));
        let cleanup_with_retained_table = stale_affinity_lines(&previous, &[], &[], &[], true);
        assert_eq!(cleanup_with_retained_table.len(), 4);
        assert!(
            cleanup_with_retained_table
                .iter()
                .any(|line| line.contains(" ip6 krab_svc "))
        );
    }

    #[test]
    fn listed_stale_lines_takes_foreign_krab_svc_objects_only() {
        let keep: BTreeSet<&str> = ["a-0000000000000000"].into_iter().collect();
        let listing = "ip krab_svc a-0000000000000000\nip krab_svc a-1111111111111111\n\
                       chain ip krab_svc a-4444444444444444\n\
                       ip6 krab_svc aff-2222222222222222\nip other_tab a-3333333333333333\n\
                       ip krab_svc prerouting\n";
        assert_eq!(
            listed_stale_lines(listing, "chain", "a-", &keep),
            vec![
                "delete chain ip krab_svc a-1111111111111111",
                "delete chain ip krab_svc a-4444444444444444",
            ]
        );
        assert_eq!(
            listed_stale_lines(listing, "set", "aff-", &BTreeSet::new()),
            vec!["delete set ip6 krab_svc aff-2222222222222222"]
        );
    }

    #[test]
    fn dual_stack_services_dnat_both_families() {
        let (mut sv, mut sl) = maps();
        sv.insert(
            "d/dual".into(),
            json!({"metadata": {"name": "dual", "namespace": "d"},
                "spec": {"clusterIP": "10.43.0.7",
                    "clusterIPs": ["10.43.0.7", "fd00:96::7"],
                    "ipFamilies": ["IPv4", "IPv6"],
                    "ports": [{"name": "http", "port": 80, "protocol": "TCP"}]}}),
        );
        sl.insert(
            "d/dual-b".into(),
            json!({"metadata": {"name": "dual-b", "namespace": "d",
                    "labels": {"kubernetes.io/service-name": "dual"}},
                "addressType": "IPv6",
                "endpoints": [
                    {"addresses": ["fd00:10:244::2"], "conditions": {"ready": true}},
                    {"addresses": ["fd00:10:244::1"], "conditions": {"ready": true}}
                ],
                "ports": [{"name": "http", "port": 8080, "protocol": "TCP"}]}),
        );
        sl.insert(
            "d/dual-a".into(),
            slice(
                "dual-a",
                "dual",
                json!([{"addresses": ["10.42.1.8"], "conditions": {"ready": true}}]),
                json!([{"name": "http", "port": 8080, "protocol": "TCP"}]),
            ),
        );
        let r = build_rules(&sv, &sl);
        let v4_ip = IpAddr::from(Ipv4Addr::new(10, 43, 0, 7));
        let v6_ip = IpAddr::from(Ipv6Addr::new(0xfd00, 0x96, 0, 0, 0, 0, 0, 7));
        let dual: Vec<&Rule> = r
            .iter()
            .filter(|x| x.port == 80 && x.proto == "tcp" && (x.ip == v4_ip || x.ip == v6_ip))
            .collect();
        assert_eq!(dual.len(), 2);
        assert_eq!(
            dual[0],
            &Rule {
                svc: "d/dual".into(),
                ip: IpAddr::from(Ipv4Addr::new(10, 43, 0, 7)),
                proto: "tcp",
                port: 80,
                eps: vec![(IpAddr::from(Ipv4Addr::new(10, 42, 1, 8)), 8080)],
                aff: None,
            }
        );
        assert_eq!(
            dual[1],
            &Rule {
                svc: "d/dual".into(),
                ip: IpAddr::from(Ipv6Addr::new(0xfd00, 0x96, 0, 0, 0, 0, 0, 7)),
                proto: "tcp",
                port: 80,
                eps: vec![
                    (
                        IpAddr::from(Ipv6Addr::new(0xfd00, 0x10, 0x244, 0, 0, 0, 0, 1)),
                        8080
                    ),
                    (
                        IpAddr::from(Ipv6Addr::new(0xfd00, 0x10, 0x244, 0, 0, 0, 0, 2)),
                        8080
                    ),
                ],
                aff: None,
            }
        );
        let s = nft_script(&r);
        let ip6_at = s.find("table ip6 krab_svc").expect("ip6 table appended");
        assert!(s.find("table ip krab_svc").unwrap() < ip6_at);
        assert!(s.contains("ip6 daddr fd00:96::7 tcp dport 80 dnat ip6 addr . port to numgen random mod 2 map { 0 : fd00:10:244::1 . 8080, 1 : fd00:10:244::2 . 8080 }"));
        assert!(s.matches("dnat ip6 addr . port").count() == 2);
    }

    #[test]
    fn v6_without_endpoints_still_gets_a_reject_rule() {
        let (mut sv, sl) = maps();
        sv.insert(
            "d/v6only".into(),
            json!({"metadata": {"name": "v6only", "namespace": "d"},
                "spec": {"clusterIP": "fd00:96::8",
                    "clusterIPs": ["fd00:96::8"],
                    "ipFamilies": ["IPv6"],
                    "ports": [{"port": 80}]}}),
        );
        let r = build_rules(&sv, &sl);
        let v6rule = r
            .iter()
            .find(|x| is_v6(&x.ip))
            .expect("a v6 VIP without endpoints must still appear, as a reject");
        assert_eq!(
            v6rule,
            &Rule {
                svc: "d/v6only".into(),
                ip: IpAddr::from(Ipv6Addr::new(0xfd00, 0x96, 0, 0, 0, 0, 0, 8)),
                proto: "tcp",
                port: 80,
                eps: vec![],
                aff: None,
            }
        );
        assert!(r.iter().all(|x| !is_v6(&x.ip) || x.eps.is_empty()));
        let s = nft_script(&r);
        assert!(s.contains("table ip6 krab_svc"));
        assert!(s.contains("ct state new ip6 daddr { fd00:96::8 } reject"));
    }

    #[test]
    fn losing_all_v6_rules_destroys_the_ip6_table() {
        let v4 = Rule {
            svc: "d/a".into(),
            ip: IpAddr::from(Ipv4Addr::new(10, 43, 0, 1)),
            proto: "tcp",
            port: 80,
            eps: vec![(IpAddr::from(Ipv4Addr::new(10, 42, 0, 2)), 80)],
            aff: None,
        };
        let v6 = Rule {
            svc: "d/b".into(),
            ip: IpAddr::from(Ipv6Addr::new(0xfd00, 0x96, 0, 0, 0, 0, 0, 1)),
            proto: "tcp",
            port: 80,
            eps: vec![(
                IpAddr::from(Ipv6Addr::new(0xfd00, 0x42, 0, 0, 0, 0, 0, 2)),
                80,
            )],
            aff: None,
        };
        let with_v6 = nft_script(&[v4.clone(), v6]);
        let without = nft_script(&[v4]);
        let s = script_with_cleanup(has_ip6_table(&with_v6), &without);
        assert_eq!(
            s,
            format!("destroy table ip6 {TABLE}\n{without}"),
            "the ip6 table must be dropped in the same transaction"
        );
        assert_eq!(
            script_with_cleanup(
                has_ip6_table("table ip krab_svc\ntable ip6 krab_svc_other\n"),
                &without
            ),
            without,
            "no destroy line while no ip6 table was ever applied"
        );
        assert_eq!(
            script_with_cleanup(has_ip6_table(&with_v6), &with_v6),
            with_v6,
            "no destroy line while v6 rules remain"
        );
        assert_eq!(
            script_with_cleanup(has_ip6_table("table ip6 krab_svc\n"), &without),
            format!("destroy table ip6 {TABLE}\n{without}"),
            "detect the ip6 table left by the previous process"
        );
    }

    #[test]
    fn dns_for_clusterip_and_headless() {
        let (sv, sl) = maps();
        let d = dns_records(&sv, &sl, "cluster.local");
        assert_eq!(
            d["web.d.svc.cluster.local"],
            vec![IpAddr::from(Ipv4Addr::new(10, 43, 0, 5))]
        );
        assert_eq!(
            d["hl.d.svc.cluster.local"],
            vec![IpAddr::from(Ipv4Addr::new(10, 42, 1, 7))]
        );
        assert_eq!(
            d["none.d.svc.cluster.local"],
            vec![IpAddr::from(Ipv4Addr::new(10, 43, 0, 6))]
        );
    }

    #[test]
    fn headless_endpoints_get_host_records() {
        let (mut sv, mut sl) = maps();
        sv.insert("d/hq".into(), svc("hq", "None", json!([{"port": 80}])));
        sl.insert(
            "d/hq-a".into(),
            slice(
                "hq-a",
                "hq",
                json!([
                    {"addresses": ["10.42.5.1"], "hostname": "q1", "conditions": {"ready": true}},
                    {"addresses": ["10.42.5.2"], "hostname": "q2", "conditions": {"ready": false}}
                ]),
                json!([{"port": 80}]),
            ),
        );
        sv.insert("d/hd".into(), svc("hd", "None", json!([{"port": 80}])));
        sl.insert(
            "d/hd-a".into(),
            slice(
                "hd-a",
                "hd",
                json!([{"addresses": ["10.42.6.1"], "hostname": "d1", "conditions": {"ready": true}}]),
                json!([{"port": 80}]),
            ),
        );
        let mut s6 = slice(
            "hd-b",
            "hd",
            json!([{"addresses": ["fd00:10:244::1"], "hostname": "d1", "conditions": {"ready": true}}]),
            json!([{"port": 80}]),
        );
        s6["addressType"] = json!("IPv6");
        sl.insert("d/hd-b".into(), s6);
        let d = dns_records(&sv, &sl, "cluster.local");
        assert_eq!(
            d["q1.hq.d.svc.cluster.local"],
            vec![IpAddr::from(Ipv4Addr::new(10, 42, 5, 1))]
        );
        assert!(
            !d.contains_key("q2.hq.d.svc.cluster.local"),
            "a not-ready endpoint gets no host record"
        );
        assert_eq!(
            d["10-42-1-7.hl.d.svc.cluster.local"],
            vec![IpAddr::from(Ipv4Addr::new(10, 42, 1, 7))],
            "an endpoint without a hostname is named by its dashed address"
        );
        assert_eq!(
            d["d1.hd.d.svc.cluster.local"],
            vec![
                IpAddr::from(Ipv4Addr::new(10, 42, 6, 1)),
                "fd00:10:244::1".parse::<IpAddr>().unwrap()
            ]
        );
        assert!(
            !d.contains_key("10-42-1-3.web.d.svc.cluster.local"),
            "ClusterIP services keep no per-endpoint records"
        );
    }

    #[test]
    fn dns_answers_both_families_for_dual_stack() {
        let (mut sv, mut sl) = maps();
        sv.insert(
            "d/dual".into(),
            json!({"metadata": {"name": "dual", "namespace": "d"},
                "spec": {"clusterIP": "10.43.0.7",
                    "clusterIPs": ["10.43.0.7", "fd00:96::7"],
                    "ipFamilies": ["IPv4", "IPv6"],
                    "ports": [{"port": 80}]}}),
        );
        sv.insert("d/hl6".into(), svc("hl6", "None", json!([{"port": 80}])));
        sl.insert(
            "d/hl6-b".into(),
            json!({"metadata": {"name": "hl6-b", "namespace": "d",
                    "labels": {"kubernetes.io/service-name": "hl6"}},
                "addressType": "IPv6",
                "endpoints": [{"addresses": ["fd00:10:244::9"], "conditions": {"ready": true}}],
                "ports": [{"port": 80}]}),
        );
        let d = dns_records(&sv, &sl, "cluster.local");
        assert_eq!(
            d["dual.d.svc.cluster.local"],
            vec![
                IpAddr::from(Ipv4Addr::new(10, 43, 0, 7)),
                IpAddr::from(Ipv6Addr::new(0xfd00, 0x96, 0, 0, 0, 0, 0, 7)),
            ]
        );
        assert_eq!(
            d["hl6.d.svc.cluster.local"],
            vec![IpAddr::V6(Ipv6Addr::new(
                0xfd00, 0x10, 0x244, 0, 0, 0, 0, 9
            ))]
        );
    }

    #[test]
    fn mirrors_services_into_store() {
        let st = MemStore::new(1 << 20, 16);
        let (sv, _) = maps();
        sync_store(&st, &sv);
        assert_eq!(util::list(&st, "services/").len(), 3);
        let mut less = sv.clone();
        less.remove("d/none");
        sync_store(&st, &less);
        assert_eq!(util::list(&st, "services/").len(), 2);
    }

    #[test]
    fn publish_not_ready_addresses_widen_rules_and_dns() {
        let mut sv = BTreeMap::new();
        sv.insert(
            "d/pub".into(),
            json!({"metadata": {"name": "pub", "namespace": "d"},
                "spec": {"clusterIP": "None", "publishNotReadyAddresses": true,
                    "ports": [{"name": "http", "port": 80, "protocol": "TCP"}]}}),
        );
        sv.insert(
            "d/pubip".into(),
            json!({"metadata": {"name": "pubip", "namespace": "d"},
                "spec": {"clusterIP": "10.43.0.9", "publishNotReadyAddresses": true,
                    "ports": [{"name": "http", "port": 80, "protocol": "TCP"}]}}),
        );
        let mut sl = BTreeMap::new();
        for name in ["pub", "pubip"] {
            sl.insert(
                format!("d/{name}-a"),
                slice(
                    name,
                    name,
                    json!([
                        {"addresses": ["10.42.9.1"], "hostname": "up", "conditions": {"ready": true}},
                        {"addresses": ["10.42.9.2"], "hostname": "starting", "conditions": {"ready": false}}
                    ]),
                    json!([{"name": "http", "port": 8080, "protocol": "TCP"}]),
                ),
            );
        }
        let r = build_rules(&sv, &sl);
        let rule = r
            .iter()
            .find(|x| x.ip == IpAddr::from(Ipv4Addr::new(10, 43, 0, 9)))
            .expect("a publishNotReady service must get a rule");
        assert_eq!(
            rule.eps,
            vec![
                (IpAddr::from(Ipv4Addr::new(10, 42, 9, 1)), 8080),
                (IpAddr::from(Ipv4Addr::new(10, 42, 9, 2)), 8080)
            ]
        );
        let d = dns_records(&sv, &sl, "cluster.local");
        assert_eq!(
            d["pub.d.svc.cluster.local"],
            vec![
                IpAddr::from(Ipv4Addr::new(10, 42, 9, 1)),
                IpAddr::from(Ipv4Addr::new(10, 42, 9, 2))
            ]
        );
        assert_eq!(
            d["starting.pub.d.svc.cluster.local"],
            vec![IpAddr::from(Ipv4Addr::new(10, 42, 9, 2))]
        );
        let srv = dns_srv_records(&sv, &sl, "cluster.local");
        assert_eq!(srv["_http._tcp.pub.d.svc.cluster.local"].len(), 2);
        sv.insert(
            "d/pub".into(),
            json!({"metadata": {"name": "pub", "namespace": "d"},
                "spec": {"clusterIP": "None",
                    "ports": [{"name": "http", "port": 80, "protocol": "TCP"}]}}),
        );
        sv.insert(
            "d/pubip".into(),
            json!({"metadata": {"name": "pubip", "namespace": "d"},
                "spec": {"clusterIP": "10.43.0.9",
                    "ports": [{"name": "http", "port": 80, "protocol": "TCP"}]}}),
        );
        let r = build_rules(&sv, &sl);
        let rule = r
            .iter()
            .find(|x| x.ip == IpAddr::from(Ipv4Addr::new(10, 43, 0, 9)))
            .expect("the ready endpoint still gets a rule without the flag");
        assert_eq!(
            rule.eps,
            vec![(IpAddr::from(Ipv4Addr::new(10, 42, 9, 1)), 8080)]
        );
        let d = dns_records(&sv, &sl, "cluster.local");
        assert_eq!(
            d["pub.d.svc.cluster.local"],
            vec![IpAddr::from(Ipv4Addr::new(10, 42, 9, 1))]
        );
        assert!(!d.contains_key("starting.pub.d.svc.cluster.local"));
    }

    #[test]
    fn srv_records_clusterip_targets_service() {
        let (sv, sl) = maps();
        let d = dns_srv_records(&sv, &sl, "cluster.local");
        assert_eq!(d.len(), 1);
        assert_eq!(
            d["_http._tcp.web.d.svc.cluster.local"],
            vec![SrvRecord {
                priority: 0,
                weight: 100,
                port: 80,
                target: "web.d.svc.cluster.local".to_string()
            }]
        );
    }

    #[test]
    fn srv_records_headless_per_host_targets_and_weights() {
        let mut sv = BTreeMap::new();
        sv.insert(
            "d/hl2".into(),
            svc(
                "hl2",
                "None",
                json!([{"name": "http", "port": 80, "protocol": "TCP"}]),
            ),
        );
        let mut sl = BTreeMap::new();
        sl.insert(
            "d/hl2-a".into(),
            slice(
                "hl2-a",
                "hl2",
                json!([
                    {"addresses": ["10.42.1.7"], "hostname": "pod-a", "conditions": {"ready": true}},
                    {"addresses": ["10.42.1.8"], "conditions": {"ready": true}},
                    {"addresses": ["10.42.1.9"], "hostname": "gone", "conditions": {"ready": false}}
                ]),
                json!([{"name": "http", "port": 8080, "protocol": "TCP"}]),
            ),
        );
        let d = dns_srv_records(&sv, &sl, "cluster.local");
        assert_eq!(
            d["_http._tcp.hl2.d.svc.cluster.local"],
            vec![
                SrvRecord {
                    priority: 0,
                    weight: 50,
                    port: 8080,
                    target: "10-42-1-8.hl2.d.svc.cluster.local".to_string()
                },
                SrvRecord {
                    priority: 0,
                    weight: 50,
                    port: 8080,
                    target: "pod-a.hl2.d.svc.cluster.local".to_string()
                },
            ]
        );
    }

    #[test]
    fn srv_records_skip_externalname_and_honor_udp() {
        let mut sv = BTreeMap::new();
        sv.insert(
            "d/ext".into(),
            json!({"metadata": {"name": "ext", "namespace": "d"},
                "spec": {"type": "ExternalName", "externalName": "example.com",
                    "ports": [{"name": "http", "port": 80, "protocol": "TCP"}]}}),
        );
        sv.insert(
            "d/udp".into(),
            svc(
                "udp",
                "10.43.0.9",
                json!([{"name": "dns", "port": 53, "protocol": "UDP"}]),
            ),
        );
        let d = dns_srv_records(&sv, &BTreeMap::new(), "cluster.local");
        assert_eq!(
            d["_dns._udp.udp.d.svc.cluster.local"],
            vec![SrvRecord {
                priority: 0,
                weight: 100,
                port: 53,
                target: "udp.d.svc.cluster.local".to_string()
            }]
        );
        assert!(!d.keys().any(|k| k.contains(".ext.")));
    }

    #[test]
    fn ptr_records_cover_clusterip_services_only() {
        let (mut sv, _) = maps();
        sv.insert(
            "d/dual".into(),
            json!({"metadata": {"name": "dual", "namespace": "d"},
                "spec": {"clusterIP": "10.43.0.7",
                    "clusterIPs": ["10.43.0.7", "fd00:96::7"],
                    "ports": [{"port": 80}]}}),
        );
        let d = dns_ptr_records(&sv, "cluster.local");
        assert_eq!(
            d["5.0.43.10.in-addr.arpa"],
            vec!["web.d.svc.cluster.local".to_string()]
        );
        assert_eq!(
            d["6.0.43.10.in-addr.arpa"],
            vec!["none.d.svc.cluster.local".to_string()]
        );
        assert_eq!(
            d[&reverse_name(&IpAddr::from(Ipv6Addr::new(0xfd00, 0x96, 0, 0, 0, 0, 0, 7)))],
            vec!["dual.d.svc.cluster.local".to_string()]
        );
        assert!(!d.values().any(|t| t[0].starts_with("hl.")));
    }

    #[test]
    fn cname_records_cover_external_names_only() {
        let (mut sv, _) = maps();
        sv.insert(
            "d/ext".into(),
            json!({"metadata": {"name": "ext", "namespace": "d"},
                "spec": {"type": "ExternalName", "externalName": "foo.example.com"}}),
        );
        sv.insert(
            "d/blank".into(),
            json!({"metadata": {"name": "blank", "namespace": "d"},
                "spec": {"type": "ExternalName", "externalName": ""}}),
        );
        let d = dns_cname_records(&sv, "cluster.local");
        assert_eq!(d.len(), 1);
        assert_eq!(d["ext.d.svc.cluster.local"], "foo.example.com".to_string());
    }

    fn kube_dns() -> Value {
        json!({"metadata": {"name": "kube-dns", "namespace": "kube-system"},
            "spec": {"clusterIP": "10.96.0.10",
                "ports": [{"name": "dns", "port": 53, "protocol": "UDP"}]}})
    }

    fn dns_slice(eps: Value) -> Value {
        json!({"metadata": {"name": "kube-dns-abc", "namespace": "kube-system",
                "labels": {"kubernetes.io/service-name": "kube-dns"}},
            "addressType": "IPv4", "endpoints": eps,
            "ports": [{"name": "dns", "port": 53, "protocol": "UDP"}]})
    }

    #[test]
    fn cluster_upstream_prefers_ready_kube_dns_endpoints() {
        let (mut sv, mut sl) = maps();
        assert_eq!(cluster_upstream(&sv, &sl), None);
        sv.insert("kube-system/kube-dns".into(), kube_dns());
        assert_eq!(cluster_upstream(&sv, &sl), None, "no endpoints yet");
        sl.insert(
            "kube-system/kube-dns-abc".into(),
            dns_slice(json!([
                {"addresses": ["10.42.0.9"], "conditions": {"ready": true}},
                {"addresses": ["10.42.0.7"], "conditions": {"ready": true}},
                {"addresses": ["10.42.0.8"], "conditions": {"ready": false}}
            ])),
        );
        assert_eq!(
            cluster_upstream(&sv, &sl),
            Some(SocketAddr::from((
                std::net::Ipv4Addr::new(10, 42, 0, 7),
                53
            ))),
            "first ready endpoint by address, not-ready skipped"
        );
        sl.insert(
            "kube-system/kube-dns-abc".into(),
            dns_slice(json!([{"addresses": ["10.42.0.8"], "conditions": {"ready": false}}])),
        );
        assert_eq!(cluster_upstream(&sv, &sl), None, "no ready endpoint left");
        sv.insert(
            "kube-system/kube-dns".into(),
            json!({"metadata": {"name": "kube-dns", "namespace": "kube-system"},
                "spec": {"type": "ExternalName", "externalName": "dns.example.com"}}),
        );
        assert_eq!(
            cluster_upstream(&sv, &sl),
            None,
            "ExternalName is not a target"
        );
    }

    #[test]
    fn cluster_upstream_falls_back_to_a_single_stack_v6_endpoint() {
        let (mut sv, mut sl) = maps();
        sv.insert("kube-system/kube-dns".into(), kube_dns());
        sl.insert(
            "kube-system/kube-dns-v6".into(),
            json!({"metadata": {"name": "kube-dns-v6", "namespace": "kube-system",
                    "labels": {"kubernetes.io/service-name": "kube-dns"}},
                "addressType": "IPv6",
                "endpoints": [{"addresses": ["fd00:10:244:1::5"], "conditions": {"ready": true}}],
                "ports": [{"name": "dns", "port": 53, "protocol": "UDP"}]}),
        );
        let up: SocketAddr = cluster_upstream(&sv, &sl).unwrap();
        assert!(up.is_ipv6());
        assert_eq!(up.port(), 53);
    }

    fn udp_rule(ip: &str, port: u16, eps: &[(&str, u16)]) -> Rule {
        Rule {
            svc: format!("d/{ip}"),
            ip: ip.parse().unwrap(),
            proto: "udp",
            port,
            eps: eps.iter().map(|(a, p)| (a.parse().unwrap(), *p)).collect(),
            aff: None,
        }
    }

    fn flow(vip: &str, port: u16, eip: &str, tport: u16) -> UdpFlow {
        UdpFlow {
            vip: vip.parse().unwrap(),
            port,
            eip: eip.parse().unwrap(),
            tport,
        }
    }

    #[test]
    fn removed_udp_flows_covers_only_vanished_backends() {
        let previous = vec![
            udp_rule("10.96.0.1", 53, &[("10.244.1.2", 53), ("10.244.1.3", 53)]),
            Rule {
                proto: "tcp",
                ..udp_rule("10.96.0.2", 80, &[("10.244.1.2", 8080)])
            },
        ];
        let current = vec![
            udp_rule("10.96.0.1", 53, &[("10.244.1.3", 53), ("10.244.1.9", 53)]),
            Rule {
                proto: "tcp",
                ..udp_rule("10.96.0.2", 80, &[])
            },
        ];
        assert_eq!(
            removed_udp_flows(&previous, &current),
            vec![flow("10.96.0.1", 53, "10.244.1.2", 53)]
        );
    }

    #[test]
    fn removed_udp_flows_keeps_backends_that_returned() {
        let previous = vec![udp_rule("10.96.0.1", 53, &[("10.244.1.2", 53)])];
        let current = vec![udp_rule("10.96.0.1", 53, &[("10.244.1.2", 53)])];
        assert!(removed_udp_flows(&previous, &current).is_empty());
    }

    #[test]
    fn removed_udp_flows_clears_the_whole_rule_when_the_service_goes() {
        let previous = vec![
            udp_rule("10.96.0.1", 53, &[("10.244.1.3", 53), ("10.244.1.2", 53)]),
            udp_rule("fd00:96::1", 5353, &[("fd00:10:244::7", 5353)]),
        ];
        assert_eq!(
            removed_udp_flows(&previous, &[]),
            vec![
                flow("10.96.0.1", 53, "10.244.1.2", 53),
                flow("10.96.0.1", 53, "10.244.1.3", 53),
                flow("fd00:96::1", 5353, "fd00:10:244::7", 5353),
            ]
        );
    }

    #[test]
    fn stale_udp_flows_keeps_live_backends_and_foreign_flows() {
        let rules = vec![
            udp_rule("10.96.0.1", 53, &[("10.244.1.2", 53)]),
            udp_rule("10.96.0.9", 9200, &[]),
        ];
        let flows = vec![
            flow("10.96.0.1", 53, "10.244.1.2", 53),
            flow("10.244.1.5", 53, "10.96.0.1", 53),
            flow("10.96.0.1", 53, "10.244.1.3", 53),
            flow("10.96.0.1", 53, "10.244.1.2", 9999),
            flow("10.96.0.9", 9200, "10.244.1.4", 9200),
            flow("10.96.0.5", 5353, "10.244.1.5", 5353),
        ];
        assert_eq!(
            stale_udp_flows(&rules, &BTreeMap::new(), &flows),
            vec![
                flow("10.96.0.1", 53, "10.244.1.2", 9999),
                flow("10.96.0.1", 53, "10.244.1.3", 53),
            ]
        );
    }

    #[test]
    fn node_ports_publish_not_ready_endpoints_when_asked() {
        // All slices are not ready yet (a StatefulSet rolling its first pods):
        // with publishNotReadyAddresses the NodePort still DNATs to them.
        let (mut sv, mut sl) = np_maps("");
        sv.get_mut("d/web").unwrap()["spec"]["publishNotReadyAddresses"] = json!(true);
        for ep in sl.get_mut("d/np-a").unwrap()["endpoints"]
            .as_array_mut()
            .unwrap()
        {
            ep["conditions"]["ready"] = json!(false);
        }
        assert_eq!(
            build_node_rules(&sv, &sl, "n1"),
            vec![NodeRule {
                svc: "d/web".into(),
                proto: "tcp",
                port: 30080,
                svc_port: 80,
                v6: false,
                masq: true,
                aff: None,
                eps: vec![
                    (IpAddr::from(Ipv4Addr::new(10, 42, 1, 3)), 8080),
                    (IpAddr::from(Ipv4Addr::new(10, 42, 2, 4)), 8080),
                    (IpAddr::from(Ipv4Addr::new(10, 42, 2, 9)), 8080),
                ],
                gap: None,
            }]
        );
        // Without the flag the not-ready ones are not served: the family is
        // not ready anywhere here, so no rule and no verdict table either.
        sv.get_mut("d/web").unwrap()["spec"]["publishNotReadyAddresses"] = json!(false);
        assert!(build_node_rules(&sv, &sl, "n1").is_empty());
        // Local still filters by node, but the node's own not-ready endpoint
        // is a serving target under the flag.
        let (mut sv, mut sl) = np_maps("Local");
        sv.get_mut("d/web").unwrap()["spec"]["publishNotReadyAddresses"] = json!(true);
        for ep in sl.get_mut("d/np-a").unwrap()["endpoints"]
            .as_array_mut()
            .unwrap()
        {
            if ep["addresses"][0] == "10.42.1.3" {
                ep["conditions"]["ready"] = json!(false);
            }
        }
        let local = build_node_rules(&sv, &sl, "n1");
        assert_eq!(
            local[0].eps,
            vec![
                (IpAddr::from(Ipv4Addr::new(10, 42, 1, 3)), 8080),
                (IpAddr::from(Ipv4Addr::new(10, 42, 2, 9)), 8080),
            ]
        );
        // The UDP conntrack reconcile counts them as serving too.
        let mut sv = BTreeMap::new();
        sv.insert(
            "d/log".into(),
            json!({"metadata": {"name": "log", "namespace": "d"}, "spec": {
                "clusterIP": "None", "type": "NodePort", "publishNotReadyAddresses": true,
                "ports": [{"name": "metrics", "port": 9200, "protocol": "UDP", "nodePort": 30085}]}}),
        );
        let mut sl = BTreeMap::new();
        sl.insert(
            "d/log-a".into(),
            slice(
                "log-a",
                "log",
                json!([{"addresses": ["10.42.7.7"], "conditions": {"ready": false}, "nodeName": "n1"}]),
                json!([{"name": "metrics", "port": 9090, "protocol": "UDP"}]),
            ),
        );
        assert_eq!(
            served_udp_nodeports(&sv, &sl).get(&30085),
            Some(&BTreeSet::from([(
                IpAddr::from(Ipv4Addr::new(10, 42, 7, 7)),
                9090u16
            )]))
        );
    }

    #[test]
    fn served_udp_nodeports_map_ready_endpoints_across_policies() {
        let mut sv = BTreeMap::new();
        sv.insert(
            "d/log".into(),
            json!({"metadata": {"name": "log", "namespace": "d"}, "spec": {
                "clusterIP": "10.43.0.9", "type": "NodePort",
                "externalTrafficPolicy": "Local",
                "ports": [{"name": "metrics", "port": 9200, "protocol": "UDP", "nodePort": 30081}]}}),
        );
        sv.insert(
            "d/web".into(),
            json!({"metadata": {"name": "web", "namespace": "d"}, "spec": {
                "clusterIP": "10.43.0.8", "type": "NodePort",
                "ports": [{"name": "http", "port": 80, "protocol": "TCP", "nodePort": 30082}]}}),
        );
        let mut sl = BTreeMap::new();
        sl.insert(
            "d/log-a".into(),
            slice(
                "log-a",
                "log",
                json!([
                    {"addresses": ["10.42.1.3"], "conditions": {"ready": true}, "nodeName": "n1"},
                    {"addresses": ["10.42.2.4"], "conditions": {"ready": true}, "nodeName": "n2"},
                    {"addresses": ["10.42.2.9"], "conditions": {"ready": false}, "nodeName": "n2"}
                ]),
                json!([{"name": "metrics", "port": 9090, "protocol": "UDP"}]),
            ),
        );
        sl.insert(
            "d/log-b".into(),
            slice(
                "log-b",
                "log",
                json!([{"addresses": ["fd00:42::3"], "conditions": {"ready": true}, "nodeName": "n2"}]),
                json!([{"name": "metrics", "port": 9090, "protocol": "UDP"}]),
            ),
        );
        sl.insert(
            "d/web-a".into(),
            slice(
                "web-a",
                "web",
                json!([{"addresses": ["10.42.5.5"], "conditions": {"ready": true}, "nodeName": "n1"}]),
                json!([{"name": "http", "port": 8080, "protocol": "TCP"}]),
            ),
        );
        // Ready endpoints of every node, both families, under a Local policy;
        // not-ready ones and TCP ports are absent.
        assert_eq!(
            served_udp_nodeports(&sv, &sl).get(&30081),
            Some(&BTreeSet::from([
                (IpAddr::from(Ipv4Addr::new(10, 42, 1, 3)), 9090u16),
                (IpAddr::from(Ipv4Addr::new(10, 42, 2, 4)), 9090u16),
                (
                    IpAddr::from(Ipv6Addr::new(0xfd00, 0x42, 0, 0, 0, 0, 0, 3)),
                    9090u16
                ),
            ]))
        );
        assert_eq!(served_udp_nodeports(&sv, &sl).get(&30082), None);
        // A service without a ready endpoint is absent: its flows age out.
        sv.get_mut("d/log").unwrap()["spec"]["ports"]
            .as_array_mut()
            .unwrap()
            .first_mut()
            .unwrap()["nodePort"] = json!(30083);
        for ep in sl.get_mut("d/log-a").unwrap()["endpoints"]
            .as_array_mut()
            .unwrap()
        {
            ep["conditions"]["ready"] = json!(false);
        }
        sl.get_mut("d/log-b").unwrap()["endpoints"]
            .as_array_mut()
            .unwrap()
            .first_mut()
            .unwrap()["conditions"]["ready"] = json!(false);
        assert_eq!(served_udp_nodeports(&sv, &sl).get(&30083), None);
    }

    #[test]
    fn stale_udp_flows_clear_nodeport_flows_off_serving_endpoints() {
        // Serving set of the UDP NodePort: one v4 and one v6 endpoint. The
        // service is Local here, yet a remote endpoint still served by the
        // service keeps its flows (upstream ignores policies when cleaning).
        let nodeports = BTreeMap::from([(
            30081u16,
            BTreeSet::from([
                (IpAddr::from(Ipv4Addr::new(10, 42, 1, 3)), 9090u16),
                (
                    IpAddr::from(Ipv6Addr::new(0xfd00, 0x42, 0, 0, 0, 0, 0, 3)),
                    9090u16,
                ),
            ]),
        )]);
        let flows = vec![
            flow("172.18.0.2", 30081, "10.42.1.3", 9090),
            flow("172.18.0.3", 30081, "10.42.2.4", 9090),
            flow("fd00:bb::2", 30081, "fd00:42::3", 9090),
            flow("fd00:bb::2", 30081, "fd00:42::9", 9090),
            // Same client, wrong backend port on the nodeport.
            flow("172.18.0.2", 30081, "10.42.1.3", 53),
            // Foreign dport and a NodePort of a service without endpoints.
            flow("172.18.0.4", 8080, "10.42.9.9", 8080),
            flow("172.18.0.5", 30099, "10.42.8.8", 8080),
        ];
        assert_eq!(
            stale_udp_flows(&[], &nodeports, &flows),
            vec![
                flow("172.18.0.2", 30081, "10.42.1.3", 53),
                flow("172.18.0.3", 30081, "10.42.2.4", 9090),
                flow("fd00:bb::2", 30081, "fd00:42::9", 9090),
            ]
        );
    }

    #[test]
    fn parses_conntrack_list_lines() {
        let dnat = "udp      17 16 src=10.244.1.5 dst=10.96.0.1 sport=51000 dport=53 packets=1 bytes=73 src=10.244.2.7 dst=10.244.1.5 sport=53 dport=51000 mark=0 use=2";
        assert_eq!(
            parse_conntrack_line(dnat),
            Some(flow("10.96.0.1", 53, "10.244.2.7", 53))
        );
        let unreplied = "udp      17 29 src=10.244.1.2 dst=10.96.0.10 sport=3353 dport=53 [UNREPLIED] src=10.96.0.10 dst=10.244.1.2 sport=53 dport=3353 mark=0 use=1";
        assert_eq!(
            parse_conntrack_line(unreplied),
            Some(flow("10.96.0.10", 53, "10.96.0.10", 53))
        );
        let v6 = "udp      17 29 src=fd00:10::5 dst=fd00:96::1 sport=40000 dport=53 src=fd00:10:244::7 dst=fd00:10::5 sport=53 dport=40000 mark=0 use=1";
        assert_eq!(
            parse_conntrack_line(v6),
            Some(flow("fd00:96::1", 53, "fd00:10:244::7", 53))
        );
        assert_eq!(parse_conntrack_line("Conntrack table empty"), None);
        assert_eq!(
            parse_conntrack_line(
                "udp 17 29 src=10.244.1.2 dst=not-an-ip sport=1 dport=53 src=10.244.1.3 sport=53"
            ),
            None
        );
    }

    #[test]
    fn conntrack_delete_args_target_one_nat_tuple() {
        let args = conntrack_delete_args(&flow("10.96.0.1", 53, "10.244.2.7", 53));
        let joined = args
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(
            joined,
            "-D -p udp --orig-dst 10.96.0.1 --orig-port-dst 53 --reply-src 10.244.2.7 --reply-port-src 53"
        );
    }

    #[test]
    fn flow_already_gone_matches_conntrack_no_match_messages() {
        let gone = |m: &str| flow_already_gone(&std::io::Error::other(m.to_string()));
        assert!(gone(
            "conntrack v1.4.9 (conntrack-tools): 0 flow entries have been deleted."
        ));
        assert!(gone(
            "conntrack v1.4.5 (conntrack-tools): such conntrack doesn't exist"
        ));
        assert!(!gone("conntrack: No such file or directory"));
        assert!(!gone("conntrack: operation not permitted"));
        assert!(!gone(
            "conntrack: unable to receive connection: Interrupted system call"
        ));
    }
}
