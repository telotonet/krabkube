use crate::util::{self, now_micro, now_rfc, now_secs, parse_rfc3339, s};
use krab_runtime::Runtime;
use krab_store::MemStore;
use serde_json::{Value, json};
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

pub fn update_node(store: &MemStore, node: &str, ready: bool) {
    let key = format!("nodes/{node}");
    let now = now_rfc();
    let st = if ready { "True" } else { "False" };
    let res = util::update(store, &key, |n| {
        if !n["status"]["conditions"].is_array() {
            n["status"]["conditions"] = json!([]);
        }
        let conds = n["status"]["conditions"].as_array_mut().unwrap();
        match conds.iter_mut().find(|c| c["type"] == "Ready") {
            None => {
                conds.push(ready_cond(ready, &now));
                true
            }
            Some(c) => {
                let fresh = parse_rfc3339(s(c, "/lastHeartbeatTime"))
                    .is_some_and(|t| now_secs() - t < HEARTBEAT);
                if c["status"] == st && fresh {
                    return false;
                }
                let since = if c["status"] == st {
                    c["lastTransitionTime"].clone()
                } else {
                    json!(now)
                };
                *c = ready_cond(ready, &now);
                c["lastTransitionTime"] = since;
                true
            }
        }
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
                "status": {"conditions": [ready_cond(ready, &now)]}
            }),
        );
    }
}

pub async fn run<R: Runtime>(store: Arc<MemStore>, rt: Arc<R>, node: String) {
    let mut tick = tokio::time::interval(Duration::from_secs(10));
    loop {
        tick.tick().await;
        let ready = tokio::time::timeout(Duration::from_secs(8), rt.list())
            .await
            .is_ok_and(|r| r.is_ok());
        update_node(&store, &node, ready);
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
        update_node(&st, "n1", true);
        let rv = st.rev();
        update_node(&st, "n1", true);
        assert_eq!(st.rev(), rv);
        update_node(&st, "n1", false);
        let n = util::get(&st, "nodes/n1").unwrap();
        assert_eq!(util::condition(&n, "Ready").unwrap()["status"], "False");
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
