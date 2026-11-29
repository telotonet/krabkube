use crate::util::{
    self, Recorder, controller_kind, controller_uid, created, map_matches, name, now_secs, ns,
    owner_ref, pod_active, pod_available, pod_ready, s, terminating, uid,
};
use krab_store::MemStore;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

const BURST: i64 = 500;

pub fn sync_all(store: &MemStore, rec: &Recorder) {
    let pods = util::list(store, "pods/");
    let rss = util::list(store, "replicasets/");
    let uids: HashSet<&str> = rss.iter().map(|(_, r)| uid(r)).collect();
    for (key, pod) in &pods {
        if controller_kind(pod) == Some("ReplicaSet")
            && controller_uid(pod).is_some_and(|u| !uids.contains(u))
            && !terminating(pod)
        {
            util::delete_pod(store, key);
        }
    }
    for (key, rs) in &rss {
        if !terminating(rs) {
            sync_one(store, rec, key, rs, &pods);
        }
    }
}

fn delete_rank(p: &Value) -> (u8, u8, u8, i64) {
    let unscheduled = s(p, "/spec/nodeName").is_empty();
    let phase = match s(p, "/status/phase") {
        "Pending" | "" => 0,
        "Unknown" => 1,
        _ => 2,
    };
    (
        if unscheduled { 0 } else { 1 },
        phase,
        if pod_ready(p) { 1 } else { 0 },
        -created(p),
    )
}

pub fn new_pod(owner: &Value, kind: &str, api: &str, template: &Value, pod_name: &str) -> Value {
    let mut meta = template["metadata"].clone();
    if !meta.is_object() {
        meta = json!({});
    }
    meta["name"] = json!(pod_name);
    meta["namespace"] = json!(ns(owner));
    meta["generateName"] = json!(format!("{}-", name(owner)));
    meta["ownerReferences"] = json!([owner_ref(api, kind, owner)]);
    if let Some(m) = meta.as_object_mut() {
        m.remove("uid");
        m.remove("resourceVersion");
        m.remove("creationTimestamp");
    }
    let mut spec = template["spec"].clone();
    if spec["restartPolicy"].is_null() {
        spec["restartPolicy"] = json!("Always");
    }
    json!({"apiVersion": "v1", "kind": "Pod", "metadata": meta, "spec": spec, "status": {"phase": "Pending"}})
}

fn sync_one(store: &MemStore, rec: &Recorder, key: &str, rs: &Value, pods: &[(String, Value)]) {
    let namespace = ns(rs);
    let rs_uid = uid(rs);
    let want = rs["spec"]["replicas"].as_i64().unwrap_or(1).max(0);
    let mut active: Vec<(String, Value)> = pods
        .iter()
        .filter(|(_, p)| ns(p) == namespace && controller_uid(p) == Some(rs_uid) && pod_active(p))
        .cloned()
        .collect();
    let diff = want - active.len() as i64;
    if diff > 0 {
        let template = &rs["spec"]["template"];
        for _ in 0..diff.min(BURST) {
            let pname = loop {
                let n = format!("{}-{}", name(rs), util::rand_suffix(5));
                if store.get(&format!("pods/{namespace}/{n}")).is_none() {
                    break n;
                }
            };
            let pod = new_pod(rs, "ReplicaSet", "apps/v1", template, &pname);
            if let Some(p) = util::create(store, &format!("pods/{namespace}/{pname}"), pod) {
                rec.event(
                    store,
                    rs,
                    "SuccessfulCreate",
                    &format!("Created pod: {pname}"),
                    false,
                );
                active.push((format!("pods/{namespace}/{pname}"), p));
            }
        }
    } else if diff < 0 {
        active.sort_by_key(|(_, p)| delete_rank(p));
        let victims: Vec<(String, Value)> = active.drain(..(-diff) as usize).collect();
        for (k, p) in victims {
            util::delete_pod(store, &k);
            rec.event(
                store,
                rs,
                "SuccessfulDelete",
                &format!("Deleted pod: {}", name(&p)),
                false,
            );
        }
    }
    let now = now_secs();
    let min_ready = rs["spec"]["minReadySeconds"].as_i64().unwrap_or(0);
    let tpl_labels = &rs["spec"]["template"]["metadata"]["labels"];
    let status = json!({
        "replicas": active.len(),
        "fullyLabeledReplicas": active.iter().filter(|(_, p)| map_matches(tpl_labels, &p["metadata"]["labels"])).count(),
        "readyReplicas": active.iter().filter(|(_, p)| pod_ready(p)).count(),
        "availableReplicas": active.iter().filter(|(_, p)| pod_available(p, min_ready, now)).count(),
        "observedGeneration": rs["metadata"]["generation"].as_i64().unwrap_or(1),
    });
    util::update(store, key, |r| {
        if uid(r) != rs_uid {
            return false;
        }
        let mut changed = false;
        for (k, v) in status.as_object().unwrap() {
            if &r["status"][k] != v {
                r["status"][k] = v.clone();
                changed = true;
            }
        }
        changed
    });
}

