use crate::client::Client;
use krab_controllers::util::{self, name, ns, s, uid};
use krab_store::MemStore;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

fn encode(s: &str) -> String {
    s.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

fn key(pod: &Value) -> String {
    format!("pods/{}/{}", ns(pod), name(pod))
}

pub fn sanitize(pod: &mut Value) {
    if let Some(m) = pod["metadata"].as_object_mut() {
        m.remove("managedFields");
    }
    let mut dropped: HashSet<String> = HashSet::new();
    if let Some(vols) = pod["spec"]["volumes"].as_array_mut() {
        vols.retain(|v| {
            let sa = s(v, "/name").starts_with("kube-api-access-") && v["projected"].is_object();
            if sa {
                dropped.insert(s(v, "/name").to_string());
            }
            !sa
        });
    }
    for field in ["initContainers", "containers", "ephemeralContainers"] {
        for c in pod["spec"][field].as_array_mut().into_iter().flatten() {
            if let Some(m) = c["volumeMounts"].as_array_mut() {
                m.retain(|m| !dropped.contains(s(m, "/name")));
            }
        }
    }
}

pub fn apply(store: &MemStore, mut pod: Value) {
    sanitize(&mut pod);
    let k = key(&pod);
    if let Some(cur) = util::get(store, &k) {
        if uid(&cur) != uid(&pod) {
            util::delete(store, &k);
        } else {
            let (spec, labels, annotations) = (
                pod["spec"].clone(),
                pod["metadata"]["labels"].clone(),
                pod["metadata"]["annotations"].clone(),
            );
            let (dts, dgs) = (
                pod["metadata"]["deletionTimestamp"].clone(),
                pod["metadata"]["deletionGracePeriodSeconds"].clone(),
            );
            util::update(store, &k, |p| {
                let before = (p["spec"].clone(), p["metadata"].clone());
                p["spec"] = spec.clone();
                p["metadata"]["labels"] = labels.clone();
                p["metadata"]["annotations"] = annotations.clone();
                p["metadata"]["deletionTimestamp"] = dts.clone();
                p["metadata"]["deletionGracePeriodSeconds"] = dgs.clone();
                (p["spec"].clone(), p["metadata"].clone()) != before
            });
            return;
        }
    }
    util::create(store, &k, pod);
}

fn remove(store: &MemStore, pod: &Value) {
    let k = key(pod);
    if util::get(store, &k).is_some_and(|p| uid(&p) == uid(pod)) {
        util::delete(store, &k);
    }
}

async fn list_and_watch(c: &Client, store: &MemStore, node: &str) -> Result<(), String> {
    let base = format!(
        "/api/v1/pods?fieldSelector=spec.nodeName%3D{}",
        encode(node)
    );
    let (code, list) = c.get(&base).await.map_err(|e| e.to_string())?;
    if code != 200 {
        return Err(format!("list pods: HTTP {code}"));
    }
    if s(&list, "/kind") != "PodList" {
        return Err("list pods: unexpected response".into());
    }
    let mut rv = s(&list, "/metadata/resourceVersion").to_string();
    let mut seen = HashSet::new();
    for item in list["items"].as_array().cloned().unwrap_or_default() {
        seen.insert(key(&item));
        apply(store, item);
    }
    for (k, p) in util::list(store, "pods/") {
        if !seen.contains(&k)
            && p["metadata"]["annotations"]["krab.io/source"].as_str() != Some("docker")
        {
            util::delete(store, &k);
        }
    }
    loop {
        let path = format!(
            "{base}&watch=1&allowWatchBookmarks=true&timeoutSeconds=300&resourceVersion={rv}"
        );
        let mut w = c.watch(&path).await.map_err(|e| e.to_string())?;
        let opened = tokio::time::Instant::now();
        loop {
            let Some(ev) = w.next().await.map_err(|e| e.to_string())? else {
                if opened.elapsed() < Duration::from_secs(1) {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
                break;
            };
            let obj = ev["object"].clone();
            match s(&ev, "/type") {
                "ADDED" | "MODIFIED" => {
                    rv = s(&obj, "/metadata/resourceVersion").to_string();
                    apply(store, obj);
                }
                "DELETED" => {
                    rv = s(&obj, "/metadata/resourceVersion").to_string();
                    remove(store, &obj);
                }
                "BOOKMARK" => rv = s(&obj, "/metadata/resourceVersion").to_string(),
                "ERROR" => return Err(format!("watch error: {}", s(&obj, "/message"))),
                _ => {}
            }
        }
    }
}

pub async fn run(c: Arc<Client>, store: Arc<MemStore>, node: String) {
    let mut backoff = 1u64;
    loop {
        let started = tokio::time::Instant::now();
        if let Err(e) = list_and_watch(&c, &store, &node).await {
            eprintln!("krab-agent: pod watch: {e}");
        }
        backoff = if started.elapsed() > Duration::from_secs(30) {
            1
        } else {
            (backoff * 2).min(10)
        };
        tokio::time::sleep(Duration::from_secs(backoff)).await;
    }
}

pub fn delete_body(pod_uid: &str) -> Value {
    json!({"gracePeriodSeconds": 0, "preconditions": {"uid": pod_uid}})
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pod(uid: &str, image: &str) -> Value {
        json!({"metadata": {"name": "p", "namespace": "d", "uid": uid, "managedFields": [{}]},
            "spec": {"nodeName": "n",
                "volumes": [{"name": "kube-api-access-x", "projected": {}}, {"name": "data", "emptyDir": {}}],
                "containers": [{"name": "c", "image": image,
                    "volumeMounts": [{"name": "kube-api-access-x", "mountPath": "/a"}, {"name": "data", "mountPath": "/d"}]}]}})
    }

    #[test]
    fn sanitize_drops_projected_token_volume() {
        let mut p = pod("u1", "a");
        sanitize(&mut p);
        assert!(p["metadata"]["managedFields"].is_null());
        assert_eq!(p["spec"]["volumes"].as_array().unwrap().len(), 1);
        assert_eq!(
            p["spec"]["containers"][0]["volumeMounts"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn apply_keeps_local_status_and_replaces_on_new_uid() {
        let st = MemStore::new(1 << 20, 16);
        apply(&st, pod("u1", "a"));
        util::update(&st, "pods/d/p", |p| {
            p["status"]["phase"] = json!("Running");
            true
        });
        apply(&st, pod("u1", "b"));
        let p = util::get(&st, "pods/d/p").unwrap();
        assert_eq!(p["status"]["phase"], "Running");
        assert_eq!(p["spec"]["containers"][0]["image"], "b");
        apply(&st, pod("u2", "a"));
        let p = util::get(&st, "pods/d/p").unwrap();
        assert_eq!(uid(&p), "u2");
        assert!(p["status"]["phase"].is_null());
    }
}
