use crate::util::{
    self, Recorder, controller_kind, controller_uid, created, int_or_percent, name, ns, owner_ref,
    s, set_condition, template_hash, terminating, uid,
};
use krab_store::MemStore;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

const REV: &str = "deployment.kubernetes.io/revision";
const HASH: &str = "pod-template-hash";

struct Rs {
    key: String,
    uid: String,
    name: String,
    revision: i64,
    spec: i64,
    replicas: i64,
    ready: i64,
    available: i64,
    hash: String,
    created: i64,
}

impl Rs {
    fn from(key: &str, v: &Value) -> Self {
        let n = |p: &str| v.pointer(p).and_then(Value::as_i64).unwrap_or(0);
        Rs {
            key: key.to_string(),
            uid: uid(v).to_string(),
            name: name(v).to_string(),
            revision: v["metadata"]["annotations"][REV]
                .as_str()
                .and_then(|r| r.parse().ok())
                .unwrap_or(0),
            spec: v["spec"]["replicas"].as_i64().unwrap_or(1),
            replicas: n("/status/replicas"),
            ready: n("/status/readyReplicas"),
            available: n("/status/availableReplicas"),
            hash: s(v, "/metadata/labels/pod-template-hash").to_string(),
            created: created(v),
        }
    }
}

pub fn sync_all(store: &MemStore, rec: &Recorder) {
    let deps = util::list(store, "deployments/");
    let rss = util::list(store, "replicasets/");
    let uids: HashSet<&str> = deps.iter().map(|(_, d)| uid(d)).collect();
    for (key, rs) in &rss {
        if controller_kind(rs) == Some("Deployment")
            && controller_uid(rs).is_some_and(|u| !uids.contains(u))
        {
            util::delete(store, key);
        }
    }
    for (key, d) in &deps {
        if !terminating(d) {
            sync_one(store, rec, key, d, &rss);
        }
    }
}

fn scale(store: &MemStore, rec: &Recorder, d: &Value, rs: &mut Rs, to: i64, max_total: i64) {
    if rs.spec == to {
        return;
    }
    let want = d["spec"]["replicas"].as_i64().unwrap_or(1);
    let ok = util::update(store, &rs.key, |r| {
        r["spec"]["replicas"] = json!(to);
        r["metadata"]["annotations"]["deployment.kubernetes.io/desired-replicas"] =
            json!(want.to_string());
        r["metadata"]["annotations"]["deployment.kubernetes.io/max-replicas"] =
            json!(max_total.to_string());
        true
    });
    if ok.is_some() {
        let dir = if to > rs.spec { "up" } else { "down" };
        let msg = format!(
            "Scaled {dir} replica set {} from {} to {to}",
            rs.name, rs.spec
        );
        rec.event(store, d, "ScalingReplicaSet", &msg, false);
        rs.spec = to;
    }
}

