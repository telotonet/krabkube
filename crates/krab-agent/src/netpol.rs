use crate::client::Client;
use crate::watcher::{self, Msg};
use krab_controllers::kubelet::PodGateRequest;
use krab_controllers::util::{name, ns, s, uid};
use krab_runtime::native::net::policy_table;
use krab_runtime::{ContainerInfo, Runtime, is_managed};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::net::{Ipv4Addr, Ipv6Addr};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::time::{Instant, sleep_until};

const RETRY_MIN: Duration = Duration::from_secs(1);
const RETRY_MAX: Duration = Duration::from_secs(4);

type Labels = BTreeMap<String, String>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PodRef {
    uid: Box<str>,
    namespace: String,
    labels: Labels,
    ip: Ipv4Addr,
    ip6: Option<Ipv6Addr>,
    node: String,
    ports: Vec<(String, String, u16)>,
}

fn labels(o: &Value) -> Labels {
    o.as_object()
        .into_iter()
        .flatten()
        .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string())))
        .collect()
}

fn items(o: &Value) -> impl Iterator<Item = &Value> {
    o.as_array().into_iter().flatten()
}

fn pod_ipv6(o: &Value) -> Option<Ipv6Addr> {
    items(&o["status"]["podIPs"])
        .filter_map(|p| p["ip"].as_str())
        .find_map(|a| a.parse().ok())
}

pub fn pod_ref(o: &Value) -> Option<PodRef> {
    if o["spec"]["hostNetwork"] == true || matches!(s(o, "/status/phase"), "Succeeded" | "Failed") {
        return None;
    }
    Some(PodRef {
        uid: uid(o).into(),
        namespace: ns(o).to_string(),
        labels: labels(&o["metadata"]["labels"]),
        ip: s(o, "/status/podIP").parse().ok()?,
        ip6: pod_ipv6(o),
        node: s(o, "/spec/nodeName").to_string(),
        ports: items(&o["spec"]["containers"])
            .flat_map(|c| items(&c["ports"]))
            .filter_map(|p| {
                Some((
                    p["name"].as_str()?.to_string(),
                    p["protocol"].as_str().unwrap_or("TCP").to_string(),
                    u16::try_from(p["containerPort"].as_u64()?).ok()?,
                ))
            })
            .collect(),
    })
}

fn selects(selector: &Value, labels: &Labels) -> bool {
    let exact = selector["matchLabels"]
        .as_object()
        .into_iter()
        .flatten()
        .all(|(k, v)| labels.get(k).map(String::as_str) == v.as_str());
    exact
        && items(&selector["matchExpressions"]).all(|e| {
            let have = labels.get(s(e, "/key"));
            let listed = || have.is_some_and(|h| items(&e["values"]).any(|v| v == h.as_str()));
            match s(e, "/operator") {
                "In" => listed(),
                "NotIn" => !listed(),
                "Exists" => have.is_some(),
                "DoesNotExist" => have.is_none(),
                _ => false,
            }
        })
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct IpNet(bool, u128, u8);

impl IpNet {
    fn family(self) -> &'static str {
        if self.0 { "ip6" } else { "ip" }
    }
}

impl std::fmt::Display for IpNet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.0 {
            write!(f, "{}/{}", Ipv6Addr::from(self.1), self.2)
        } else {
            write!(f, "{}/{}", Ipv4Addr::from(self.1 as u32), self.2)
        }
    }
}

fn mask(prefix: u8, v6: bool) -> u128 {
    if v6 {
        u128::MAX.checked_shl(128 - u32::from(prefix)).unwrap_or(0)
    } else {
        u128::from(u32::MAX.checked_shl(32 - u32::from(prefix)).unwrap_or(0))
    }
}

fn cidr(text: &str) -> Option<IpNet> {
    let (addr, len) = text.split_once('/')?;
    let len: u8 = len.parse().ok()?;
    if let Ok(ip) = addr.parse::<Ipv4Addr>() {
        if len > 32 {
            return None;
        }
        return Some(IpNet(
            false,
            u128::from(u32::from(ip)) & mask(len, false),
            len,
        ));
    }
    let ip = addr.parse::<Ipv6Addr>().ok()?;
    if len > 128 {
        return None;
    }
    Some(IpNet(true, u128::from(ip) & mask(len, true), len))
}

fn covers(outer: IpNet, inner: IpNet) -> bool {
    outer.0 == inner.0 && outer.2 <= inner.2 && inner.1 & mask(outer.2, outer.0) == outer.1
}

fn disjoint(cidrs: BTreeSet<IpNet>) -> Vec<IpNet> {
    cidrs
        .iter()
        .filter(|a| !cidrs.iter().any(|b| b != *a && covers(*b, **a)))
        .copied()
        .collect()
}

