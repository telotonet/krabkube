use crate::util::{self, now_micro, now_rfc, now_secs, parse_rfc3339, s};
use krab_runtime::Runtime;
use krab_store::MemStore;
use serde_json::{Value, json};
use std::net::{SocketAddr, UdpSocket};
use std::sync::Arc;
use std::time::Duration;

pub const LEASE_NS: &str = "kube-node-lease";
const HEARTBEAT: i64 = 40;

pub fn renew_lease(store: &MemStore, node: &str) {
    let key = format!("leases/{LEASE_NS}/{node}");
    let renew = now_micro();
    if util::update(store, &key, |l| {
        l["spec"]["renewTime"] = json!(renew);
        l["spec"]["holderIdentity"] = json!(node);
        true
    })
    .is_some()
    {
        return;
    }
    let mut lease = json!({
        "apiVersion": "coordination.k8s.io/v1",
        "kind": "Lease",
        "metadata": {"name": node, "namespace": LEASE_NS},
        "spec": {"holderIdentity": node, "leaseDurationSeconds": 40, "renewTime": renew}
    });
    if let Some(n) = util::get(store, &format!("nodes/{node}")) {
        lease["metadata"]["ownerReferences"] =
            json!([{"apiVersion": "v1", "kind": "Node", "name": node, "uid": util::uid(&n)}]);
    }
    util::create(store, &key, lease);
}

fn ready_cond(ready: bool, now: &str) -> Value {
    json!({
        "type": "Ready",
        "status": if ready { "True" } else { "False" },
        "lastHeartbeatTime": now,
        "lastTransitionTime": now,
        "reason": if ready { "KubeletReady" } else { "KubeletNotReady" },
        "message": if ready { "krab is posting ready status" } else { "container runtime is unreachable" }
    })
}

fn outbound_ip(probe: &str) -> Option<String> {
    let probe = probe.parse::<SocketAddr>().ok()?;
    let sock = UdpSocket::bind(if probe.is_ipv6() {
        "[::]:0"
    } else {
        "0.0.0.0:0"
    })
    .ok()?;
    sock.connect(probe).ok()?;
    match sock.local_addr().ok()? {
        SocketAddr::V4(a) if !a.ip().is_loopback() => Some(a.ip().to_string()),
        SocketAddr::V6(a) if !a.ip().is_loopback() => Some(a.ip().to_string()),
        _ => None,
    }
}

fn host_ips() -> Vec<String> {
    ["8.8.8.8:80", "[2001:4860:4860::8888]:80"]
        .iter()
        .filter_map(|p| outbound_ip(p))
        .collect()
}

pub fn update_node(store: &MemStore, node: &str, ready: bool, ips: &[String]) {
    let key = format!("nodes/{node}");
    let now = now_rfc();
    let st = if ready { "True" } else { "False" };
    let addrs = json!(
        ips.iter()
            .map(|ip| json!({"type": "InternalIP", "address": ip}))
            .collect::<Vec<_>>()
    );
    let res = util::update(store, &key, |n| {
        let mut changed = false;
        if !ips.is_empty()
            && n["status"]["addresses"]
                .as_array()
                .is_none_or(|a| a.is_empty())
        {
            n["status"]["addresses"] = addrs.clone();
            changed = true;
        }
        if !n["status"]["conditions"].is_array() {
            n["status"]["conditions"] = json!([]);
        }
        let conds = n["status"]["conditions"].as_array_mut().unwrap();
        match conds.iter_mut().find(|c| c["type"] == "Ready") {
            None => {
                conds.push(ready_cond(ready, &now));
                changed = true;
            }
            Some(c) => {
                let fresh = parse_rfc3339(s(c, "/lastHeartbeatTime"))
                    .is_some_and(|t| now_secs() - t < HEARTBEAT);
                if c["status"] != st || !fresh {
                    let since = if c["status"] == st {
                        c["lastTransitionTime"].clone()
                    } else {
                        json!(now)
                    };
                    *c = ready_cond(ready, &now);
                    c["lastTransitionTime"] = since;
                    changed = true;
                }
            }
        }
        changed
    });
    if res.is_none() && store.get(&key).is_none() {
        util::create(
            store,
            &key,
            json!({
                "apiVersion": "v1",
                "kind": "Node",
                "metadata": {"name": node, "labels": {"kubernetes.io/hostname": node, "kubernetes.io/os": "linux"}},
                "spec": {},
                "status": {"addresses": addrs, "conditions": [ready_cond(ready, &now)]}
            }),
        );
    }
}