fn sync_one(store: &MemStore, rec: &Recorder, key: &str, d: &Value, rss: &[(String, Value)]) {
    let namespace = ns(d);
    let d_uid = uid(d);
    let replicas = d["spec"]["replicas"].as_i64().unwrap_or(1).max(0);
    let template = &d["spec"]["template"];
    let hash = template_hash(template);
    let strategy = &d["spec"]["strategy"];
    let recreate = s(strategy, "/type") == "Recreate";
    let mut surge = int_or_percent(
        &strategy["rollingUpdate"]["maxSurge"],
        replicas,
        true,
        "25%",
    );
    let mut unavail = int_or_percent(
        &strategy["rollingUpdate"]["maxUnavailable"],
        replicas,
        false,
        "25%",
    );
    if recreate {
        surge = 0;
        unavail = replicas;
    } else if surge == 0 && unavail == 0 {
        unavail = 1;
    }
    let max_total = replicas + surge;
    let mut owned: Vec<Rs> = rss
        .iter()
        .filter(|(_, r)| ns(r) == namespace && controller_uid(r) == Some(d_uid))
        .map(|(k, r)| Rs::from(k, r))
        .collect();
    let max_rev = owned.iter().map(|r| r.revision).max().unwrap_or(0);
    let paused = d["spec"]["paused"].as_bool() == Some(true);
    let mut new_idx = owned.iter().position(|r| r.hash == hash);
    if new_idx.is_none() && !paused {
        let olds_spec: i64 = owned.iter().map(|r| r.spec).sum();
        let olds_live: i64 = owned.iter().map(|r| r.spec.max(r.replicas)).sum();
        let init = if recreate {
            if olds_live == 0 { replicas } else { 0 }
        } else if owned.is_empty() {
            replicas
        } else {
            (max_total - olds_spec).clamp(0, replicas)
        };
        let rs_name = format!("{}-{hash}", name(d));
        let mut tpl = template.clone();
        if !tpl.is_object() {
            tpl = json!({});
        }
        util::fix_object(&mut tpl, "/metadata");
        util::fix_object(&mut tpl, "/metadata/labels");
        tpl["metadata"]["labels"][HASH] = json!(hash);
        let mut sel = d["spec"]["selector"].clone();
        if !sel.is_object() {
            sel = json!({});
        }
        util::fix_object(&mut sel, "/matchLabels");
        sel["matchLabels"][HASH] = json!(hash);
        let labels = tpl["metadata"]["labels"].clone();
        let rs = json!({
            "apiVersion": "apps/v1",
            "kind": "ReplicaSet",
            "metadata": {
                "name": rs_name,
                "namespace": namespace,
                "labels": labels,
                "annotations": {
                    REV: (max_rev + 1).to_string(),
                    "deployment.kubernetes.io/desired-replicas": replicas.to_string(),
                    "deployment.kubernetes.io/max-replicas": max_total.to_string()
                },
                "ownerReferences": [owner_ref("apps/v1", "Deployment", d)]
            },
            "spec": {
                "replicas": init,
                "minReadySeconds": d["spec"]["minReadySeconds"].as_i64().unwrap_or(0),
                "selector": sel,
                "template": tpl
            }
        });
        let rs_key = format!("replicasets/{namespace}/{rs_name}");
        if let Some(created) = util::create(store, &rs_key, rs) {
            rec.event(
                store,
                d,
                "ScalingReplicaSet",
                &format!("Scaled up replica set {rs_name} to {init}"),
                false,
            );
            owned.push(Rs::from(&rs_key, &created));
            new_idx = Some(owned.len() - 1);
        }
    }
    if let Some(i) = new_idx
        && owned[i].revision < max_rev
        && !paused
    {
        let r = max_rev + 1;
        if util::update(store, &owned[i].key, |v| {
            v["metadata"]["annotations"][REV] = json!(r.to_string());
            true
        })
        .is_some()
        {
            owned[i].revision = r;
        }
    }
    if let (Some(ni), false) = (new_idx, paused) {
        let mut new = owned.remove(ni);
        let mut olds = owned;
        olds.sort_by_key(|r| (r.revision, r.created));
        if recreate {
            for o in olds.iter_mut() {
                scale(store, rec, d, o, 0, max_total);
            }
            let old_uids: HashSet<&str> = olds.iter().map(|o| o.uid.as_str()).collect();
            let old_pods = util::list(store, &format!("pods/{namespace}/"))
                .iter()
                .any(|(_, p)| controller_uid(p).is_some_and(|u| old_uids.contains(u)));
            if !old_pods && olds.iter().all(|o| o.replicas == 0) {
                scale(store, rec, d, &mut new, replicas, max_total);
            }
        } else {
            if new.spec > replicas {
                scale(store, rec, d, &mut new, replicas, max_total);
            } else if new.spec < replicas {
                let total: i64 = olds.iter().map(|r| r.spec).sum::<i64>() + new.spec;
                let up = (replicas - new.spec).min(max_total - total);
                if up > 0 {
                    let to = new.spec + up;
                    scale(store, rec, d, &mut new, to, max_total);
                }
            }
            let min_avail = replicas - unavail;
            let total: i64 = olds.iter().map(|r| r.spec).sum::<i64>() + new.spec;
            let new_unavail = (new.spec - new.available).max(0);
            let mut cleanup = total - min_avail - new_unavail;
            for o in olds.iter_mut() {
                if cleanup <= 0 {
                    break;
                }
                let unhealthy = (o.spec - o.available).max(0).min(cleanup);
                if unhealthy > 0 {
                    let to = o.spec - unhealthy;
                    scale(store, rec, d, o, to, max_total);
                    cleanup -= unhealthy;
                }
            }
            let all_avail: i64 =
                olds.iter().map(|r| r.available.min(r.spec)).sum::<i64>() + new.available;
            let mut down = all_avail - min_avail;
            for o in olds.iter_mut() {
                if down <= 0 {
                    break;
                }
                let take = o.spec.min(down);
                if take > 0 {
                    let to = o.spec - take;
                    scale(store, rec, d, o, to, max_total);
                    down -= take;
                }
            }
        }
        let limit = d["spec"]["revisionHistoryLimit"]
            .as_i64()
            .unwrap_or(10)
            .max(0) as usize;
        let dead: Vec<&Rs> = olds
            .iter()
            .filter(|o| o.spec == 0 && o.replicas == 0)
            .collect();
        if dead.len() > limit {
            for o in &dead[..dead.len() - limit] {
                util::delete(store, &o.key);
            }
        }
        olds.push(new);
        owned = olds;
        new_idx = Some(owned.len() - 1);
    }
    let sum = |f: fn(&Rs) -> i64| owned.iter().map(f).sum::<i64>();
    let (total, ready, available) = (sum(|r| r.replicas), sum(|r| r.ready), sum(|r| r.available));
    let new = new_idx.map(|i| &owned[i]);
    let updated = new.map(|r| r.replicas).unwrap_or(0);
    let new_name = new.map(|r| r.name.clone()).unwrap_or_default();
    let complete =
        new.is_some_and(|n| n.replicas == replicas && n.available >= replicas) && total == updated;
    let revision = new.map(|r| r.revision).unwrap_or(max_rev);
    let generation = d["metadata"]["generation"].as_i64().unwrap_or(1);
    let d_uid = d_uid.to_string();
    util::update(store, key, |v| {
        if uid(v) != d_uid {
            return false;
        }
        let mut changed = false;
        let mut set = |v: &mut Value, k: &str, val: Value| {
            if v["status"][k] != val {
                v["status"][k] = val;
                changed = true;
            }
        };
        set(v, "replicas", json!(total));
        set(v, "updatedReplicas", json!(updated));
        set(v, "readyReplicas", json!(ready));
        set(v, "availableReplicas", json!(available));
        set(
            v,
            "unavailableReplicas",
            json!((replicas - available).max(0)),
        );
        set(v, "observedGeneration", json!(generation));
        if revision > 0 && v["metadata"]["annotations"][REV].as_str() != Some(&revision.to_string())
        {
            v["metadata"]["annotations"][REV] = json!(revision.to_string());
            changed = true;
        }
        let avail_ok = available >= replicas - unavail;
        let (reason, msg) = if avail_ok {
            (
                "MinimumReplicasAvailable",
                "Deployment has minimum availability.",
            )
        } else {
            (
                "MinimumReplicasUnavailable",
                "Deployment does not have minimum availability.",
            )
        };
        changed |= set_condition(v, "Available", avail_ok, reason, msg);
        let (reason, msg) = if paused {
            ("DeploymentPaused", "Deployment is paused".to_string())
        } else if complete {
            (
                "NewReplicaSetAvailable",
                format!("ReplicaSet \"{new_name}\" has successfully progressed."),
            )
        } else {
            (
                "ReplicaSetUpdated",
                format!("ReplicaSet \"{new_name}\" is progressing."),
            )
        };
        let prog = !paused && !complete;
        changed |= set_condition(v, "Progressing", prog, reason, &msg);
        changed
    });
}

