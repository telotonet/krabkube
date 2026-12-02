use crate::client::Client;
use crate::watcher::{self, Msg};
use krab_controllers::util::{name, ns, s};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::net::Ipv4Addr;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;

pub const TABLE: &str = "krab_np";

type Labels = BTreeMap<String, String>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PodRef {
    namespace: String,
    labels: Labels,
    ip: Ipv4Addr,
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

pub fn pod_ref(o: &Value) -> Option<PodRef> {
    if o["spec"]["hostNetwork"] == true || matches!(s(o, "/status/phase"), "Succeeded" | "Failed") {
        return None;
    }
    Some(PodRef {
        namespace: ns(o).to_string(),
        labels: labels(&o["metadata"]["labels"]),
        ip: s(o, "/status/podIP").parse().ok()?,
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

fn cidr(text: &str) -> Option<String> {
    let (ip, len) = text.split_once('/')?;
    let ip: Ipv4Addr = ip.parse().ok()?;
    let len: u8 = len.parse().ok().filter(|l| *l <= 32)?;
    let mask = u32::MAX.checked_shl(32 - u32::from(len)).unwrap_or(0);
    Some(format!("{}/{len}", Ipv4Addr::from(u32::from(ip) & mask)))
}

fn covers(outer: &(u32, u8), inner: &(u32, u8)) -> bool {
    let mask = u32::MAX.checked_shl(32 - u32::from(outer.1)).unwrap_or(0);
    outer.1 <= inner.1 && inner.0 & mask == outer.0
}

fn disjoint(cidrs: BTreeSet<String>) -> Vec<String> {
    let parsed: Vec<((u32, u8), String)> = cidrs
        .into_iter()
        .filter_map(|c| {
            let (ip, len) = c.split_once('/')?;
            Some((
                (u32::from(ip.parse::<Ipv4Addr>().ok()?), len.parse().ok()?),
                c,
            ))
        })
        .collect();
    parsed
        .iter()
        .filter(|(a, _)| !parsed.iter().any(|(b, _)| b != a && covers(b, a)))
        .map(|(_, c)| c.clone())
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
    fn peers(&self, peers: &Value, own_ns: &str, field: &str) -> Vec<String> {
        if peers.as_array().is_none_or(Vec::is_empty) {
            return vec![String::new()];
        }
        let mut out = Vec::new();
        let mut ips = BTreeSet::new();
        for peer in items(peers) {
            if peer["ipBlock"].is_object() {
                let Some(block) = cidr(s(peer, "/ipBlock/cidr")) else {
                    continue;
                };
                let except = disjoint(
                    items(&peer["ipBlock"]["except"])
                        .filter_map(|e| cidr(e.as_str()?))
                        .collect(),
                );
                let mut m = format!("ip {field} {block} ");
                if !except.is_empty() {
                    m.push_str(&format!("ip {field} != {} ", set(except)));
                }
                out.push(m);
                continue;
            }
            let (by_ns, by_pod) = (&peer["namespaceSelector"], &peer["podSelector"]);
            if by_ns.is_null() && by_pod.is_null() {
                continue;
            }
            ips.extend(
                self.pods
                    .values()
                    .filter(|p| {
                        let ns_ok = if by_ns.is_null() {
                            p.namespace == own_ns
                        } else {
                            self.namespaces
                                .get(&p.namespace)
                                .is_some_and(|l| selects(by_ns, l))
                        };
                        ns_ok && (by_pod.is_null() || selects(by_pod, &p.labels))
                    })
                    .map(|p| p.ip),
            );
        }
        if !ips.is_empty() {
            out.push(format!("ip {field} {} ", set(ips)));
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
        Some(t) => (
            t.iter().any(|x| x == "Ingress"),
            t.iter().any(|x| x == "Egress"),
        ),
        None => (true, policy["spec"]["egress"].is_array()),
    }
}

pub fn compile(
    policies: &BTreeMap<String, Value>,
    namespaces: &BTreeMap<String, Labels>,
    pods: &BTreeMap<String, PodRef>,
    node: &str,
) -> String {
    let world = World { namespaces, pods };
    let mut jumps = String::new();
    let mut chains = String::new();
    let mut count = 0usize;
    for (ingress, rules_key, peer_key, field, own_field) in [
        (true, "ingress", "from", "saddr", "daddr"),
        (false, "egress", "to", "daddr", "saddr"),
    ] {
        for pod in pods.values().filter(|p| p.node == node) {
            let selected: Vec<&Value> = policies
                .values()
                .filter(|p| {
                    let (i, e) = policy_types(p);
                    ns(p) == pod.namespace
                        && if ingress { i } else { e }
                        && selects(&p["spec"]["podSelector"], &pod.labels)
                })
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
            }
            let chain = format!("p{count}");
            count += 1;
            jumps.push_str(&format!("\t\tip {own_field} {} jump {chain}\n", pod.ip));
            chains.push_str(&format!(
                "\tchain {chain} {{\n{}\t\tdrop\n\t}}\n",
                lines.into_iter().collect::<String>()
            ));
        }
    }
    let reset = format!("table inet {TABLE} {{}}\ndelete table inet {TABLE}\n");
    if count == 0 {
        return reset;
    }
    format!(
        "{reset}table inet {TABLE} {{\n\tchain forward {{\n\t\ttype filter hook forward priority filter; policy accept;\n\t\tct state established,related accept\n{jumps}\t}}\n{chains}}}\n"
    )
}

pub fn filter_bridged_traffic(bridge: &str) -> Result<(), String> {
    let path = format!("/sys/class/net/{bridge}/bridge/nf_call_iptables");
    std::fs::write(&path, "1").map_err(|e| {
        format!("--network-policy needs the br_netfilter kernel module (modprobe br_netfilter): {path}: {e}")
    })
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
    }
}

pub async fn run(c: Arc<Client>, node: String, bridge: String) -> Result<(), String> {
    filter_bridged_traffic(&bridge)?;
    let (tx, mut rx) = mpsc::channel(64);
    for (kind, path) in [
        "/apis/networking.k8s.io/v1/networkpolicies",
        "/api/v1/namespaces",
        "/api/v1/pods",
    ]
    .into_iter()
    .enumerate()
    {
        let (itx, mut irx) = mpsc::channel(16);
        tokio::spawn(watcher::run(c.clone(), path.into(), itx));
        let tx = tx.clone();
        tokio::spawn(async move {
            while let Some(m) = irx.recv().await {
                if tx.send((kind, m)).await.is_err() {
                    return;
                }
            }
        });
    }
    let mut policies = BTreeMap::new();
    let mut namespaces = BTreeMap::new();
    let mut pods = BTreeMap::new();
    let mut synced = [false; 3];
    let mut applied = String::new();
    let mut tick = tokio::time::interval(Duration::from_secs(30));
    loop {
        let mut next = tokio::select! {
            m = rx.recv() => match m { Some(m) => Some(m), None => return Ok(()) },
            _ = tick.tick() => {
                applied.clear();
                None
            }
        };
        tokio::time::sleep(Duration::from_millis(100)).await;
        while let Some((kind, msg)) = next {
            synced[kind] |= matches!(msg, Msg::Reset(_));
            match kind {
                0 => apply(&mut policies, msg, |o| Some(o.clone())),
                1 => apply(&mut namespaces, msg, |o| {
                    Some(labels(&o["metadata"]["labels"]))
                }),
                _ => apply(&mut pods, msg, pod_ref),
            }
            next = rx.try_recv().ok();
        }
        if synced != [true; 3] {
            continue;
        }
        let by_name: BTreeMap<String, Labels> = namespaces
            .iter()
            .map(|(k, v): (&String, &Labels)| (k.trim_start_matches('/').to_string(), v.clone()))
            .collect();
        let script = compile(&policies, &by_name, &pods, &node);
        if script != applied {
            if let Err(e) = filter_bridged_traffic(&bridge) {
                eprintln!("krab-agent: {e}");
            }
            match crate::wg::run_cmd("nft", &["-f", "-"], Some(script.as_bytes())).await {
                Ok(_) => applied = script,
                Err(e) => eprintln!("krab-agent: network policy: {e}"),
            }
        }
    }
}

pub async fn teardown() {
    let _ = crate::wg::run_cmd("nft", &["delete", "table", "inet", TABLE], None).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn pod(namespace: &str, app: &str, ip: &str, node: &str) -> (String, PodRef) {
        let o = json!({"metadata": {"namespace": namespace, "name": app, "labels": {"app": app}},
            "spec": {"nodeName": node, "containers": [{"ports": [{"name": "http", "containerPort": 8080}]}]},
            "status": {"podIP": ip, "phase": "Running"}});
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
            compile(&BTreeMap::new(), &n, &p, "me"),
            "table inet krab_np {}\ndelete table inet krab_np\n"
        );
    }

    #[test]
    fn default_deny_isolates_only_local_pods_of_the_namespace() {
        let (n, p) = world();
        let out = compile(&policies(json!({"podSelector": {}})), &n, &p, "me");
        assert!(out.contains("ip daddr 10.42.0.2 jump") && out.contains("ip daddr 10.42.0.3 jump"));
        assert!(!out.contains("10.42.1.2") && !out.contains("ip saddr 10.42.0.2 jump"));
        assert!(!out.contains("return"));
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
        );
        assert!(out.contains("ip saddr 10.42.0.3 jump p0"));
        assert!(out.contains("ip daddr { 10.42.0.2 } return"));
        assert!(!out.contains("ip daddr 10.42.0.3 jump"));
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
        let except = ["10.0.0.0/8", "10.1.0.0/16", "192.168.0.0/24"];
        assert_eq!(
            disjoint(except.iter().map(|c| c.to_string()).collect()),
            ["10.0.0.0/8", "192.168.0.0/24"]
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
        );
        assert!(!out.contains("return"));
    }
}
