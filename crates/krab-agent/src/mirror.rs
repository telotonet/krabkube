use crate::client::Client;
use crate::projected::Projector;
use krab_controllers::kubelet::static_pods;
use krab_controllers::util::{self, name, ns, s, uid};
use krab_store::MemStore;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

pub(crate) fn encode(s: &str) -> String {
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
}

pub(crate) fn owns_condition(ty: &str) -> bool {
    matches!(
        ty,
        "PodScheduled" | "Initialized" | "ContainersReady" | "Ready" | "PodResizeInProgress"
    )
}

fn sync_external_conditions(local: &mut Value, observed: &Value) -> bool {
    let gates = observed["spec"]["readinessGates"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|gate| gate["conditionType"].as_str());
    let mut changed = false;
    for ty in std::iter::once("DisruptionTarget").chain(gates.filter(|ty| !owns_condition(ty))) {
        let next = util::condition(observed, ty);
        if util::condition(local, ty) == next {
            continue;
        }
        let conditions = &mut local["status"]["conditions"];
        if !conditions.is_array() {
            *conditions = json!([]);
        }
        let conditions = conditions.as_array_mut().unwrap();
        if let Some(index) = conditions.iter().position(|c| c["type"] == ty) {
            match next {
                Some(condition) => conditions[index] = condition.clone(),
                None => {
                    conditions.remove(index);
                }
            }
        } else if let Some(condition) = next {
            conditions.push(condition.clone());
        }
        changed = true;
    }
    changed
}

fn ephemerals_changed(cur: &Value, next: &Value) -> bool {
    cur["spec"]["ephemeralContainers"] != next["spec"]["ephemeralContainers"]
}

pub async fn admit(store: &MemStore, proj: &Projector, mut pod: Value) {
    if static_pods::is_mirror(&pod) {
        // A mirror Pod is the API-side copy of one of our static Pods.
        return;
    }
    let cur = util::get(store, &key(&pod));
    let known = cur.as_ref().is_some_and(|c| uid(c) == uid(&pod));
    let eph = cur.as_ref().is_some_and(|c| ephemerals_changed(c, &pod));
    if !known {
        proj.prepare(store, &mut pod).await;
    } else if eph {
        proj.prepare_ephemeral(store, &pod).await;
    }
    apply(store, pod);
}

