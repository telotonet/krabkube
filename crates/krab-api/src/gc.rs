use crate::objects_util::{self, is_docker_bytes};
use crate::registry;
use krab_store::{EventKind, MemStore};
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashSet;
use std::sync::Arc;
use tokio::sync::broadcast::error::{RecvError, TryRecvError};

#[derive(Deserialize, Default)]
#[serde(default)]
struct Owner {
    uid: String,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Meta {
    uid: String,
    #[serde(rename = "ownerReferences")]
    owners: Vec<Owner>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Obj {
    metadata: Meta,
}

pub fn sweep(store: &MemStore) -> usize {
    let mut total = 0;
    loop {
        let snap = store.list("");
        let metas: Vec<(Arc<str>, Meta)> = snap
            .items
            .iter()
            .filter_map(|(k, b)| {
                serde_json::from_slice::<Obj>(b)
                    .ok()
                    .map(|o| (k.clone(), o.metadata))
            })
            .collect();
        drop(snap);
        let uids: HashSet<&str> = metas
            .iter()
            .map(|(_, m)| m.uid.as_str())
            .filter(|u| !u.is_empty())
            .collect();
        let dead: Vec<&Arc<str>> = metas
            .iter()
            .filter(|(_, m)| {
                let owners: Vec<&str> = m
                    .owners
                    .iter()
                    .map(|o| o.uid.as_str())
                    .filter(|u| !u.is_empty())
                    .collect();
                !owners.is_empty() && owners.iter().all(|u| !uids.contains(u))
            })
            .map(|(k, _)| k)
            .collect();
        if dead.is_empty() {
            return total;
        }
        for k in dead {
            if objects_util::delete(store, k).is_some() {
                total += 1;
            }
        }
    }
}

pub fn orphan(store: &MemStore, owner_uid: &str) {
    if owner_uid.is_empty() {
        return;
    }
    for (k, b) in store.list("").items {
        let Ok(o) = serde_json::from_slice::<Obj>(&b) else {
            continue;
        };
        if !o.metadata.owners.iter().any(|r| r.uid == owner_uid) {
            continue;
        }
        objects_util::update(store, &k, |v| {
            if let Some(refs) = v
                .pointer_mut("/metadata/ownerReferences")
                .and_then(Value::as_array_mut)
            {
                refs.retain(|r| r.get("uid").and_then(Value::as_str) != Some(owner_uid));
                if refs.is_empty() {
                    v["metadata"]
                        .as_object_mut()
                        .unwrap()
                        .remove("ownerReferences");
                }
            }
        });
    }
}

pub fn delete_namespace_contents(store: &MemStore, ns: &str) -> usize {
    let mut n = 0;
    for def in registry::namespaced_stored() {
        for (k, b) in store.list(&def.prefix(Some(ns))).items {
            if !is_docker_bytes(&b) && objects_util::delete(store, &k).is_some() {
                n += 1;
            }
        }
    }
    n
}

pub fn namespace_has_user_objects(store: &MemStore, ns: &str) -> bool {
    registry::namespaced_stored()
        .filter(|d| d.plural != "events")
        .any(|d| {
            store
                .list(&d.prefix(Some(ns)))
                .items
                .iter()
                .any(|(_, b)| !is_docker_bytes(b))
        })
}

pub async fn run(store: Arc<MemStore>) {
    let Ok(w) = store.watch("", Some(store.rev())) else {
        return;
    };
    let mut rx = w.rx;
    sweep(&store);
    loop {
        match rx.recv().await {
            Ok(ev) if ev.kind == EventKind::Deleted => {}
            Ok(_) => continue,
            Err(RecvError::Lagged(_)) => {}
            Err(RecvError::Closed) => return,
        }
        sweep(&store);
        while let Ok(_) | Err(TryRecvError::Lagged(_)) = rx.try_recv() {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::objects_util::{create, new_object, store_key};

    #[test]
    fn cascade_chain() {
        let s = MemStore::new(1 << 20, 16);
        let d = new_object("apps/v1", "Deployment", Some("n"), "d", None);
        let rs = new_object("apps/v1", "ReplicaSet", Some("n"), "rs", Some(&d));
        let p = new_object("v1", "Pod", Some("n"), "p", Some(&rs));
        let free = new_object("v1", "Pod", Some("n"), "free", None);
        create(&s, &store_key("deployments", Some("n"), "d"), d);
        create(&s, &store_key("replicasets", Some("n"), "rs"), rs.clone());
        create(&s, &store_key("pods", Some("n"), "p"), p);
        create(&s, &store_key("pods", Some("n"), "free"), free);
        assert_eq!(sweep(&s), 0);
        objects_util::delete(&s, "deployments/n/d");
        assert_eq!(sweep(&s), 2);
        assert!(s.get("pods/n/free").is_some());
        let rs2 = new_object("apps/v1", "ReplicaSet", Some("n"), "rs2", None);
        let p2 = new_object("v1", "Pod", Some("n"), "p2", Some(&rs2));
        create(&s, "replicasets/n/rs2", rs2.clone());
        create(&s, "pods/n/p2", p2);
        orphan(&s, rs2["metadata"]["uid"].as_str().unwrap());
        objects_util::delete(&s, "replicasets/n/rs2");
        assert_eq!(sweep(&s), 0);
        assert!(s.get("pods/n/p2").is_some());
    }
}