fn ranges(mut spans: Vec<(u16, u16)>) -> Vec<String> {
    spans.sort_unstable();
    let mut out: Vec<(u16, u16)> = Vec::new();
    for (from, to) in spans {
        match out.last_mut() {
            Some(last) if u32::from(from) <= u32::from(last.1) + 1 => last.1 = last.1.max(to),
            _ => out.push((from, to)),
        }
    }
    out.into_iter()
        .map(|(a, b)| {
            if a == b {
                a.to_string()
            } else {
                format!("{a}-{b}")
            }
        })
        .collect()
}

fn set<T: ToString>(values: impl IntoIterator<Item = T>) -> String {
    let v: Vec<String> = values.into_iter().map(|x| x.to_string()).collect();
    format!("{{ {} }}", v.join(", "))
}

struct World<'a> {
    namespaces: &'a BTreeMap<String, Labels>,
    pods: &'a BTreeMap<String, PodRef>,
}

impl World<'_> {
    fn matches(&self, peer: &Value, own_ns: &str, pod: &PodRef) -> bool {
        let (by_ns, by_pod) = (&peer["namespaceSelector"], &peer["podSelector"]);
        if by_ns.is_null() && by_pod.is_null() {
            return false;
        }
        let ns_ok = if by_ns.is_null() {
            pod.namespace == own_ns
        } else {
            self.namespaces
                .get(&pod.namespace)
                .is_some_and(|l| selects(by_ns, l))
        };
        ns_ok && (by_pod.is_null() || selects(by_pod, &pod.labels))
    }

    fn named_egress(&self, rule: &Value, own_ns: &str) -> Vec<String> {
        let named: Value = items(&rule["ports"])
            .filter(|p| p["port"].is_string())
            .cloned()
            .collect();
        if named.as_array().is_none_or(Vec::is_empty) {
            return Vec::new();
        }
        let peers = &rule["to"];
        let open = peers.as_array().is_none_or(Vec::is_empty);
        let mut by_port: BTreeMap<String, (BTreeSet<Ipv4Addr>, BTreeSet<Ipv6Addr>)> =
            BTreeMap::new();
        for pod in self
            .pods
            .values()
            .filter(|p| open || items(peers).any(|peer| self.matches(peer, own_ns, p)))
        {
            for port in port_matches(&named, Some(pod)) {
                let entry = by_port.entry(port).or_default();
                entry.0.insert(pod.ip);
                entry.1.extend(pod.ip6);
            }
        }
        let mut out = Vec::new();
        for (port, (ips4, ips6)) in by_port {
            if !ips4.is_empty() {
                out.push(format!("ip daddr {} {port}", set(ips4)));
            }
            if !ips6.is_empty() {
                out.push(format!("ip6 daddr {} {port}", set(ips6)));
            }
        }
        out
    }

    fn peers(&self, peers: &Value, own_ns: &str, field: &str) -> Vec<String> {
        if peers.as_array().is_none_or(Vec::is_empty) {
            return vec![String::new()];
        }
        let mut out = Vec::new();
        let mut ips4: BTreeSet<Ipv4Addr> = BTreeSet::new();
        let mut ips6: BTreeSet<Ipv6Addr> = BTreeSet::new();
        for peer in items(peers) {
            if peer["ipBlock"].is_object() {
                let Some(block) = cidr(s(peer, "/ipBlock/cidr")) else {
                    continue;
                };
                let except: Vec<IpNet> = disjoint(
                    items(&peer["ipBlock"]["except"])
                        .filter_map(|e| cidr(e.as_str()?))
                        .collect(),
                )
                .into_iter()
                .filter(|e| e.0 == block.0)
                .collect();
                let mut m = format!("{} {field} {} ", block.family(), block);
                if !except.is_empty() {
                    m.push_str(&format!("{} {field} != {} ", block.family(), set(except)));
                }
                out.push(m);
                continue;
            }
            for pod in self.pods.values().filter(|p| self.matches(peer, own_ns, p)) {
                ips4.insert(pod.ip);
                ips6.extend(pod.ip6);
            }
        }
        if !ips4.is_empty() {
            out.push(format!("ip {field} {} ", set(ips4)));
        }
        if !ips6.is_empty() {
            out.push(format!("ip6 {field} {} ", set(ips6)));
        }
        out
    }
}

