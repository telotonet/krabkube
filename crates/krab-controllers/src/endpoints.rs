use crate::util::{self, map_matches, name, ns, pod_ready, s, terminating, uid};
use krab_store::MemStore;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

const MANAGED: &str = "krab.io/managed-by";

fn resolve_port(pod: &Value, target: &Value, port: i64) -> Option<i64> {
    match target {
        Value::Null => Some(port),
        Value::Number(n) => n.as_i64(),
        Value::String(t) => t.parse().ok().or_else(|| {
            pod["spec"]["containers"].as_array()?.iter().find_map(|c| {
                c["ports"].as_array()?.iter().find_map(|p| {
                    (p["name"].as_str() == Some(t)).then(|| p["containerPort"].as_i64())?
                })
            })
        }),
        _ => None,
    }
}

pub fn subsets(svc: &Value, pods: &[(String, Value)]) -> Value {
    let sel = &svc["spec"]["selector"];
    let publish = svc["spec"]["publishNotReadyAddresses"].as_bool() == Some(true);
    let ports = svc["spec"]["ports"].as_array().cloned().unwrap_or_default();
    type Group = (Vec<Value>, Vec<Value>, Vec<Value>);
    let mut groups: BTreeMap<String, Group> = BTreeMap::new();
    for (_, p) in pods {
        if ns(p) != ns(svc)
            || terminating(p)
            || !map_matches(sel, &p["metadata"]["labels"])
            || matches!(s(p, "/status/phase"), "Succeeded" | "Failed")
        {
            continue;
        }
        let ip = s(p, "/status/podIP");
        if ip.is_empty() {
            continue;
        }
        let resolved: Vec<Value> = ports
            .iter()
            .filter_map(|sp| {
                let port = sp["port"].as_i64()?;
                let target = resolve_port(p, &sp["targetPort"], port)?;
                let mut e =
                    json!({"port": target, "protocol": sp["protocol"].as_str().unwrap_or("TCP")});
                if let Some(n) = sp["name"].as_str().filter(|n| !n.is_empty()) {
                    e["name"] = json!(n);
                }
                Some(e)
            })
            .collect();
        if resolved.is_empty() && !ports.is_empty() {
            continue;
        }
        let mut addr = json!({"ip": ip, "targetRef": {"kind": "Pod", "namespace": ns(p), "name": name(p), "uid": uid(p)}});
        let node = s(p, "/spec/nodeName");
        if !node.is_empty() {
            addr["nodeName"] = json!(node);
        }
        let g = groups
            .entry(serde_json::to_string(&resolved).unwrap_or_default())
            .or_insert_with(|| (Vec::new(), Vec::new(), resolved));
        if publish || pod_ready(p) {
            g.0.push(addr);
        } else {
            g.1.push(addr);
        }
    }
    let out: Vec<Value> = groups
        .into_values()
        .map(|(mut ready, mut not_ready, ports)| {
            ready.sort_by(|a, b| a["ip"].as_str().cmp(&b["ip"].as_str()));
            not_ready.sort_by(|a, b| a["ip"].as_str().cmp(&b["ip"].as_str()));
            let mut sub = json!({"ports": ports});
            if !ready.is_empty() {
                sub["addresses"] = json!(ready);
            }
            if !not_ready.is_empty() {
                sub["notReadyAddresses"] = json!(not_ready);
            }
            sub
        })
        .collect();
    json!(out)
}

pub fn sync_all(store: &MemStore) {
    let pods = util::list(store, "pods/");
    let svcs = util::list(store, "services/");
    let mut live = HashSet::new();
    for (_, svc) in &svcs {
        let sel = &svc["spec"]["selector"];
        if !sel.is_object() || s(svc, "/spec/type") == "ExternalName" {
            continue;
        }
        let key = format!("endpoints/{}/{}", ns(svc), name(svc));
        live.insert(key.clone());
        let subs = subsets(svc, &pods);
        let labels = svc["metadata"]["labels"].clone();
        if store.get(&key).is_none() {
            util::create(
                store,
                &key,
                json!({
                    "apiVersion": "v1",
                    "kind": "Endpoints",
                    "metadata": {"name": name(svc), "namespace": ns(svc), "labels": labels, "annotations": {MANAGED: "endpoints-controller"}},
                    "subsets": subs
                }),
            );
        } else {
            util::update(store, &key, |e| {
                let mut changed = false;
                if e["subsets"] != subs {
                    e["subsets"] = subs.clone();
                    changed = true;
                }
                if !labels.is_null() && e["metadata"]["labels"] != labels {
                    e["metadata"]["labels"] = labels.clone();
                    changed = true;
                }
                if e["metadata"]["annotations"][MANAGED].is_null() {
                    e["metadata"]["annotations"][MANAGED] = json!("endpoints-controller");
                    changed = true;
                }
                changed
            });
        }
    }
    for (key, ep) in util::list(store, "endpoints/") {
        if !live.contains(&key) && ep["metadata"]["annotations"][MANAGED].is_string() {
            util::delete(store, &key);
        }
    }
}