pub async fn run<R: Runtime>(store: Arc<MemStore>, rt: Arc<R>, node: String) {
    let ips = host_ips();
    let mut tick = tokio::time::interval(Duration::from_secs(10));
    loop {
        tick.tick().await;
        let ready = tokio::time::timeout(Duration::from_secs(8), rt.list())
            .await
            .is_ok_and(|r| r.is_ok());
        update_node(&store, &node, ready, &ips);
        renew_lease(&store, &node);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lease_and_node() {
        let st = MemStore::new(1 << 20, 16);
        renew_lease(&st, "n1");
        let l1 = util::get(&st, "leases/kube-node-lease/n1").unwrap();
        renew_lease(&st, "n1");
        let l2 = util::get(&st, "leases/kube-node-lease/n1").unwrap();
        assert_eq!(l1["metadata"]["uid"], l2["metadata"]["uid"]);
        update_node(&st, "n1", true, &[]);
        let rv = st.rev();
        update_node(&st, "n1", true, &[]);
        assert_eq!(st.rev(), rv);
        update_node(&st, "n1", false, &[]);
        let n = util::get(&st, "nodes/n1").unwrap();
        assert_eq!(util::condition(&n, "Ready").unwrap()["status"], "False");
    }

    #[test]
    fn addresses_are_published_once_and_never_replaced() {
        let st = MemStore::new(1 << 20, 16);
        let ips = ["10.0.0.5".to_string(), "fd00::5".to_string()];
        update_node(&st, "n1", true, &ips);
        let n = util::get(&st, "nodes/n1").unwrap();
        assert_eq!(
            n["status"]["addresses"],
            json!([
                {"type": "InternalIP", "address": "10.0.0.5"},
                {"type": "InternalIP", "address": "fd00::5"}
            ])
        );
        let rv = st.rev();
        update_node(&st, "n1", true, &ips);
        assert_eq!(st.rev(), rv);
        util::create(
            &st,
            "nodes/n2",
            json!({"apiVersion": "v1", "kind": "Node", "metadata": {"name": "n2"},
                   "status": {"addresses": [{"type": "InternalIP", "address": "1.2.3.4"}]}}),
        );
        update_node(&st, "n2", true, &ips);
        let n = util::get(&st, "nodes/n2").unwrap();
        assert_eq!(n["status"]["addresses"][0]["address"], "1.2.3.4");
        util::create(
            &st,
            "nodes/n3",
            json!({"apiVersion": "v1", "kind": "Node", "metadata": {"name": "n3"},
                   "status": {"conditions": [ready_cond(true, "2026-01-01T00:00:00Z")]}}),
        );
        update_node(&st, "n3", true, &ips);
        let n = util::get(&st, "nodes/n3").unwrap();
        assert_eq!(n["status"]["addresses"], addrs_of(&ips));
    }

    fn addrs_of(ips: &[String]) -> Value {
        json!(
            ips.iter()
                .map(|ip| json!({"type": "InternalIP", "address": ip}))
                .collect::<Vec<_>>()
        )
    }

    #[tokio::test(start_paused = true)]
    async fn hung_list_marks_node_not_ready_and_recovery_flips_it_back() {
        use crate::fake::Fake;
        use tokio::sync::Semaphore;
        let store = MemStore::new(1 << 20, 16);
        let rt = Arc::new(Fake::default());
        rt.set_list_gate(Some(Arc::new(Semaphore::new(0))));
        tokio::spawn(run(store.clone(), rt.clone(), "n1".into()));
        let ready = |want: &str| {
            util::get(&store, "nodes/n1")
                .is_some_and(|n| util::condition(&n, "Ready").is_some_and(|c| c["status"] == want))
        };
        for _ in 0..400 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            if ready("False") {
                break;
            }
        }
        assert!(
            ready("False"),
            "a hung list() never marked the node NotReady"
        );
        rt.set_list_gate(None);
        for _ in 0..800 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            if ready("True") {
                return;
            }
        }
        panic!("the heartbeat loop stayed frozen after the runtime answered again");
    }
}