fn port_matches(ports: &Value, target: Option<&PodRef>) -> Vec<String> {
    if ports.as_array().is_none_or(Vec::is_empty) {
        return vec![String::new()];
    }
    let mut any = BTreeSet::new();
    let mut numbered: BTreeMap<&str, Vec<(u16, u16)>> = BTreeMap::new();
    for p in items(ports) {
        let upper = p["protocol"].as_str().unwrap_or("TCP");
        let proto = match upper {
            "TCP" => "tcp",
            "UDP" => "udp",
            "SCTP" => "sctp",
            _ => continue,
        };
        let port = &p["port"];
        if port.is_null() {
            any.insert(proto);
        } else if let Some(n) = port.as_u64().and_then(|n| u16::try_from(n).ok()) {
            let end = p["endPort"].as_u64().and_then(|e| u16::try_from(e).ok());
            numbered
                .entry(proto)
                .or_default()
                .push((n, end.unwrap_or(n).max(n)));
        } else if let (Some(wanted), Some(pod)) = (port.as_str(), target) {
            for (n, pr, number) in &pod.ports {
                if n == wanted && pr == upper {
                    numbered.entry(proto).or_default().push((*number, *number));
                }
            }
        }
    }
    let mut out: Vec<String> = any.iter().map(|p| format!("meta l4proto {p} ")).collect();
    out.extend(
        numbered
            .into_iter()
            .filter(|(p, _)| !any.contains(p))
            .map(|(p, v)| format!("{p} dport {} ", set(ranges(v)))),
    );
    out
}

fn policy_types(policy: &Value) -> (bool, bool) {
    match policy["spec"]["policyTypes"].as_array() {
        Some(t) if !t.is_empty() => (
            t.iter().any(|x| x == "Ingress"),
            t.iter().any(|x| x == "Egress"),
        ),
        _ => (
            true,
            policy["spec"]["egress"]
                .as_array()
                .is_some_and(|rules| !rules.is_empty()),
        ),
    }
}

pub fn compile(
    policies: &BTreeMap<String, Value>,
    namespaces: &BTreeMap<String, Labels>,
    pods: &BTreeMap<String, PodRef>,
    node: &str,
    bridge: &str,
) -> String {
    let world = World { namespaces, pods };
    let table = policy_table(bridge);
    let mut jumps = String::new();
    let mut chains = String::new();
    let mut count = 0usize;
    for (ingress, rules_key, peer_key, field, own_field) in [
        (true, "ingress", "from", "saddr", "daddr"),
        (false, "egress", "to", "daddr", "saddr"),
    ] {
        let hook = if ingress { "oifname" } else { "iifname" };
        for pod in pods.values().filter(|p| p.node == node) {
            let selected: Vec<&Value> = policies
                .values()
                .filter(|p| isolates(p, pod, ingress))
                .collect();
            if selected.is_empty() {
                continue;
            }
            let mut lines = BTreeSet::new();
            for rule in selected.iter().flat_map(|p| items(&p["spec"][rules_key])) {
                let ports = port_matches(&rule["ports"], ingress.then_some(pod));
                for peer in world.peers(&rule[peer_key], &pod.namespace, field) {
                    for port in &ports {
                        lines.insert(format!("\t\t{peer}{port}return\n"));
                    }
                }
                if !ingress {
                    for line in world.named_egress(rule, &pod.namespace) {
                        lines.insert(format!("\t\t{line}return\n"));
                    }
                }
            }
            let chain = format!("p{count}");
            count += 1;
            jumps.push_str(&format!(
                "\t\t{hook} \"{bridge}\" ip {own_field} {} jump {chain}\n",
                pod.ip
            ));
            if let Some(ip6) = pod.ip6 {
                jumps.push_str(&format!(
                    "\t\t{hook} \"{bridge}\" ip6 {own_field} {ip6} jump {chain}\n"
                ));
            }
            chains.push_str(&format!(
                "\tchain {chain} {{\n{}\t\tdrop\n\t}}\n",
                lines.into_iter().collect::<String>()
            ));
        }
    }
    let reset = format!("table inet {table} {{}}\ndelete table inet {table}\n");
    if count == 0 {
        return reset;
    }
    format!(
        "{reset}table inet {table} {{\n\tchain forward {{\n\t\ttype filter hook forward priority filter; policy accept;\n\t\tct state established,related accept\n{jumps}\t}}\n{chains}}}\n"
    )
}

pub fn filter_bridged_traffic(bridge: &str) -> Result<(), String> {
    for (knob, required) in [("nf_call_iptables", true), ("nf_call_ip6tables", false)] {
        let path = format!("/sys/class/net/{bridge}/bridge/{knob}");
        let written = std::fs::write(&path, "1");
        if required || std::path::Path::new("/proc/sys/net/ipv6").exists() {
            written.map_err(|e| {
                format!("--network-policy needs the br_netfilter kernel module (modprobe br_netfilter): {path}: {e}")
            })?;
        }
    }
    Ok(())
}

fn apply<T>(map: &mut BTreeMap<String, T>, msg: Msg, convert: impl Fn(&Value) -> Option<T>) {
    let key = |o: &Value| format!("{}/{}", ns(o), name(o));
    match msg {
        Msg::Reset(all) => {
            *map = all
                .iter()
                .filter_map(|o| Some((key(o), convert(o)?)))
                .collect();
        }
        Msg::Upsert(o) => match convert(&o) {
            Some(v) => {
                map.insert(key(&o), v);
            }
            None => {
                map.remove(&key(&o));
            }
        },
        Msg::Delete(o) => {
            map.remove(&key(&o));
        }
        Msg::Stale => {}
    }
}