pub async fn run(store: Arc<MemStore>) {
    let st = store.clone();
    util::level_loop(
        &store,
        &["pods/", "services/"],
        Duration::from_secs(10),
        || sync_all(&st),
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::replicaset::tests::mark_ready;

    #[test]
    fn endpoints_follow_readiness() {
        let st = MemStore::new(1 << 22, 256);
        util::create(
            &st,
            "services/default/web",
            json!({"metadata": {"name": "web", "namespace": "default"},
            "spec": {"selector": {"app": "web"}, "ports": [{"name": "http", "port": 80, "targetPort": "http"}]}}),
        );
        for (n, port) in [("a", 8080), ("b", 8080), ("c", 9090)] {
            util::create(
                &st,
                &format!("pods/default/{n}"),
                json!({"metadata": {"name": n, "namespace": "default", "labels": {"app": "web"}},
                "spec": {"containers": [{"name": "c", "ports": [{"name": "http", "containerPort": port}]}]}}),
            );
        }
        util::create(
            &st,
            "pods/default/other",
            json!({"metadata": {"name": "other", "namespace": "default", "labels": {"app": "x"}}, "spec": {}}),
        );
        sync_all(&st);
        assert_eq!(
            util::get(&st, "endpoints/default/web").unwrap()["subsets"],
            json!([])
        );
        mark_ready(&st, "pods/default/a", true);
        mark_ready(&st, "pods/default/b", false);
        mark_ready(&st, "pods/default/c", true);
        util::update(&st, "pods/default/c", |p| {
            p["status"]["podIP"] = json!("10.0.0.3");
            true
        });
        sync_all(&st);
        let ep = util::get(&st, "endpoints/default/web").unwrap();
        let subs = ep["subsets"].as_array().unwrap();
        assert_eq!(subs.len(), 2);
        let s8080 = subs.iter().find(|s| s["ports"][0]["port"] == 8080).unwrap();
        assert_eq!(s8080["addresses"].as_array().unwrap().len(), 1);
        assert_eq!(s8080["notReadyAddresses"][0]["targetRef"]["name"], "b");
        let rv = st.rev();
        sync_all(&st);
        assert_eq!(st.rev(), rv);
        util::delete(&st, "services/default/web");
        sync_all(&st);
        assert!(st.get("endpoints/default/web").is_none());
    }

    #[test]
    fn endpoints_survive_their_terminating_service() {
        let st = MemStore::new(1 << 22, 256);
        util::create(
            &st,
            "services/default/web",
            json!({"metadata": {"name": "web", "namespace": "default"},
            "spec": {"selector": {"app": "web"}, "ports": [{"port": 80, "targetPort": 8080}]}}),
        );
        util::create(
            &st,
            "pods/default/a",
            json!({"metadata": {"name": "a", "namespace": "default", "labels": {"app": "web"}}, "spec": {}}),
        );
        mark_ready(&st, "pods/default/a", true);
        sync_all(&st);
        assert_eq!(
            util::get(&st, "endpoints/default/web").unwrap()["subsets"][0]["addresses"][0]["ip"],
            "10.0.0.1"
        );
        util::update(&st, "services/default/web", |sv| {
            sv["metadata"]["deletionTimestamp"] = json!("2026-12-17T00:00:00Z");
            true
        });
        sync_all(&st);
        assert_eq!(
            util::get(&st, "endpoints/default/web").unwrap()["subsets"][0]["addresses"][0]["ip"],
            "10.0.0.1"
        );
        util::delete(&st, "services/default/web");
        sync_all(&st);
        assert!(st.get("endpoints/default/web").is_none());
    }

    #[test]
    fn an_empty_selector_covers_the_namespace_and_nil_stays_out_of_band() {
        let st = MemStore::new(1 << 22, 256);
        util::create(
            &st,
            "services/default/all",
            json!({"metadata": {"name": "all", "namespace": "default"},
            "spec": {"selector": {}, "ports": [{"port": 80, "targetPort": 8080}]}}),
        );
        util::create(
            &st,
            "services/default/none",
            json!({"metadata": {"name": "none", "namespace": "default"},
            "spec": {"ports": [{"port": 80, "targetPort": 8080}]}}),
        );
        util::create(
            &st,
            "endpoints/default/none",
            json!({"apiVersion": "v1", "kind": "Endpoints",
            "metadata": {"name": "none", "namespace": "default"},
            "subsets": [{"addresses": [{"ip": "10.9.9.9"}], "ports": [{"port": 8080, "protocol": "TCP"}]}]}),
        );
        for (ns_name, n, ip) in [
            ("default", "a", "10.0.0.1"),
            ("default", "b", "10.0.0.2"),
            ("kube-system", "c", "10.0.0.3"),
        ] {
            util::create(
                &st,
                &format!("pods/{ns_name}/{n}"),
                json!({"metadata": {"name": n, "namespace": ns_name, "labels": {"app": "web"}}, "spec": {}}),
            );
            mark_ready(&st, &format!("pods/{ns_name}/{n}"), true);
            util::update(&st, &format!("pods/{ns_name}/{n}"), |p| {
                p["status"]["podIP"] = json!(ip);
                true
            });
        }
        sync_all(&st);
        let ep = util::get(&st, "endpoints/default/all").unwrap();
        let ips: Vec<&str> = ep["subsets"][0]["addresses"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a["ip"].as_str().unwrap())
            .collect();
        assert_eq!(ips, ["10.0.0.1", "10.0.0.2"]);
        assert_eq!(
            util::get(&st, "endpoints/default/none").unwrap()["subsets"][0]["addresses"][0]["ip"],
            "10.9.9.9"
        );
    }
}