pub async fn run(store: Arc<MemStore>, rec: Arc<Recorder>) {
    let st = store.clone();
    util::level_loop(
        &store,
        &["pods/", "replicasets/"],
        Duration::from_secs(5),
        || sync_all(&st, &rec),
    )
    .await
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub fn mark_ready(st: &MemStore, key: &str, ready: bool) {
        util::update(st, key, |p| {
            p["spec"]["nodeName"] = json!("n1");
            p["status"]["phase"] = json!("Running");
            p["status"]["podIP"] = json!("10.0.0.1");
            util::set_condition(p, "Ready", ready, "", "")
        });
    }

    pub fn owned(st: &MemStore, owner_uid: &str) -> Vec<(String, Value)> {
        util::list(st, "pods/")
            .into_iter()
            .filter(|(_, p)| controller_uid(p) == Some(owner_uid) && pod_active(p))
            .collect()
    }

    fn rs(replicas: i64) -> Value {
        json!({
            "apiVersion": "apps/v1", "kind": "ReplicaSet",
            "metadata": {"name": "web", "namespace": "default"},
            "spec": {"replicas": replicas, "selector": {"matchLabels": {"app": "web"}},
                "template": {"metadata": {"labels": {"app": "web"}}, "spec": {"containers": [{"name": "c", "image": "nginx"}]}}}
        })
    }

    #[test]
    fn scale_up_down_and_status() {
        let st = MemStore::new(1 << 22, 256);
        let rec = Recorder::default();
        let r = util::create(&st, "replicasets/default/web", rs(3)).unwrap();
        let ruid = uid(&r).to_string();
        sync_all(&st, &rec);
        let pods = owned(&st, &ruid);
        assert_eq!(pods.len(), 3);
        assert!(
            pods.iter()
                .all(|(_, p)| name(p).starts_with("web-") && name(p).len() == 9)
        );
        assert_eq!(pods[0].1["metadata"]["labels"]["app"], "web");
        sync_all(&st, &rec);
        assert_eq!(owned(&st, &ruid).len(), 3);
        mark_ready(&st, &pods[0].0, true);
        mark_ready(&st, &pods[1].0, true);
        sync_all(&st, &rec);
        let r = util::get(&st, "replicasets/default/web").unwrap();
        assert_eq!(r["status"]["replicas"], 3);
        assert_eq!(r["status"]["readyReplicas"], 2);
        assert_eq!(r["status"]["availableReplicas"], 2);
        assert_eq!(r["status"]["fullyLabeledReplicas"], 3);
        util::update(&st, "replicasets/default/web", |r| {
            r["spec"]["replicas"] = json!(1);
            true
        });
        sync_all(&st, &rec);
        let left = owned(&st, &ruid);
        assert_eq!(left.len(), 1);
        assert!(pod_ready(&left[0].1));
        let terminating_pods = util::list(&st, "pods/")
            .into_iter()
            .filter(|(_, p)| terminating(p))
            .count();
        assert_eq!(terminating_pods, 1);
        assert_eq!(util::list(&st, "pods/").len(), 2);
    }

    #[test]
    fn orphans_are_collected() {
        let st = MemStore::new(1 << 22, 256);
        let rec = Recorder::default();
        util::create(&st, "replicasets/default/web", rs(2));
        sync_all(&st, &rec);
        util::delete(&st, "replicasets/default/web");
        sync_all(&st, &rec);
        assert!(util::list(&st, "pods/").is_empty());
    }
}