fn forget_pending(pending: &mut BTreeMap<String, PodRef>, msg: &Msg) {
    let key = |o: &Value| format!("{}/{}", ns(o), name(o));
    let matches = |p: &PodRef, o: &Value| {
        p.uid.as_ref() == uid(o)
            && (matches!(s(o, "/status/phase"), "Succeeded" | "Failed")
                || (s(o, "/status/podIP").parse::<Ipv4Addr>().ok() == Some(p.ip)
                    && p.ip6.is_none_or(|ip6| pod_ipv6(o) == Some(ip6))))
    };
    match msg {
        Msg::Reset(all) => {
            for o in all {
                let k = key(o);
                if pending.get(&k).is_some_and(|p| matches(p, o)) {
                    pending.remove(&k);
                }
            }
        }
        Msg::Upsert(o) => {
            let k = key(o);
            if pending.get(&k).is_some_and(|p| matches(p, o)) {
                pending.remove(&k);
            }
        }
        Msg::Delete(o) => {
            let k = key(o);
            if pending.get(&k).is_some_and(|p| p.uid.as_ref() == uid(o)) {
                pending.remove(&k);
            }
        }
        Msg::Stale => {}
    }
}

fn isolates(policy: &Value, pod: &PodRef, ingress: bool) -> bool {
    let (i, e) = policy_types(policy);
    ns(policy) == pod.namespace
        && (if ingress { i } else { e })
        && selects(&policy["spec"]["podSelector"], &pod.labels)
}

fn allows_probe_override(
    policies: &BTreeMap<String, Value>,
    pods: &BTreeMap<String, PodRef>,
    node: &str,
    source_uid: &str,
    target_uid: &str,
    target_ip: Ipv4Addr,
) -> bool {
    let find = |uid: &str| {
        pods.values()
            .find(|p| p.node == node && p.uid.as_ref() == uid)
    };
    let (Some(source), Some(target)) = (find(source_uid), find(target_uid)) else {
        return false;
    };
    target.ip == target_ip
        && policies
            .values()
            .all(|p| !isolates(p, source, false) && !isolates(p, target, true))
}

type LiveIps<'a> = BTreeMap<Ipv4Addr, (&'a str, Option<Ipv6Addr>)>;

fn live_ips(containers: &[ContainerInfo]) -> LiveIps<'_> {
    containers
        .iter()
        .filter(|c| is_managed(c))
        .filter_map(|c| {
            Some((
                c.ip.parse().ok()?,
                (c.labels.get("krab.io/uid")?.as_str(), c.ip6.parse().ok()),
            ))
        })
        .collect()
}

fn owns_ip(p: &PodRef, live: &LiveIps<'_>) -> bool {
    !p.uid.is_empty()
        && live.get(&p.ip).is_some_and(|(uid, ip6)| {
            *uid == p.uid.as_ref() && p.ip6.is_none_or(|ip| Some(ip) == *ip6)
        })
}