pub fn apply(store: &MemStore, mut pod: Value) {
    sanitize(&mut pod);
    let k = key(&pod);
    if util::get(store, &k).is_some_and(|cur| static_pods::is_static(&cur)) {
        // kubelet rejects API Pods whose namespace and name collide with a
        // static Pod: the manifest owns the key until the file is removed.
        return;
    }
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
            let generation = &pod["metadata"]["generation"];
            util::update(store, &k, |p| {
                if uid(p) != uid(&pod) {
                    return false;
                }
                let before = (p["spec"].clone(), p["metadata"].clone());
                let volumes = p["spec"]["volumes"].clone();
                p["spec"] = spec.clone();
                if !volumes.is_null() {
                    p["spec"]["volumes"] = volumes;
                }
                p["metadata"]["labels"] = labels.clone();
                p["metadata"]["annotations"] = annotations.clone();
                p["metadata"]["deletionTimestamp"] = dts.clone();
                p["metadata"]["deletionGracePeriodSeconds"] = dgs.clone();
                if !generation.is_null() {
                    p["metadata"]["generation"] = generation.clone();
                }
                let conditions_changed = sync_external_conditions(p, &pod);
                conditions_changed || (p["spec"].clone(), p["metadata"].clone()) != before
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

/// A mirror Pod whose manifest is gone is reclaimed as kubelet does: the
/// file is the source of truth, so an API copy without a matching static
/// Pod on this node is deleted. The recheck after a grace covers the race
/// with the first manifest scan; a wrong deletion is recreated by the
/// mirror sync in push.
async fn reclaim_orphan(c: &Client, store: &MemStore, pod: &Value) {
    let claimed = static_pods::mirror_uid(pod);
    let live = |store: &MemStore| {
        util::list(store, "pods/")
            .into_iter()
            .any(|(_, p)| static_pods::is_static(&p) && uid(&p) == claimed)
    };
    if live(store) {
        return;
    }
    tokio::time::sleep(Duration::from_secs(5)).await;
    if live(store) {
        return;
    }
    eprintln!(
        "krab-agent: static mirror {}/{} uid {} has no manifest, reclaiming",
        ns(pod),
        name(pod),
        uid(pod)
    );
    let path = format!("/api/v1/namespaces/{}/pods/{}", ns(pod), name(pod));
    if let Err(e) = c.delete(&path, &delete_body(uid(pod))).await {
        eprintln!("krab-agent: static mirror reclaim: {e}");
    }
}

/// kubelet owns the mirror object: when the API marks a mirror terminating,
/// kubelet deletes the object itself (the Pod keeps running from the
/// manifest) and the mirror is republished later. Without this step a
/// `kubectl delete pod` of a mirror hangs forever: the node is Ready, so the
/// API waits for a kubelet confirmation nobody else gives.
async fn finalize_mirror_removal(c: &Client, pod: &Value) {
    let path = format!("/api/v1/namespaces/{}/pods/{}", ns(pod), name(pod));
    match c.delete(&path, &delete_body(uid(pod))).await {
        Ok((code, _)) if code < 500 && code != 429 => {}
        Ok((code, out)) => eprintln!(
            "krab-agent: static mirror removal {}/{}: HTTP {code} {}",
            ns(pod),
            name(pod),
            s(&out, "/message")
        ),
        Err(e) => eprintln!(
            "krab-agent: static mirror removal {}/{}: {e}",
            ns(pod),
            name(pod)
        ),
    }
}

async fn list_and_watch(
    c: &Client,
    store: &MemStore,
    proj: &Projector,
    node: &str,
    ready: &mut Option<tokio::sync::oneshot::Sender<()>>,
) -> Result<(), String> {
    let base = format!(
        "/api/v1/pods?fieldSelector=spec.nodeName%3D{}",
        encode(node)
    );
    let (items, mut rv) = crate::watcher::list_all(c, &base).await?;
    if rv.is_empty() {
        return Err("list pods: unexpected response".into());
    }
    let mut seen = HashSet::new();
    for item in items {
        seen.insert(key(&item));
        if static_pods::is_mirror(&item) {
            if !item["metadata"]["deletionTimestamp"].is_null() {
                finalize_mirror_removal(c, &item).await;
            } else {
                reclaim_orphan(c, store, &item).await;
            }
            continue;
        }
        admit(store, proj, item).await;
    }
    for (k, p) in util::list(store, "pods/") {
        if !seen.contains(&k)
            && p["metadata"]["annotations"]["krab.io/source"].as_str() != Some("docker")
            && !static_pods::is_static(&p)
        {
            proj.forget(store, &p);
            util::delete(store, &k);
        }
    }
    if let Some(ready) = ready.take() {
        let _ = ready.send(());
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
                    if static_pods::is_mirror(&obj) {
                        if !obj["metadata"]["deletionTimestamp"].is_null() {
                            finalize_mirror_removal(c, &obj).await;
                        } else {
                            reclaim_orphan(c, store, &obj).await;
                        }
                        continue;
                    }
                    admit(store, proj, obj).await;
                }
                "DELETED" => {
                    rv = s(&obj, "/metadata/resourceVersion").to_string();
                    if static_pods::is_mirror(&obj) {
                        continue;
                    }
                    proj.forget(store, &obj);
                    remove(store, &obj);
                }
                "BOOKMARK" => rv = s(&obj, "/metadata/resourceVersion").to_string(),
                "ERROR" => return Err(format!("watch error: {}", s(&obj, "/message"))),
                _ => {}
            }
        }
    }
}