pub async fn run(store: Arc<MemStore>, rec: Arc<Recorder>) {
    let st = store.clone();
    util::level_loop(
        &store,
        &["deployments/", "replicasets/"],
        Duration::from_secs(5),
        || sync_all(&st, &rec),
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::replicaset::{self, tests::mark_ready, tests::owned};

    fn dep(image: &str) -> Value {
        json!({
            "apiVersion": "apps/v1", "kind": "Deployment",
            "metadata": {"name": "web", "namespace": "default"},
            "spec": {"replicas": 4, "selector": {"matchLabels": {"app": "web"}},
                "strategy": {"type": "RollingUpdate", "rollingUpdate": {"maxSurge": 1, "maxUnavailable": 0}},
                "template": {"metadata": {"labels": {"app": "web"}}, "spec": {"containers": [{"name": "c", "image": image}]}}}
        })
    }

    fn rs_list(st: &MemStore) -> Vec<Value> {
        let mut v: Vec<Value> = util::list(st, "replicasets/")
            .into_iter()
            .map(|(_, r)| r)
            .collect();
        v.sort_by_key(|r| {
            r["metadata"]["annotations"][REV]
                .as_str()
                .unwrap_or("")
                .to_string()
        });
        v
    }

    fn step(st: &MemStore, rec: &Recorder) {
        for _ in 0..3 {
            sync_all(st, rec);
            replicaset::sync_all(st, rec);
        }
        for (k, p) in util::list(st, "pods/") {
            if util::terminating(&p) {
                util::delete(st, &k);
            }
        }
        for r in rs_list(st) {
            for (k, p) in owned(st, uid(&r)) {
                if !util::pod_ready(&p) {
                    mark_ready(st, &k, true);
                }
            }
        }
        replicaset::sync_all(st, rec);
        sync_all(st, rec);
    }

    fn specs(st: &MemStore) -> Vec<i64> {
        rs_list(st)
            .iter()
            .map(|r| r["spec"]["replicas"].as_i64().unwrap())
            .collect()
    }

    #[test]
    fn rolling_update_respects_surge() {
        let st = MemStore::new(1 << 24, 1024);
        let rec = Recorder::default();
        util::create(&st, "deployments/default/web", dep("nginx:1"));
        step(&st, &rec);
        let d = util::get(&st, "deployments/default/web").unwrap();
        assert_eq!(d["status"]["availableReplicas"], 4);
        assert_eq!(d["metadata"]["annotations"][REV], "1");
        let prog = util::condition(&d, "Progressing").unwrap();
        assert_eq!(prog["status"], "False");
        assert_eq!(prog["reason"], "NewReplicaSetAvailable");
        assert!(
            rs_list(&st)[0]["metadata"]["labels"][HASH]
                .as_str()
                .unwrap()
                .len()
                > 3
        );
        util::update(&st, "deployments/default/web", |d| {
            d["spec"]["template"]["spec"]["containers"][0]["image"] = json!("nginx:2");
            true
        });
        sync_all(&st, &rec);
        assert_eq!(specs(&st), vec![4, 1]);
        let d = util::get(&st, "deployments/default/web").unwrap();
        let prog = util::condition(&d, "Progressing").unwrap();
        assert_eq!(prog["status"], "True");
        assert_eq!(prog["reason"], "ReplicaSetUpdated");
        let mut seen_max = 0;
        for _ in 0..20 {
            step(&st, &rec);
            let total: i64 = specs(&st).iter().sum();
            seen_max = seen_max.max(total);
            if specs(&st) == vec![0, 4] {
                break;
            }
        }
        assert_eq!(specs(&st), vec![0, 4]);
        assert!(seen_max <= 5);
        step(&st, &rec);
        let d = util::get(&st, "deployments/default/web").unwrap();
        assert_eq!(d["metadata"]["annotations"][REV], "2");
        assert_eq!(d["status"]["updatedReplicas"], 4);
        assert_eq!(d["status"]["observedGeneration"], 2);
        let prog = util::condition(&d, "Progressing").unwrap();
        assert_eq!(prog["status"], "False");
        assert_eq!(prog["reason"], "NewReplicaSetAvailable");
        assert_eq!(util::condition(&d, "Available").unwrap()["status"], "True");
    }

    #[test]
    fn recreate_and_history_limit() {
        let st = MemStore::new(1 << 24, 1024);
        let rec = Recorder::default();
        let mut d = dep("a:1");
        d["spec"]["strategy"] = json!({"type": "Recreate"});
        d["spec"]["revisionHistoryLimit"] = json!(1);
        util::create(&st, "deployments/default/web", d);
        step(&st, &rec);
        for img in ["a:2", "a:3"] {
            util::update(&st, "deployments/default/web", |d| {
                d["spec"]["template"]["spec"]["containers"][0]["image"] = json!(img);
                true
            });
            sync_all(&st, &rec);
            let sp = specs(&st);
            assert_eq!(*sp.last().unwrap(), 0);
            for _ in 0..4 {
                step(&st, &rec);
            }
        }
        assert_eq!(specs(&st), vec![0, 4]);
    }

    #[test]
    fn deleting_deployment_collects_replicasets() {
        let st = MemStore::new(1 << 24, 1024);
        let rec = Recorder::default();
        util::create(&st, "deployments/default/web", dep("a:1"));
        step(&st, &rec);
        util::delete(&st, "deployments/default/web");
        sync_all(&st, &rec);
        replicaset::sync_all(&st, &rec);
        assert!(util::list(&st, "replicasets/").is_empty());
        assert!(
            util::list(&st, "pods/")
                .iter()
                .all(|(_, p)| util::terminating(p))
        );
    }
}