pub async fn run<R: Runtime>(
    c: Arc<Client>,
    rt: Arc<R>,
    node: String,
    bridge: String,
    mut commands: mpsc::Receiver<PodGateRequest>,
) -> Result<(), String> {
    filter_bridged_traffic(&bridge)?;
    let (tx, mut rx) = mpsc::channel(64);
    let paths = [
        "/apis/networking.k8s.io/v1/networkpolicies",
        "/api/v1/namespaces",
        "/api/v1/pods",
    ];
    for (kind, path) in paths.into_iter().enumerate() {
        let (itx, mut irx) = mpsc::channel(16);
        tokio::spawn(watcher::run(c.clone(), path.into(), itx));
        let tx = tx.clone();
        tokio::spawn(async move {
            while let Some(m) = irx.recv().await {
                if tx.send((kind, Some(m))).await.is_err() {
                    return;
                }
            }
            let _ = tx.send((kind, None)).await;
        });
    }
    drop(tx);
    let mut policies = BTreeMap::new();
    let mut namespaces = BTreeMap::new();
    let mut pods = BTreeMap::new();
    let mut pending = BTreeMap::new();
    let mut waiting = Vec::new();
    let mut probe_requests = Vec::new();
    let mut synced = [false; 3];
    let mut applied = String::new();
    let mut tick = tokio::time::interval(Duration::from_secs(30));
    let mut retry_at = None;
    let mut retry_delay = RETRY_MIN;
    loop {
        let mut command = None;
        let mut next = tokio::select! {
            m = rx.recv() => Some(m.ok_or("network policy watches stopped")?),
            _ = tick.tick() => {
                applied.clear();
                None
            }
            _ = sleep_until(retry_at.unwrap_or_else(Instant::now)),
                if synced == [true; 3] && retry_at.is_some() => None,
            Some(request) = commands.recv() => {
                command = Some(request);
                None
            }
        };
        tokio::time::sleep(Duration::from_millis(100)).await;
        for _ in 0..=commands.max_capacity() {
            let Some(request) = command.take().or_else(|| commands.try_recv().ok()) else {
                break;
            };
            match request {
                PodGateRequest::Start { pod, done } => {
                    if let Some(p) = pod_ref(&pod).filter(|p| p.node == node && !p.uid.is_empty()) {
                        let k = format!("{}/{}", ns(&pod), name(&pod));
                        waiting.push((k.clone(), p.uid.clone(), p.ip, p.ip6, done));
                        pending.insert(k, p);
                    }
                }
                PodGateRequest::ProbeOverride {
                    source_uid,
                    target_uid,
                    target_ip,
                    done,
                } => {
                    probe_requests.push((source_uid, target_uid, target_ip, done));
                }
            }
        }
        while let Some((kind, msg)) = next.take().or_else(|| rx.try_recv().ok()) {
            let msg = msg.ok_or_else(|| format!("network policy watch {} stopped", paths[kind]))?;
            match &msg {
                Msg::Reset(_) => synced[kind] = true,
                Msg::Stale => synced[kind] = false,
                _ => {}
            }
            match kind {
                0 => apply(&mut policies, msg, |o| Some(o.clone())),
                1 => apply(&mut namespaces, msg, |o| {
                    Some(labels(&o["metadata"]["labels"]))
                }),
                _ => {
                    forget_pending(&mut pending, &msg);
                    apply(&mut pods, msg, pod_ref);
                }
            }
        }
        waiting.retain(|(_, _, _, _, done)| !done.is_closed());
        probe_requests.retain(|(_, _, _, done)| !done.is_closed());
        if synced != [true; 3] || retry_at.is_some_and(|at| Instant::now() < at) {
            continue;
        }
        let result = async {
            let containers = rt
                .list()
                .await
                .map_err(|e| format!("cannot confirm local pod IPs: {e}"))?;
            let live = live_ips(&containers);
            pending.retain(|_, p| owns_ip(p, &live));
            let by_name: BTreeMap<String, Labels> = namespaces
                .iter()
                .map(|(k, v): (&String, &Labels)| {
                    (k.trim_start_matches('/').to_string(), v.clone())
                })
                .collect();
            let mut known = pods.clone();
            known.retain(|_, p| p.node != node || owns_ip(p, &live));
            known.extend(pending.clone());
            let script = compile(&policies, &by_name, &known, &node, &bridge);
            if script != applied {
                applied.clear();
                filter_bridged_traffic(&bridge)?;
                tokio::time::timeout(
                    Duration::from_secs(5),
                    crate::wg::run_cmd("nft", &["-f", "-"], Some(script.as_bytes())),
                )
                .await
                .map_err(|_| "timed out applying nft rules")?
                .map_err(|e| e.to_string())?;
                applied = script;
            }
            Ok::<_, String>(known)
        }
        .await;
        let known = match result {
            Ok(known) => known,
            Err(e) => {
                eprintln!("krab-agent: network policy: {e}");
                retry_at = Some(Instant::now() + retry_delay);
                retry_delay = (retry_delay * 2).min(RETRY_MAX);
                continue;
            }
        };
        retry_at = None;
        retry_delay = RETRY_MIN;
        for (key, uid, ip, ip6, done) in waiting.drain(..) {
            if known
                .get(&key)
                .is_some_and(|p| p.node == node && p.uid == uid && p.ip == ip && p.ip6 == ip6)
            {
                let _ = done.send(());
            }
        }
        for (source_uid, target_uid, target_ip, done) in probe_requests.drain(..) {
            if allows_probe_override(
                &policies,
                &known,
                &node,
                &source_uid,
                &target_uid,
                target_ip,
            ) {
                let _ = done.send(());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn pod(namespace: &str, app: &str, ip: &str, node: &str) -> (String, PodRef) {
        pod_with_ips(namespace, app, &[ip], node)
    }

    fn pod_with_ips(namespace: &str, app: &str, ips: &[&str], node: &str) -> (String, PodRef) {
        let o = json!({"metadata": {"namespace": namespace, "name": app, "labels": {"app": app}},
            "spec": {"nodeName": node, "containers": [{"ports": [{"name": "http", "containerPort": 8080}]}]},
            "status": {"podIP": ips[0],
                "podIPs": ips.iter().map(|i| json!({"ip": i})).collect::<Vec<_>>(),
                "phase": "Running"}});
        (format!("{namespace}/{app}"), pod_ref(&o).unwrap())
    }

    fn world() -> (BTreeMap<String, Labels>, BTreeMap<String, PodRef>) {
        let namespaces = [
            ("a".to_string(), Labels::from([("team".into(), "x".into())])),
            ("b".to_string(), Labels::new()),
        ]
        .into();
        let pods = [
            pod("a", "web", "10.42.0.2", "me"),
            pod("a", "api", "10.42.0.3", "me"),
            pod("b", "web", "10.42.1.2", "other"),
        ]
        .into();
        (namespaces, pods)
    }

    fn policies(spec: Value) -> BTreeMap<String, Value> {
        [(
            "a/p".to_string(),
            json!({"metadata": {"namespace": "a", "name": "p"}, "spec": spec}),
        )]
        .into()
    }

    #[test]
    fn no_policy_leaves_no_table() {
        let (n, p) = world();
        assert_eq!(
            compile(&BTreeMap::new(), &n, &p, "me", "krab0"),
            "table inet krab_np {}\ndelete table inet krab_np\n"
        );
        let table = policy_table("cni0");
        assert_ne!(table, "krab_np");
        assert_eq!(
            compile(&BTreeMap::new(), &n, &p, "me", "cni0"),
            format!("table inet {table} {{}}\ndelete table inet {table}\n")
        );
    }

    #[test]
    fn pod_jumps_are_scoped_to_the_bridge_and_own_table() {
        let (n, p) = world();
        let out = compile(
            &policies(json!({"podSelector": {}, "policyTypes": ["Ingress", "Egress"]})),
            &n,
            &p,
            "me",
            "krab9",
        );
        let table = policy_table("krab9");
        assert!(out.contains(&format!("table inet {table} {{\n")));
        assert!(out.contains("oifname \"krab9\" ip daddr 10.42.0.2 jump"));
        assert!(out.contains("iifname \"krab9\" ip saddr 10.42.0.2 jump"));
        assert!(!out.contains("iifname \"krab9\" ip daddr"));
        assert!(!out.contains("oifname \"krab9\" ip saddr"));
        assert!(!out.contains("krab_np "));
        assert!(!out.contains("krab_np\n"));
    }

    #[test]
    fn default_deny_isolates_only_local_pods_of_the_namespace() {
        let (n, p) = world();
        let out = compile(&policies(json!({"podSelector": {}})), &n, &p, "me", "krab0");
        assert!(
            out.contains("oifname \"krab0\" ip daddr 10.42.0.2 jump")
                && out.contains("oifname \"krab0\" ip daddr 10.42.0.3 jump")
        );
        assert!(!out.contains("10.42.1.2") && !out.contains("ip saddr 10.42.0.2 jump"));
        assert!(!out.contains("return"));
    }

    #[test]
    fn empty_policy_types_default_to_ingress_and_add_egress_for_rules() {
        let (namespaces, pods) = world();
        let mut policy = json!({"podSelector": {}, "policyTypes": [], "egress": []});
        let render = |policy| compile(&policies(policy), &namespaces, &pods, "me", "krab0");
        let ingress = render(policy.clone());
        assert!(ingress.contains("oifname \"krab0\" ip daddr 10.42.0.2 jump"));
        assert!(!ingress.contains("ip saddr 10.42.0.2 jump"));

        policy["egress"] = json!([{}]);
        let both = render(policy);
        assert!(both.contains("oifname \"krab0\" ip daddr 10.42.0.2 jump"));
        assert!(both.contains("iifname \"krab0\" ip saddr 10.42.0.2 jump"));
    }

    #[test]
    fn peers_and_named_ports_are_resolved() {
        let (n, p) = world();
        let out = compile(
            &policies(
                json!({"podSelector": {"matchLabels": {"app": "api"}}, "ingress": [{
                "from": [{"podSelector": {"matchLabels": {"app": "web"}}},
                         {"ipBlock": {"cidr": "192.168.0.9/24", "except": ["192.168.0.1/32"]}}],
                "ports": [{"port": "http"}, {"port": 9000, "endPort": 9010}, {"protocol": "UDP"}]}]}),
            ),
            &n,
            &p,
            "me",
            "krab0",
        );
        assert!(out.contains("ip saddr { 10.42.0.2 } tcp dport { 8080, 9000-9010 } return"));
        assert!(out.contains("ip saddr { 10.42.0.2 } meta l4proto udp return"));
        assert!(out.contains("ip saddr 192.168.0.0/24 ip saddr != { 192.168.0.1/32 } tcp dport"));
    }

    #[test]
    fn namespace_selector_and_egress() {
        let (n, p) = world();
        let out = compile(
            &policies(
                json!({"podSelector": {"matchExpressions": [{"key": "app", "operator": "In", "values": ["api"]}]},
                "policyTypes": ["Egress"],
                "egress": [{"to": [{"namespaceSelector": {"matchLabels": {"team": "x"}}, "podSelector": {"matchLabels": {"app": "web"}}}]}]}),
            ),
            &n,
            &p,
            "me",
            "krab0",
        );
        assert!(out.contains("iifname \"krab0\" ip saddr 10.42.0.3 jump p0"));
        assert!(out.contains("ip daddr { 10.42.0.2 } return"));
        assert!(!out.contains("ip daddr 10.42.0.3 jump"));
    }

    #[test]
    fn named_egress_ports_are_resolved_per_destination() {
        let (n, p) = world();
        let out = compile(
            &policies(
                json!({"podSelector": {"matchLabels": {"app": "api"}}, "policyTypes": ["Egress"],
                "egress": [{"to": [{"podSelector": {"matchLabels": {"app": "web"}}}],
                            "ports": [{"port": "http"}]}]}),
            ),
            &n,
            &p,
            "me",
            "krab0",
        );
        assert!(out.contains("ip daddr { 10.42.0.2 } tcp dport { 8080 } return"));
        assert!(!out.contains("10.42.1.2"));
    }

    #[test]
    fn a_starting_pod_is_kept_until_the_api_reports_it() {
        let (key, mut p) = pod("a", "web", "10.42.0.2", "me");
        p.uid = "current".into();
        p.ip6 = "fd00::2".parse().ok();
        let mut pending = BTreeMap::from([(key, p)]);
        let bare = json!({"metadata": {"namespace": "a", "name": "web", "uid": "current"}, "status": {"phase": "Pending"}});
        forget_pending(&mut pending, &Msg::Upsert(bare.clone()));
        forget_pending(&mut pending, &Msg::Reset(vec![bare.clone()]));
        forget_pending(&mut pending, &Msg::Reset(vec![]));
        let mut stale = bare.clone();
        stale["metadata"]["uid"] = json!("previous");
        stale["status"]["podIP"] = json!("10.42.0.2");
        forget_pending(&mut pending, &Msg::Upsert(stale.clone()));
        forget_pending(&mut pending, &Msg::Reset(vec![stale.clone()]));
        forget_pending(&mut pending, &Msg::Delete(stale));
        let mut status = bare;
        status["status"]["podIP"] = json!("10.42.0.3");
        forget_pending(&mut pending, &Msg::Upsert(status.clone()));
        assert_eq!(pending.len(), 1);
        status["status"]["podIP"] = json!("10.42.0.2");
        forget_pending(&mut pending, &Msg::Upsert(status.clone()));
        assert_eq!(pending.len(), 1);
        status["status"]["podIPs"] = json!([{"ip": "10.42.0.2"}, {"ip": "fd00::3"}]);
        forget_pending(&mut pending, &Msg::Reset(vec![status.clone()]));
        assert_eq!(pending.len(), 1);
        status["status"]["podIPs"][1]["ip"] = json!("fd00::2");
        forget_pending(&mut pending, &Msg::Upsert(status));
        assert!(pending.is_empty());
    }

    #[test]
    fn a_reused_ip_only_matches_its_current_pod() {
        let (_, mut p) = pod("a", "web", "10.42.0.2", "me");
        let owned = BTreeMap::from([(p.ip, ("current", "fd00::2".parse().ok()))]);
        p.uid = "previous".into();
        assert!(!owns_ip(&p, &owned));
        p.uid = "current".into();
        assert!(owns_ip(&p, &owned));
        p.ip6 = "fd00::3".parse().ok();
        assert!(!owns_ip(&p, &owned));
        p.ip6 = "fd00::2".parse().ok();
        assert!(owns_ip(&p, &owned));
        assert!(!owns_ip(&p, &BTreeMap::new()));
    }

    #[test]
    fn probe_override_requires_live_unisolated_source_and_target() {
        let (source_key, mut source) = pod("a", "source", "10.42.0.2", "me");
        let (target_key, mut target) = pod("a", "target", "10.42.0.3", "me");
        source.uid = "source".into();
        target.uid = "target".into();
        let target_ip = target.ip;
        let pods = BTreeMap::from([(source_key, source), (target_key, target)]);
        let check = |policies: &BTreeMap<String, Value>, uid: &str| {
            allows_probe_override(policies, &pods, "me", "source", uid, target_ip)
        };
        assert!(check(&BTreeMap::new(), "target"));
        assert!(!check(&BTreeMap::new(), "previous"));
        let ingress = policies(json!({
            "podSelector": {"matchLabels": {"app": "target"}}, "policyTypes": ["Ingress"]
        }));
        let egress = policies(json!({
            "podSelector": {"matchLabels": {"app": "source"}}, "policyTypes": ["Egress"]
        }));
        assert!(!check(&ingress, "target"));
        assert!(!check(&egress, "target"));
    }

    #[test]
    fn overlapping_ports_and_excepts_are_merged() {
        assert_eq!(
            ranges(vec![
                (80, 80),
                (70, 90),
                (91, 95),
                (200, 200),
                (65535, 65535)
            ]),
            ["70-95", "200", "65535"]
        );
        let except = [
            "10.0.0.0/8",
            "10.1.0.0/16",
            "192.168.0.0/24",
            "fd00::/8",
            "fd00:1::/32",
        ];
        assert_eq!(
            disjoint(except.iter().map(|c| cidr(c).unwrap()).collect())
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<String>>(),
            ["10.0.0.0/8", "192.168.0.0/24", "fd00::/8"]
        );
    }

    #[test]
    fn a_selector_matching_nothing_allows_nothing() {
        let (n, p) = world();
        let out = compile(
            &policies(json!({"podSelector": {}, "ingress": [
                {"from": [{"podSelector": {"matchLabels": {"app": "absent"}}}]},
                {"ports": [{"port": "unknown"}]}]})),
            &n,
            &p,
            "me",
            "krab0",
        );
        assert!(!out.contains("return"));
    }

    #[test]
    fn pod_ref_reads_the_second_family_from_pod_ips() {
        let (_, p) = pod("a", "web", "10.42.0.2", "me");
        assert_eq!(p.ip6, None);
        let (_, p) = pod_with_ips("a", "web", &["10.42.0.2", "fd00:96::2"], "me");
        assert_eq!(p.ip6, Some("fd00:96::2".parse().unwrap()));
    }

    #[test]
    fn dual_stack_pods_are_isolated_in_both_families() {
        let (n, mut p) = world();
        p.extend([pod_with_ips("a", "db", &["10.42.0.4", "fd00:96::4"], "me")]);
        let out = compile(
            &policies(json!({"podSelector": {}, "policyTypes": ["Ingress", "Egress"]})),
            &n,
            &p,
            "me",
            "krab0",
        );
        assert!(out.contains("oifname \"krab0\" ip daddr 10.42.0.4 jump"));
        assert!(out.contains("oifname \"krab0\" ip6 daddr fd00:96::4 jump"));
        assert!(out.contains("iifname \"krab0\" ip6 saddr fd00:96::4 jump"));
        let chain = out
            .lines()
            .find(|l| l.contains("ip6 daddr fd00:96::4 jump"))
            .unwrap()
            .rsplit(' ')
            .next()
            .unwrap();
        assert!(out.contains(&format!("chain {chain} {{\n\t\tdrop\n\t}}\n")));
        assert!(!out.contains("ip6 daddr 10.42.0.2"));
        assert!(!out.contains("ip6 saddr 10.42.0.2"));
    }

    #[test]
    fn ipblock_rules_are_scoped_to_their_family() {
        let (n, p) = world();
        let out = compile(
            &policies(json!({
                "podSelector": {"matchLabels": {"app": "api"}}, "policyTypes": ["Egress"],
                "egress": [{"to": [
                    {"ipBlock": {"cidr": "fd00:200:64::/64",
                                 "except": ["fd00:200:64:1::/64", "10.0.0.0/8"]}},
                    {"ipBlock": {"cidr": "192.168.0.0/24"}}]}]})),
            &n,
            &p,
            "me",
            "krab0",
        );
        assert!(
            out.contains("ip6 daddr fd00:200:64::/64 ip6 daddr != { fd00:200:64:1::/64 } return")
        );
        assert!(out.contains("ip daddr 192.168.0.0/24 return"));
        assert!(!out.contains("ip daddr fd00:"));
        assert!(!out.contains("ip6 daddr 192.168."));
        assert!(!out.contains("ip daddr != { 10.0.0.0/8"));
        assert!(!out.contains("10.0.0.0/8"));
    }

    #[test]
    fn selector_peers_cover_both_families() {
        let (n, mut p) = world();
        p.extend([pod_with_ips("a", "web", &["10.42.0.2", "fd00:96::2"], "me")]);
        let out = compile(
            &policies(
                json!({"podSelector": {"matchLabels": {"app": "api"}}, "ingress": [
                {"from": [{"podSelector": {"matchLabels": {"app": "web"}}}]}]}),
            ),
            &n,
            &p,
            "me",
            "krab0",
        );
        assert!(out.contains("ip saddr { 10.42.0.2 } return"));
        assert!(out.contains("ip6 saddr { fd00:96::2 } return"));
    }

    #[test]
    fn named_egress_covers_dual_stack_destinations() {
        let (n, mut p) = world();
        p.extend([pod_with_ips("a", "web", &["10.42.0.2", "fd00:96::2"], "me")]);
        let out = compile(
            &policies(json!({
                "podSelector": {"matchLabels": {"app": "api"}}, "policyTypes": ["Egress"],
                "egress": [{"to": [{"podSelector": {"matchLabels": {"app": "web"}}}],
                            "ports": [{"port": "http"}]}]})),
            &n,
            &p,
            "me",
            "krab0",
        );
        assert!(out.contains("ip daddr { 10.42.0.2 } tcp dport { 8080 } return"));
        assert!(out.contains("ip6 daddr { fd00:96::2 } tcp dport { 8080 } return"));
    }
}