pub async fn run(
    c: Arc<Client>,
    store: Arc<MemStore>,
    proj: Arc<Projector>,
    node: String,
    ready: tokio::sync::oneshot::Sender<()>,
) {
    let mut ready = Some(ready);
    let mut backoff = 1u64;
    loop {
        let started = tokio::time::Instant::now();
        if let Err(e) = list_and_watch(&c, &store, &proj, &node, &mut ready).await {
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
    fn sanitize_strips_managed_fields() {
        let mut p = pod("u1", "a");
        sanitize(&mut p);
        assert!(p["metadata"]["managedFields"].is_null());
    }

    #[test]
    fn mirror_keeps_a_disruption_condition_without_a_readiness_gate() {
        let store = MemStore::new(1 << 20, 16);
        let mut remote = pod("u1", "a");
        let k = key(&remote);
        apply(&store, remote.clone());
        remote["status"]["conditions"] = json!([
            {"type": "DisruptionTarget", "status": "True", "reason": "EvictionByEvictionAPI"}
        ]);
        remote["metadata"]["deletionTimestamp"] = json!("2026-12-06T00:00:00Z");
        apply(&store, remote.clone());
        let local = util::get(&store, &k).unwrap();
        assert!(util::terminating(&local));
        assert_eq!(
            util::condition(&local, "DisruptionTarget"),
            util::condition(&remote, "DisruptionTarget")
        );
    }

    #[tokio::test]
    async fn admit_ignores_mirror_pods() {
        let dir = tempfile::TempDir::new().unwrap();
        let pki = krab_tls::pki::ensure(dir.path(), "agent", &[]).unwrap();
        let kc = format!(
            "apiVersion: v1\nclusters:\n- cluster:\n    certificate-authority-data: {}\n    server: https://127.0.0.1:1\n  name: k\ncontexts:\n- context:\n    cluster: k\n    user: u\n  name: k\ncurrent-context: k\nkind: Config\nusers:\n- name: u\n  user:\n    token: test\n",
            krab_tls::b64::encode_std(pki.ca_cert_pem.as_bytes()),
        );
        std::fs::write(dir.path().join("kc"), kc).unwrap();
        let client = Arc::new(Client::from_kubeconfig(&dir.path().join("kc")).unwrap());
        let proj = Projector::new(client, dir.path().join("proj"));
        let st = MemStore::new(1 << 20, 16);
        let mut m = pod("m1", "a");
        m["metadata"]["annotations"] = json!({"kubernetes.io/config.mirror": "s1"});
        admit(&st, &proj, m).await;
        assert!(
            util::get(&st, "pods/d/p").is_none(),
            "a mirror Pod must never enter the store from the API"
        );
    }

    #[tokio::test]
    async fn finalize_mirror_removal_deletes_the_api_object_by_uid() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let dir = tempfile::TempDir::new().unwrap();
        let pki = krab_tls::pki::ensure(dir.path(), "127.0.0.1", &[]).unwrap();
        let acceptor = krab_tls::tls::acceptor_for(
            &pki.server_cert_pem,
            &pki.server_key_pem,
            &pki.ca_cert_pem,
        )
        .unwrap();
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        let seen: Arc<tokio::sync::Mutex<Vec<u8>>> = Arc::new(tokio::sync::Mutex::new(Vec::new()));
        let sink = seen.clone();
        tokio::spawn(async move {
            let Ok((s, _)) = l.accept().await else { return };
            let Ok(mut s) = acceptor.accept(s).await else {
                return;
            };
            let mut buf = [0u8; 2048];
            loop {
                let Ok(Ok(n)) =
                    tokio::time::timeout(Duration::from_secs(5), s.read(&mut buf)).await
                else {
                    break;
                };
                if n == 0 {
                    break;
                }
                let done = {
                    let mut g = sink.lock().await;
                    g.extend_from_slice(&buf[..n]);
                    String::from_utf8_lossy(&g).contains("m1")
                };
                if done {
                    break;
                }
            }
            let _ = s
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\n{}")
                .await;
        });
        let kc = format!(
            "apiVersion: v1\nclusters:\n- cluster:\n    certificate-authority-data: {}\n    server: https://127.0.0.1:{}\n  name: k\ncontexts:\n- context:\n    cluster: k\n    user: u\n  name: k\ncurrent-context: k\nkind: Config\nusers:\n- name: u\n  user:\n    token: test\n",
            krab_tls::b64::encode_std(pki.ca_cert_pem.as_bytes()),
            port
        );
        std::fs::write(dir.path().join("kc"), kc).unwrap();
        let client = Client::from_kubeconfig(&dir.path().join("kc")).unwrap();
        let m = json!({"metadata": {
            "name": "p", "namespace": "d", "uid": "m1",
            "deletionTimestamp": "2026-12-05T00:00:00Z",
            "annotations": {"kubernetes.io/config.mirror": "s1"}
        }});
        finalize_mirror_removal(&client, &m).await;
        let req = String::from_utf8_lossy(seen.lock().await.as_slice()).into_owned();
        assert!(
            req.starts_with("DELETE /api/v1/namespaces/d/pods/p HTTP/1.1"),
            "{req}"
        );
        assert!(req.contains("\"preconditions\":{\"uid\":\"m1\"}"), "{req}");
    }

    #[test]
    fn apply_leaves_a_static_pod_key_to_the_manifest() {
        let st = MemStore::new(1 << 20, 16);
        apply(&st, pod("u1", "a"));
        util::update(&st, "pods/d/p", |p| {
            p["metadata"]["annotations"]["krab.io/source"] = json!("static");
            p["status"]["phase"] = json!("Running");
            true
        });
        apply(&st, pod("u2", "b"));
        let p = util::get(&st, "pods/d/p").unwrap();
        assert_eq!(uid(&p), "u1");
        assert_eq!(p["status"]["phase"], "Running");
        assert_eq!(p["spec"]["containers"][0]["image"], "a");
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

    #[test]
    fn apply_updates_generation_with_the_new_spec() {
        let st = MemStore::new(1 << 20, 16);
        let mut initial = pod("u1", "a");
        initial["metadata"]["generation"] = json!(1);
        apply(&st, initial.clone());
        util::update(&st, "pods/d/p", |p| {
            p["status"]["observedGeneration"] = json!(1);
            true
        });
        initial["metadata"]["generation"] = json!(2);
        initial["spec"]["containers"][0]["resources"]["requests"] = json!({"cpu": "200m"});
        apply(&st, initial);
        let p = util::get(&st, "pods/d/p").unwrap();
        assert_eq!(p["metadata"]["generation"], 2);
        assert_eq!(
            p["spec"]["containers"][0]["resources"]["requests"]["cpu"],
            "200m"
        );
        assert_eq!(p["status"]["observedGeneration"], 1);
    }

    #[test]
    fn ephemeral_spec_changes_are_detected_without_disturbing_volumes() {
        let st = MemStore::new(1 << 20, 16);
        apply(&st, pod("u1", "a"));
        util::update(&st, "pods/d/p", |p| {
            p["spec"]["volumes"][0] =
                json!({"name": "kube-api-access-x", "configMap": {"name": "krab-proj-u1"}});
            true
        });
        let cur = util::get(&st, "pods/d/p").unwrap();
        let mut remote = pod("u1", "a");
        assert!(!ephemerals_changed(&cur, &remote));
        remote["spec"]["ephemeralContainers"] = json!([{"name": "dbg", "image": "d:1"}]);
        assert!(ephemerals_changed(&cur, &remote));
        apply(&st, remote);
        let p = util::get(&st, "pods/d/p").unwrap();
        assert!(p["spec"]["volumes"][0]["configMap"].is_object());
        assert_eq!(p["spec"]["ephemeralContainers"][0]["name"], "dbg");
    }

    #[test]
    fn apply_syncs_external_gate_and_preserves_local_ready() {
        let gate = "gate.krab.io/ready";
        let st = MemStore::new(1 << 20, 16);
        let mut local = pod("u1", "a");
        local["spec"]["readinessGates"] = json!([{"conditionType": gate}]);
        apply(&st, local);
        util::update(&st, "pods/d/p", |p| {
            p["status"] = json!({"phase": "Running", "conditions": [
                {"type": "Ready", "status": "True"},
                {"type": gate, "status": "True"}]});
            true
        });
        let mut remote = pod("u1", "a");
        remote["spec"]["readinessGates"] = json!([{"conditionType": gate}]);
        remote["status"] = json!({"phase": "Failed", "conditions": [
            {"type": "Ready", "status": "False"},
            {"type": gate, "status": "Unknown"}]});
        apply(&st, remote.clone());
        let p = util::get(&st, "pods/d/p").unwrap();
        assert_eq!(util::condition(&p, gate).unwrap()["status"], "Unknown");
        assert_eq!(util::condition(&p, "Ready").unwrap()["status"], "True");
        assert_eq!(p["status"]["phase"], "Running");
        remote["status"]["conditions"] = json!([{"type": "Ready", "status": "False"}]);
        apply(&st, remote);
        let p = util::get(&st, "pods/d/p").unwrap();
        assert!(util::condition(&p, gate).is_none());
        assert_eq!(util::condition(&p, "Ready").unwrap()["status"], "True");
        assert_eq!(p["status"]["phase"], "Running");
    }
}
