use crate::client::Client;
use crate::mirror::{delete_body, encode, owns_condition};
use krab_controllers::kubelet::static_pods;
use krab_controllers::util::{self, name, ns, s, uid};
use krab_store::{EventKind, MemStore};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::broadcast::error::RecvError;

const MERGE: &str = "application/strategic-merge-patch+json";
const FLUSH: Duration = Duration::from_millis(300);
const ENSURE_EVERY: u32 = 50;
const BACKOFF_CAP: Duration = Duration::from_secs(30);

/// A queued pod deletion with its own retry schedule. A resync or a Lagged
/// retention can enqueue hundreds of orphans at once; without per-entry
/// escalation they all retried every FLUSH tick into a degraded API.
struct Queued {
    pod: Value,
    due: Instant,
    attempts: u32,
}

/// Exponential schedule for one retrying entity: 0.3 s, 0.6 s, 1.2 s ... up
/// to 30 s. The jitter derived from the seed keeps a bulk enqueue from
/// aligning all retries onto the same tick without making the schedule
/// unrepeatable in tests.
fn backoff_delay(attempts: u32, seed: &str) -> Duration {
    let base = FLUSH.as_millis() as u64 * (1u64 << attempts.saturating_sub(1).min(7));
    let capped = base.min(BACKOFF_CAP.as_millis() as u64);
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    seed.hash(&mut hasher);
    let spread = hasher.finish() % 25 * capped / 100;
    Duration::from_millis(capped + spread)
}

fn queue_deleted(deleted: &mut Vec<Queued>, pod: Value) {
    let (namespace, pod_name, pod_uid) = (ns(&pod), name(&pod), uid(&pod));
    if deleted
        .iter()
        .any(|e| ns(&e.pod) == namespace && name(&e.pod) == pod_name && uid(&e.pod) == pod_uid)
    {
        return;
    }
    deleted.push(Queued {
        pod,
        due: Instant::now(),
        attempts: 0,
    });
}

fn owned_status(pod: &Value) -> Value {
    let mut status = pod["status"].clone();
    if let Some(conditions) = status.get_mut("conditions").and_then(Value::as_array_mut) {
        conditions.retain(|c| c["type"].as_str().is_some_and(owns_condition));
        if !conditions.is_empty()
            && !conditions
                .iter()
                .any(|c| c["type"].as_str() == Some("PodResizeInProgress"))
        {
            conditions.push(json!({"type": "PodResizeInProgress", "$patch": "delete"}));
        }
        if conditions.is_empty() {
            status.as_object_mut().unwrap().remove("conditions");
        } else {
            for c in conditions
                .iter_mut()
                .filter(|c| matches!(c["type"].as_str(), Some("Ready" | "ContainersReady")))
            {
                let object = c.as_object_mut().unwrap();
                object.entry("reason").or_insert(Value::Null);
                object.entry("message").or_insert(Value::Null);
            }
        }
    }
    status
}

fn status_patch(pre_uid: &str, status: &Value) -> Value {
    let mut status = status.clone();
    if let Some(ips) = status.get_mut("podIPs").and_then(Value::as_array_mut) {
        ips.insert(0, json!({"$patch": "replace"}));
    }
    json!({"metadata": {"uid": pre_uid}, "status": status})
}

fn unknown_terminated() -> Value {
    json!({
        "reason": "ContainerStatusUnknown",
        "message": "The container could not be located when the pod was terminated",
        "exitCode": 137,
    })
}

fn ever_started(entry: &Value) -> bool {
    entry["lastState"]["terminated"].is_object() || entry["state"]["waiting"].is_null()
}

fn pod_initialized(pod: &Value) -> bool {
    if pod["spec"]["initContainers"]
        .as_array()
        .is_none_or(|a| a.is_empty())
    {
        return true;
    }
    if pod["status"]["containerStatuses"]
        .as_array()
        .is_some_and(|a| a.iter().any(ever_started))
    {
        return true;
    }
    match pod["status"]["initContainerStatuses"].as_array() {
        Some(a) if !a.is_empty() => {
            let last = &a[a.len() - 1];
            if pod["spec"]["initContainers"][a.len() - 1]["restartPolicy"] == "Always" {
                return last["state"]["running"].is_object()
                    && last["started"].as_bool() == Some(true);
            }
            let exited = |e: &Value| e["exitCode"].as_i64() == Some(0);
            exited(&last["lastState"]["terminated"]) || exited(&last["state"]["terminated"])
        }
        _ => false,
    }
}

fn initialized_prefix(entries: &[Value]) -> usize {
    for i in (0..entries.len()).rev() {
        if entries[i]["state"]["waiting"].is_null()
            || entries[i]["lastState"]["terminated"].is_object()
        {
            return i + 1;
        }
    }
    usize::from(!entries.is_empty())
}

fn terminated_statuses(entries: &[Value], prefix: usize) -> Value {
    let mut array = vec![json!({"$patch": "replace"})];
    array.extend(entries.iter().enumerate().map(|(i, entry)| {
        if i >= prefix || entry["state"]["terminated"].is_object() {
            return entry.clone();
        }
        let mut out = entry.clone();
        let object = out.as_object_mut().unwrap();
        object.insert(
            "state".to_string(),
            json!({"terminated": unknown_terminated()}),
        );
        object.insert("ready".to_string(), json!(false));
        object.insert("started".to_string(), json!(false));
        out
    }));
    Value::Array(array)
}

fn terminal_eviction(pod: &Value) -> Option<Value> {
    if !util::terminating(pod)
        || matches!(s(pod, "/status/phase"), "Failed" | "Succeeded")
        || !util::condition(pod, "DisruptionTarget").is_some_and(|c| c["status"] == "True")
    {
        return None;
    }
    let mut finished = pod.clone();
    let readiness: Vec<&Value> = ["Ready", "ContainersReady"]
        .iter()
        .filter_map(|ty| util::condition(pod, ty))
        .collect();
    finished["status"] = json!({"phase": "Failed", "conditions": readiness});
    for ty in ["Ready", "ContainersReady"] {
        util::set_condition(&mut finished, ty, false, "PodFailed", "");
    }
    let status = finished["status"].as_object_mut().unwrap();
    if let Some(entries) = pod["status"]["initContainerStatuses"].as_array() {
        status.insert(
            "initContainerStatuses".to_string(),
            terminated_statuses(entries, initialized_prefix(entries)),
        );
    }
    if let Some(entries) = pod["status"]["containerStatuses"].as_array()
        && pod_initialized(pod)
    {
        status.insert(
            "containerStatuses".to_string(),
            terminated_statuses(entries, entries.len()),
        );
    }
    Some(finished)
}

async fn push_pod(
    c: &Client,
    pod: &Value,
    pre_uid: &str,
    mirror: bool,
    last: &mut HashMap<String, (Value, String, String)>,
) -> bool {
    let status = owned_status(pod);
    if (s(&status, "/phase").is_empty() && status.get("conditions").is_none())
        || last
            .get(uid(pod))
            .is_some_and(|l| l.0 == status && l.2 == pre_uid)
    {
        return true;
    }
    let path = format!("/api/v1/namespaces/{}/pods/{}/status", ns(pod), name(pod));
    match c.patch(&path, MERGE, &status_patch(pre_uid, &status)).await {
        Ok((200, _)) => {
            last.insert(
                uid(pod).to_string(),
                (
                    status,
                    format!("{}/{}", ns(pod), name(pod)),
                    pre_uid.to_string(),
                ),
            );
            true
        }
        Ok((404, _)) if !mirror => {
            last.insert(
                uid(pod).to_string(),
                (
                    status,
                    format!("{}/{}", ns(pod), name(pod)),
                    pre_uid.to_string(),
                ),
            );
            true
        }
        Ok((404, _)) => {
            // the mirror was deleted under us: recreate before the next patch
            last.remove(uid(pod));
            false
        }
        Ok((code, out)) => {
            eprintln!(
                "krab-agent: pod status {}/{}: HTTP {code} {}",
                ns(pod),
                name(pod),
                s(&out, "/message")
            );
            code < 500
                && code != 400
                && code != 403
                && code != 409
                && code != 415
                && code != 422
                && code != 429
        }
        Err(e) => {
            eprintln!("krab-agent: pod status {}/{}: {e}", ns(pod), name(pod));
            false
        }
    }
}

async fn push_event(
    c: &Client,
    key: &str,
    ev: &Value,
    node: &str,
    posted: &mut HashSet<String>,
) -> bool {
    let namespace = ns(ev);
    let event_name = name(ev);
    let path = format!("/api/v1/namespaces/{namespace}/events");
    if posted.contains(key) {
        let item = format!("{path}/{event_name}");
        let body = json!({"count": ev["count"], "lastTimestamp": ev["lastTimestamp"]});
        match c.patch(&item, "application/merge-patch+json", &body).await {
            Ok((200, _)) => return true,
            Ok((404, _)) => {
                posted.remove(key);
            }
            _ => return false,
        }
    }
    let mut body = ev.clone();
    if let Some(m) = body["metadata"].as_object_mut() {
        m.remove("uid");
        m.remove("resourceVersion");
    }
    body["source"]["host"] = json!(node);
    match c.post(&path, &body).await {
        Ok((code @ (200 | 201 | 409), _)) => {
            posted.insert(key.to_string());
            code != 409
        }
        Ok((code, out)) => {
            eprintln!("krab-agent: event: HTTP {code} {}", s(&out, "/message"));
            code < 500 && code != 429 && code != 403
        }
        Err(_) => false,
    }
}

/// The node ownerReference a mirror carries: one entry, controller set.
fn node_owner(node: &str, node_uid: &str) -> Value {
    json!([{"apiVersion": "v1", "kind": "Node", "name": node, "uid": node_uid, "controller": true}])
}

/// The API-side copy of a static Pod, as kubelet publishes it: the manifest
/// spec, the node as owner and the kubernetes.io/config annotations. Internal
/// krab.io state stays out of the API object.
fn mirror_body(pod: &Value, node: &str, node_uid: &str) -> Value {
    let mut meta = serde_json::Map::new();
    meta.insert("name".into(), pod["metadata"]["name"].clone());
    meta.insert("namespace".into(), pod["metadata"]["namespace"].clone());
    if pod["metadata"]["labels"].is_object() {
        meta.insert("labels".into(), pod["metadata"]["labels"].clone());
    }
    let mut annotations = serde_json::Map::new();
    if let Some(a) = pod["metadata"]["annotations"].as_object() {
        for (k, v) in a {
            if !k.starts_with("krab.io/") {
                annotations.insert(k.clone(), v.clone());
            }
        }
    }
    annotations.insert("kubernetes.io/config.source".into(), json!("file"));
    annotations.insert("kubernetes.io/config.mirror".into(), json!(uid(pod)));
    if !static_pods::static_hash(pod).is_empty() {
        annotations.insert(
            "kubernetes.io/config.hash".into(),
            json!(static_pods::static_hash(pod)),
        );
    }
    meta.insert("annotations".into(), Value::Object(annotations));
    meta.insert("ownerReferences".into(), node_owner(node, node_uid));
    json!({
        "apiVersion": "v1",
        "kind": "Pod",
        "metadata": Value::Object(meta),
        "spec": pod["spec"].clone(),
    })
}

/// True when an adopted mirror's manifest-owned metadata drifted from the
/// manifest: the labels or the manifest's own annotations. The
/// `kubernetes.io/config.*` trio stays out — the source and mirror uid are
/// adoption invariants, and the published hash may still be the raw-byte one
/// an older agent issued (ADR 0029). kubelet folds such an edit into the
/// config hash and restarts the Pod; krab keeps the containers and
/// republishes the API copy at the current metadata instead.
fn mirror_metadata_stale(api: &Value, pod: &Value) -> bool {
    let object = |v: &Value| match v {
        Value::Object(map) => map.clone(),
        _ => serde_json::Map::new(),
    };
    if object(&api["metadata"]["labels"]) != object(&pod["metadata"]["labels"]) {
        return true;
    }
    let mut published = object(&api["metadata"]["annotations"]);
    for key in [
        "kubernetes.io/config.source",
        "kubernetes.io/config.mirror",
        "kubernetes.io/config.hash",
    ] {
        published.remove(key);
    }
    let wanted = object(&pod["metadata"]["annotations"])
        .into_iter()
        .filter(|(key, _)| !key.starts_with("krab.io/"))
        .collect::<serde_json::Map<String, Value>>();
    published != wanted
}

/// Match the API Pods of this node against the live static Pods: mirrors of
/// our own manifests at the current content hash are adopted by store key,
/// everything else wearing the mirror annotation or taking a manifest's name
/// is reclaimed, as kubelet does when an API Pod collides with a static Pod.
/// A mirror published under the raw-byte hash an older agent computed for the
/// same file content is adopted too, until a spec edit recreates it.
/// A mirror at a stale hash is not adopted here: ensure_mirror recreates it.
fn classify_mirrors(
    live: &BTreeMap<String, Value>,
    items: &[Value],
    node: &str,
) -> (HashMap<String, Value>, Vec<Value>) {
    let mut owns: HashMap<String, Value> = HashMap::new();
    let mut doomed: Vec<Value> = Vec::new();
    for it in items {
        if s(it, "/spec/nodeName") != node {
            continue;
        }
        let key = format!("pods/{}/{}", ns(it), name(it));
        let claimed = static_pods::mirror_uid(it);
        if claimed.is_empty() {
            if live.contains_key(&key) {
                doomed.push(it.clone());
            }
            continue;
        }
        match live.get(&key).filter(|p| uid(p) == claimed) {
            Some(p) if static_pods::hash_matches(p, s(it, static_pods::MIRROR_HASH_PTR)) => {
                owns.insert(key, it.clone());
            }
            _ => doomed.push(it.clone()),
        }
    }
    (owns, doomed)
}

async fn post_mirror(c: &Client, collection: &str, body: &Value) -> Result<Option<String>, String> {
    match c.post(collection, body).await {
        Ok((200 | 201, out)) => Ok(Some(uid(&out).to_string())),
        Ok((409, _)) => Ok(None),
        Ok((code, out)) => Err(format!(
            "mirror create: HTTP {code} {}",
            s(&out, "/message")
        )),
        Err(e) => Err(format!("mirror create: {e}")),
    }
}

fn waiting_for_finalizers(pod: &Value) -> bool {
    util::terminating(pod)
        && pod["metadata"]["deletionGracePeriodSeconds"].as_u64() == Some(0)
        && pod["metadata"]["finalizers"]
            .as_array()
            .is_some_and(|finalizers| !finalizers.is_empty())
}

async fn ensure_mirror(
    c: &Client,
    pod: &Value,
    node: &str,
    node_uid: &str,
    logged: &mut HashMap<String, String>,
) -> Result<Option<String>, String> {
    let collection = format!("/api/v1/namespaces/{}/pods", ns(pod));
    let item = format!("{collection}/{}", name(pod));
    let body = mirror_body(pod, node, node_uid);
    if let Some(api_uid) = post_mirror(c, &collection, &body).await? {
        return Ok(Some(api_uid));
    }
    let (code, cur) = match c.get(&item).await {
        Ok(v) => v,
        Err(e) => {
            return Err(format!(
                "static mirror lookup {}/{}: {e}",
                ns(pod),
                name(pod)
            ));
        }
    };
    if code == 404 {
        return post_mirror(c, &collection, &body).await;
    }
    if code != 200 {
        return Err(format!(
            "static mirror lookup {}/{}: HTTP {code}",
            ns(pod),
            name(pod)
        ));
    }
    if static_pods::mirror_uid(&cur) == uid(pod)
        && s(&cur, "/spec/nodeName") == node
        && static_pods::hash_matches(pod, s(&cur, static_pods::MIRROR_HASH_PTR))
    {
        return Ok(Some(uid(&cur).to_string()));
    }
    if waiting_for_finalizers(&cur) {
        return Ok(None);
    }
    let reclaim = format!(
        "static Pod {}/{}: API pod uid {} does not mirror this manifest, reclaiming",
        ns(pod),
        name(pod),
        uid(&cur)
    );
    let key = format!("pods/{}/{}", ns(pod), name(pod));
    if logged
        .insert(key, reclaim.clone())
        .map(|m| m != reclaim)
        .unwrap_or(true)
    {
        eprintln!("krab-agent: {reclaim}");
    }
    match c.delete(&item, &delete_body(uid(&cur))).await {
        Ok((code, _)) if code < 500 && code != 429 => {}
        _ => {
            return Err(format!(
                "static mirror reclaim {}/{}: failed",
                ns(pod),
                name(pod)
            ));
        }
    }
    post_mirror(c, &collection, &body).await
}

/// Reports a mirror failure once per key: the message is kept until it
/// changes or the mirror succeeds, so a permanent refusal (a 403 on kubeadm,
/// where the node credential cannot patch Pods outside their status
/// subresource) never spams the log, while a fresh or recovered failure
/// still surfaces. A repair is retried every sync round regardless.
fn note_report(logged: &mut HashMap<String, String>, key: &str, msg: String) {
    if logged
        .insert(key.to_string(), msg.clone())
        .map(|m| m != msg)
        .unwrap_or(true)
    {
        eprintln!("krab-agent: static mirror sync: {msg}");
    }
}

/// Bring the API in sync with the manifest directory: adopt our mirrors,
/// create the missing ones, reclaim mirrors orphaned by a removed file,
/// Pods whose manifest changed identity or metadata and API Pods wearing a
/// manifest's name. Also flushes deletions queued before the mirror uid was
/// known.
/// Returns true when a mirror is still blocked by a conflicting API object:
/// the caller retries on the next tick instead of waiting for the periodic
/// ensure, so a recreate never leaves the Pod without a mirror for a resync
/// window.
#[allow(clippy::too_many_arguments)]
async fn sync_mirrors(
    c: &Client,
    store: &MemStore,
    node: &str,
    mirrors: &mut HashMap<String, (String, String)>,
    deleted: &mut Vec<Queued>,
    pending_del: &mut Vec<(String, String, String)>,
    logged: &mut HashMap<String, String>,
    mirror_repairs: &mut HashMap<String, String>,
) -> bool {
    let live: BTreeMap<String, Value> = util::list(store, "pods/")
        .into_iter()
        .filter(|(_, p)| static_pods::is_static(p))
        .collect();
    for (ns_, name_, claimed) in std::mem::take(pending_del) {
        let item = format!("/api/v1/namespaces/{ns_}/pods/{name_}");
        match c.get(&item).await {
            Ok((200, cur)) if static_pods::mirror_uid(&cur) == claimed => queue_deleted(
                deleted,
                json!({"metadata": {"uid": uid(&cur), "namespace": ns_, "name": name_}}),
            ),
            Ok((code, _)) if code == 404 || (code < 500 && code != 429) => {}
            _ => pending_del.push((ns_, name_, claimed)),
        }
    }
    let node_uid = util::get(store, &format!("nodes/{node}"))
        .as_ref()
        .map(uid)
        .unwrap_or_default()
        .to_string();
    if live.is_empty() && mirrors.is_empty() {
        return false;
    }
    if node_uid.is_empty() {
        return false;
    }
    let base = format!(
        "/api/v1/pods?fieldSelector=spec.nodeName%3D{}",
        encode(node)
    );
    let (items, _) = match crate::watcher::list_all(c, &base).await {
        Ok(v) => v,
        Err(e) => {
            eprintln!("krab-agent: static mirror sync: {e}");
            return false;
        }
    };
    let (owns, doomed) = classify_mirrors(&live, &items, node);
    let mut conflict = false;
    for it in doomed
        .into_iter()
        .filter(|pod| !waiting_for_finalizers(pod))
    {
        eprintln!(
            "krab-agent: static mirror sync: reclaiming API pod {}/{} uid {}",
            ns(&it),
            name(&it),
            uid(&it)
        );
        queue_deleted(
            deleted,
            json!({"metadata": {"uid": uid(&it), "namespace": ns(&it), "name": name(&it)}}),
        );
    }
    for (key, pod) in &live {
        match owns.get(key) {
            Some(api) => {
                if util::controller_uid(api) != Some(node_uid.as_str()) {
                    let item = format!("/api/v1/namespaces/{}/pods/{}", ns(api), name(api));
                    let body =
                        json!({"metadata": {"ownerReferences": node_owner(node, &node_uid)}});
                    match c.patch(&item, "application/merge-patch+json", &body).await {
                        Ok((200, _)) => {
                            eprintln!(
                                "krab-agent: static mirror {key}: the owner node object was recreated, repointing it to uid {node_uid}"
                            );
                            mirror_repairs.remove(key);
                        }
                        Ok((code, _)) => note_report(
                            mirror_repairs,
                            key,
                            format!(
                                "repointing the owner of {key} to node uid {node_uid} got HTTP {code}"
                            ),
                        ),
                        Err(e) => note_report(
                            mirror_repairs,
                            key,
                            format!("repointing the owner of {key} to node uid {node_uid}: {e}"),
                        ),
                    }
                } else {
                    mirror_repairs.remove(key);
                }
                if !util::terminating(api) && mirror_metadata_stale(api, pod) {
                    let collection = format!("/api/v1/namespaces/{}/pods", ns(api));
                    let item = format!("{collection}/{}", name(api));
                    let body = mirror_body(pod, node, &node_uid);
                    let republished = match c.delete(&item, &delete_body(uid(api))).await {
                        Ok((code, _)) if code < 500 && code != 429 => {
                            post_mirror(c, &collection, &body).await.ok().flatten()
                        }
                        _ => None,
                    };
                    match republished {
                        Some(api_uid) => {
                            eprintln!(
                                "krab-agent: static mirror {key}: the manifest metadata changed, the API copy was republished"
                            );
                            mirror_repairs.remove(key);
                            mirrors.insert(key.clone(), (uid(pod).to_string(), api_uid));
                            logged.remove(key);
                            continue;
                        }
                        None => {
                            note_report(
                                mirror_repairs,
                                key,
                                format!(
                                    "republishing {key} after a manifest metadata edit is blocked"
                                ),
                            );
                            conflict = true;
                        }
                    }
                }
                let api_uid = uid(api).to_string();
                mirrors.insert(key.clone(), (uid(pod).to_string(), api_uid));
                logged.remove(key);
            }
            None => match ensure_mirror(c, pod, node, &node_uid, logged).await {
                Ok(Some(api_uid)) => {
                    mirrors.insert(key.clone(), (uid(pod).to_string(), api_uid));
                    logged.remove(key);
                    mirror_repairs.remove(key);
                }
                Ok(None) => conflict = true,
                Err(msg) => note_report(logged, key, msg),
            },
        }
    }
    mirrors.retain(|k, (u, _)| live.get(k).is_some_and(|p| uid(p) == u));
    conflict
}

fn recover_deletions(
    store: &MemStore,
    last: &mut HashMap<String, (Value, String, String)>,
    deleted: &mut Vec<Queued>,
) {
    let live: HashSet<String> = util::list(store, "pods/")
        .iter()
        .map(|(_, p)| uid(p).to_string())
        .collect();
    last.retain(|local_uid, (_, key, api_uid)| {
        if live.contains(local_uid) {
            return true;
        }
        if let Some((namespace, pod_name)) = key.split_once('/') {
            queue_deleted(
                deleted,
                json!({"metadata": {"uid": api_uid, "namespace": namespace, "name": pod_name}}),
            );
        }
        false
    });
}

pub async fn run(c: Arc<Client>, store: Arc<MemStore>, node: String, statics: bool) {
    let mut rx = util::subscribe(&store);
    let mut dirty: HashSet<String> = HashSet::new();
    let mut deleted: Vec<Queued> = Vec::new();
    let mut last: HashMap<String, (Value, String, String)> = HashMap::new();
    let mut posted: HashSet<String> = HashSet::new();
    let mut retry: HashSet<String> = HashSet::new();
    let mut mirrors: HashMap<String, (String, String)> = HashMap::new();
    let mut pending_del: Vec<(String, String, String)> = Vec::new();
    let mut logged: HashMap<String, String> = HashMap::new();
    let mut mirror_repairs: HashMap<String, String> = HashMap::new();
    let mut sync_now = statics;
    let mut conflict_attempts = 0u32;
    let mut conflict_due: Option<Instant> = None;
    let mut ticks = 0u32;
    let mut tick = tokio::time::interval(FLUSH);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            ev = rx.recv() => match ev {
                Ok(e) => {
                    if e.key.starts_with("pods/") || e.key.starts_with("events/") {
                        match e.kind {
                            EventKind::Deleted if e.key.starts_with("pods/") => {
                                if let Some(p) = util::parse(&e.obj) {
                                    last.remove(uid(&p));
                                    if static_pods::is_static(&p) {
                                        match mirrors.remove(&*e.key) {
                                            Some((_, api_uid)) => queue_deleted(
                                                &mut deleted,
                                                json!({
                                                    "metadata": {"uid": api_uid, "namespace": ns(&p), "name": name(&p)}
                                                }),
                                            ),
                                            None => pending_del.push((
                                                ns(&p).to_string(),
                                                name(&p).to_string(),
                                                uid(&p).to_string(),
                                            )),
                                        }
                                        sync_now = true;
                                    } else {
                                        queue_deleted(&mut deleted, p);
                                    }
                                }
                                dirty.remove(&*e.key);
                            }
                            EventKind::Deleted => {
                                posted.remove(&*e.key);
                            }
                            _ => {
                                dirty.insert(e.key.to_string());
                            }
                        }
                    }
                }
                Err(RecvError::Lagged(_)) => {
                    posted.retain(|key| store.get(key).is_some());
                    for p in ["pods/", "events/"] {
                        dirty.extend(store.list(p).items.into_iter().map(|(k, _)| k.to_string()));
                    }
                    recover_deletions(&store, &mut last, &mut deleted);
                    sync_now = statics;
                }
                Err(RecvError::Closed) => return,
            },
            _ = tick.tick() => {
                ticks = ticks.wrapping_add(1);
                if ticks.is_multiple_of(20) {
                    dirty.extend(retry.drain());
                }
                let keys: Vec<String> = dirty.drain().collect();
                for k in keys {
                    let Some(obj) = util::get(&store, &k) else { continue };
                    if k.starts_with("pods/") && static_pods::is_static(&obj) {
                        // status rides the mirror Pod once sync_mirrors knows its uid
                        let known = mirrors
                            .get(&k)
                            .filter(|(su, _)| *su == uid(&obj))
                            .map(|(_, api)| api.clone());
                        match known {
                            Some(api_uid) => {
                                if !push_pod(&c, &obj, &api_uid, true, &mut last).await {
                                    mirrors.remove(&k);
                                    sync_now = true;
                                }
                            }
                            None => {
                                mirrors.remove(&k);
                                // a manifest whose last mirror create failed waits
                                // for the periodic ensure instead of hammering the API
                                if !logged.contains_key(&k) {
                                    sync_now = true;
                                }
                            }
                        }
                        continue;
                    }
                    let ok = if k.starts_with("pods/") {
                        push_pod(&c, &obj, uid(&obj), false, &mut last).await
                    } else {
                        push_event(&c, &k, &obj, &node, &mut posted).await
                    };
                    if !ok {
                        retry.insert(k);
                    }
                }
                let mut due = Vec::new();
                let now = Instant::now();
                for entry in std::mem::take(&mut deleted) {
                    if entry.due > now {
                        deleted.push(entry);
                    } else {
                        due.push(entry);
                    }
                }
                for mut entry in due {
                    let mut p = entry.pod;
                    if let Some(terminal) = terminal_eviction(&p) {
                        if !push_pod(&c, &terminal, uid(&p), false, &mut last).await {
                            let seed = name(&p).to_string();
                            entry.pod = p;
                            entry.attempts += 1;
                            entry.due = Instant::now() + backoff_delay(entry.attempts, &seed);
                            deleted.push(entry);
                            continue;
                        }
                        last.remove(uid(&p));
                        p = terminal;
                    }
                    let path = format!("/api/v1/namespaces/{}/pods/{}", ns(&p), name(&p));
                    match c.delete(&path, &delete_body(uid(&p))).await {
                        Ok((code, _)) if code < 500 && code != 429 => {}
                        _ => {
                            let seed = name(&p).to_string();
                            entry.pod = p;
                            entry.attempts += 1;
                            entry.due = Instant::now() + backoff_delay(entry.attempts, &seed);
                            deleted.push(entry);
                        }
                    }
                }
                if statics
                    && (sync_now
                        || conflict_due.is_some_and(|due| due <= Instant::now())
                        || ticks.is_multiple_of(ENSURE_EVERY))
                {
                    sync_now = false;
                    conflict_due = None;
                    if sync_mirrors(
                        &c,
                        &store,
                        &node,
                        &mut mirrors,
                        &mut deleted,
                        &mut pending_del,
                        &mut logged,
                        &mut mirror_repairs,
                    )
                    .await
                    {
                        // a live conflict retries, but escalating: a permanent
                        // one must not hammer the API every FLUSH tick
                        conflict_attempts += 1;
                        conflict_due =
                            Some(Instant::now() + backoff_delay(conflict_attempts, &node));
                    } else {
                        conflict_attempts = 0;
                    }
                    // status writes consumed before the mirror uid was known
                    // must ride the mirror now: the last cache skips unchanged
                    // bodies, so this re-queue is cheap
                    dirty.extend(mirrors.keys().cloned());
                }
                if posted.len() > 4096 {
                    posted.clear();
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lagged_recovery_uses_the_mirrors_api_uid_for_deletion() {
        let store = MemStore::new(1 << 20, 16);
        store.put("pods/default/mirror", |_| {
            bytes::Bytes::from_static(br#"{"metadata":{"uid":"live-local"}}"#)
        });
        let mut last = [
            ("gone-local", "default/mirror", "gone-api"),
            ("gone-ordinary", "default/ordinary", "gone-ordinary"),
            ("live-local", "default/mirror", "live-api"),
        ]
        .into_iter()
        .map(|(local_uid, key, api_uid)| {
            (
                local_uid.to_string(),
                (Value::Null, key.to_string(), api_uid.to_string()),
            )
        })
        .collect();
        let mut deleted = Vec::new();

        recover_deletions(&store, &mut last, &mut deleted);

        assert_eq!(last.len(), 1);
        assert!(last.contains_key("live-local"));
        let preconditions: BTreeMap<_, _> = deleted
            .iter()
            .map(|entry| {
                assert_eq!(ns(&entry.pod), "default");
                (name(&entry.pod), delete_body(uid(&entry.pod)))
            })
            .collect();
        assert_eq!(preconditions["mirror"]["preconditions"]["uid"], "gone-api");
        assert_eq!(
            preconditions["ordinary"]["preconditions"]["uid"],
            "gone-ordinary"
        );
        assert_eq!(deleted.len(), 2);
    }

    #[test]
    fn publishes_terminal_phase_only_for_disrupted_terminating_pods() {
        let mut pod = json!({
            "metadata": {"uid": "u1", "namespace": "d", "name": "p"},
            "status": {"phase": "Running", "conditions": [
                {"type": "Ready", "status": "True"},
                {"type": "DisruptionTarget", "status": "True", "reason": "EvictionByEvictionAPI"},
            ], "containerStatuses": [{"name": "app"}]},
        });
        assert!(terminal_eviction(&pod).is_none());
        pod["metadata"]["deletionTimestamp"] = json!("2026-12-06T00:00:00Z");
        let finished = terminal_eviction(&pod).unwrap();
        let patch = status_patch(uid(&finished), &owned_status(&finished));
        assert_eq!(patch["metadata"]["uid"], "u1");
        assert_eq!(patch["status"]["phase"], "Failed");
        let statuses = patch["status"]["containerStatuses"].as_array().unwrap();
        assert_eq!(statuses[0], json!({"$patch": "replace"}));
        assert_eq!(statuses[1]["name"], "app");
        assert_eq!(statuses[1]["state"]["terminated"]["exitCode"], 137);
        assert_eq!(
            statuses[1]["state"]["terminated"]["reason"],
            "ContainerStatusUnknown"
        );
        assert_eq!(statuses[1]["ready"], false);
        assert!(patch["status"].get("initContainerStatuses").is_none());
        assert!(patch["status"].get("podIPs").is_none());
        let conditions = patch["status"]["conditions"].as_array().unwrap();
        assert_eq!(conditions.len(), 3);
        assert!(conditions[..2].iter().all(|c| c["status"] == "False"));
        assert_eq!(
            conditions[2],
            json!({"type": "PodResizeInProgress", "$patch": "delete"})
        );
        assert!(terminal_eviction(&finished).is_none());
        pod["status"]["phase"] = json!("Succeeded");
        assert!(terminal_eviction(&pod).is_none());
    }

    #[test]
    fn terminal_eviction_terminates_statuses_like_the_kubelet_terminate_pod() {
        let mut pod = json!({
            "metadata": {"uid": "u1", "namespace": "d", "name": "p",
                "deletionTimestamp": "2026-12-17T00:00:00Z"},
            "spec": {"initContainers": [{"name": "init-a"}, {"name": "init-b"}],
                "containers": [{"name": "app"}]},
            "status": {"phase": "Running", "conditions": [
                {"type": "DisruptionTarget", "status": "True", "reason": "EvictionByEvictionAPI"},
            ], "initContainerStatuses": [
                {"name": "init-a", "state": {"terminated": {"exitCode": 0}}, "ready": false},
                {"name": "init-b", "state": {"running": {"startedAt": "t"}}, "ready": true, "started": true},
                {"name": "init-c", "state": {"waiting": {"reason": "PodInitializing"}}},
            ], "containerStatuses": [
                {"name": "app", "state": {"waiting": {"reason": "ContainerCreating"}}},
            ]},
        });
        let finished = terminal_eviction(&pod).unwrap();
        let init = finished["status"]["initContainerStatuses"]
            .as_array()
            .unwrap();
        assert_eq!(init[0], json!({"$patch": "replace"}));
        assert_eq!(init[1]["state"]["terminated"]["exitCode"], 0);
        assert!(init[1]["state"]["terminated"].get("reason").is_none());
        assert_eq!(init[2]["state"]["terminated"]["exitCode"], 137);
        assert_eq!(
            init[2]["state"]["terminated"]["reason"],
            "ContainerStatusUnknown"
        );
        assert_eq!(
            init[2]["state"]["terminated"]["message"],
            "The container could not be located when the pod was terminated"
        );
        assert_eq!(init[2]["ready"], false);
        assert_eq!(init[2]["started"], false);
        assert!(init[2]["state"].get("running").is_none());
        assert_eq!(init[3]["state"]["waiting"]["reason"], "PodInitializing");
        assert!(finished["status"].get("containerStatuses").is_none());
        pod["status"]["containerStatuses"][0]["state"] = json!({"running": {"startedAt": "t"}});
        let finished = terminal_eviction(&pod).unwrap();
        let mains = finished["status"]["containerStatuses"].as_array().unwrap();
        assert_eq!(mains[0], json!({"$patch": "replace"}));
        assert_eq!(mains[1]["state"]["terminated"]["exitCode"], 137);
        assert_eq!(mains[1]["ready"], false);
        assert_eq!(finished["status"]["phase"], "Failed");
    }

    #[test]
    fn a_restartable_init_running_gates_the_main_statuses() {
        let mut pod = json!({
            "metadata": {"uid": "u1", "namespace": "d", "name": "p",
                "deletionTimestamp": "2026-12-17T00:00:00Z"},
            "spec": {"initContainers": [{"name": "sidecar", "restartPolicy": "Always"}],
                "containers": [{"name": "app"}]},
            "status": {"phase": "Running", "conditions": [
                {"type": "DisruptionTarget", "status": "True", "reason": "EvictionByEvictionAPI"},
            ], "initContainerStatuses": [
                {"name": "sidecar", "state": {"running": {"startedAt": "t"}}, "ready": true, "started": true},
            ], "containerStatuses": [
                {"name": "app", "state": {"waiting": {"reason": "PodInitializing"}}},
            ]},
        });
        let finished = terminal_eviction(&pod).unwrap();
        let init = finished["status"]["initContainerStatuses"]
            .as_array()
            .unwrap();
        assert_eq!(init[1]["state"]["terminated"]["exitCode"], 137);
        let mains = finished["status"]["containerStatuses"].as_array().unwrap();
        assert_eq!(mains[0], json!({"$patch": "replace"}));
        assert_eq!(mains[1]["state"]["terminated"]["exitCode"], 137);
        assert_eq!(
            mains[1]["state"]["terminated"]["reason"],
            "ContainerStatusUnknown"
        );
        assert_eq!(mains[1]["ready"], false);
        assert_eq!(mains[1]["started"], false);
        assert_eq!(finished["status"]["phase"], "Failed");
        pod["status"]["initContainerStatuses"][0]
            .as_object_mut()
            .unwrap()
            .remove("started");
        assert!(
            terminal_eviction(&pod).unwrap()["status"]
                .get("containerStatuses")
                .is_none()
        );
        pod["status"]["initContainerStatuses"][0]["state"] = json!({"terminated": {"exitCode": 0}});
        assert!(
            terminal_eviction(&pod).unwrap()["status"]
                .get("containerStatuses")
                .is_none()
        );
    }

    #[test]
    fn pod_ips_are_replaced_not_merged() {
        let body = status_patch(
            "u",
            &json!({"phase": "Running", "podIPs": [{"ip": "10.0.0.2"}]}),
        );
        assert_eq!(body["status"]["podIPs"][0], json!({"$patch": "replace"}));
        assert_eq!(body["status"]["podIPs"][1]["ip"], "10.0.0.2");
        assert_eq!(body["metadata"]["uid"], "u");
    }

    #[test]
    fn owned_status_keeps_ready_and_drops_external_gate() {
        let pod = json!({"metadata": {"uid": "u"},
            "spec": {"readinessGates": [{"conditionType": "gate.krab.io/ready"}]},
            "status": {"phase": "Running", "conditions": [
                {"type": "Ready", "status": "False", "lastTransitionTime": "t"},
                {"type": "gate.krab.io/ready", "status": "True"}]}});
        let original = pod.clone();
        let out = owned_status(&pod);
        assert_eq!(out["conditions"][0]["type"], "Ready");
        assert_eq!(out["conditions"][0]["status"], "False");
        assert_eq!(out["conditions"][0].get("reason"), Some(&Value::Null));
        assert_eq!(out["conditions"][0].get("message"), Some(&Value::Null));
        assert_eq!(out["conditions"].as_array().unwrap().len(), 2);
        assert_eq!(
            out["conditions"][1],
            json!({"type": "PodResizeInProgress", "$patch": "delete"})
        );
        assert_eq!(pod, original);
        let plain = json!({"metadata": {"uid": "u"}, "spec": {},
            "status": {"phase": "Running", "conditions": [
                {"type": "Ready", "status": "True", "lastTransitionTime": "t"}]}});
        let out = owned_status(&plain);
        assert_eq!(out["conditions"][0].get("reason"), Some(&Value::Null));
        assert_eq!(out["conditions"][0].get("message"), Some(&Value::Null));
    }

    #[test]
    fn owned_status_publishes_resize_error_and_retracts_it_when_clear() {
        let resizing = json!({"metadata": {"uid": "u"}, "spec": {},
            "status": {"phase": "Running", "conditions": [
                {"type": "Ready", "status": "True"},
                {"type": "PodResizeInProgress", "status": "True", "reason": "Error",
                 "message": "cannot resize container c1: attempting to set memory limit (8192) below current usage (413696)"}]}});
        let out = owned_status(&resizing);
        let conditions = out["conditions"].as_array().unwrap();
        assert_eq!(conditions.len(), 2);
        assert_eq!(conditions[1]["type"], "PodResizeInProgress");
        assert_eq!(conditions[1]["status"], "True");
        assert_eq!(conditions[1]["reason"], "Error");
        assert!(
            conditions[1]["message"]
                .as_str()
                .is_some_and(|m| m.contains("memory limit (8192) below current usage (413696)"))
        );
        let cleared = json!({"metadata": {"uid": "u"}, "spec": {},
            "status": {"phase": "Running", "conditions": [
                {"type": "Ready", "status": "True"}]}});
        let out = owned_status(&cleared);
        let conditions = out["conditions"].as_array().unwrap();
        assert_eq!(conditions.len(), 2);
        assert_eq!(
            conditions[1],
            json!({"$patch": "delete", "type": "PodResizeInProgress"})
        );
    }

    fn static_pod(uid: &str, image: &str) -> Value {
        json!({"apiVersion": "v1", "kind": "Pod",
            "metadata": {"name": "a", "namespace": "kube-system", "uid": uid,
                "labels": {"app": "a"},
                "annotations": {"owner": "ops", "krab.io/source": "static",
                    "krab.io/static-hash": "h", "krab.io/static-hash-raw": "r",
                    "krab.io/static-path": "/etc/krab/a.yaml"}},
            "spec": {"nodeName": "node-a", "containers": [{"name": "c", "image": image}],
                "volumes": [{"name": "data", "hostPath": {"path": "/srv/data"}}]}})
    }

    #[test]
    fn mirror_body_carries_manifest_and_node_owner_only() {
        let body = mirror_body(&static_pod("s-uid", "busybox:1.37"), "node-a", "node-uid");
        assert_eq!(body["metadata"]["name"], "a");
        assert_eq!(body["metadata"]["namespace"], "kube-system");
        assert_eq!(body["metadata"]["labels"]["app"], "a");
        assert_eq!(body["metadata"]["annotations"]["owner"], "ops");
        assert_eq!(
            body["metadata"]["annotations"]["kubernetes.io/config.source"],
            "file"
        );
        assert_eq!(
            body["metadata"]["annotations"]["kubernetes.io/config.mirror"],
            "s-uid"
        );
        assert_eq!(
            body["metadata"]["annotations"]["kubernetes.io/config.hash"],
            "h"
        );
        let bare = {
            let mut p = static_pod("s-uid", "b");
            p["metadata"]["annotations"]
                .as_object_mut()
                .unwrap()
                .remove("krab.io/static-hash");
            mirror_body(&p, "node-a", "node-uid")
        };
        assert!(
            bare["metadata"]["annotations"]
                .get("kubernetes.io/config.hash")
                .is_none()
        );
        assert!(
            body["metadata"]["annotations"]
                .as_object()
                .unwrap()
                .keys()
                .all(|k| !k.starts_with("krab.io/")),
            "internal annotations must stay out of the API object"
        );
        assert_eq!(
            body["metadata"]["ownerReferences"][0],
            json!({"apiVersion": "v1", "kind": "Node", "name": "node-a", "uid": "node-uid", "controller": true})
        );
        assert_eq!(body["spec"]["nodeName"], "node-a");
        assert_eq!(body["spec"]["containers"][0]["image"], "busybox:1.37");
        assert_eq!(body["spec"]["volumes"][0]["hostPath"]["path"], "/srv/data");
        assert!(body["metadata"].get("uid").is_none());
        assert!(body["metadata"].get("resourceVersion").is_none());
        assert!(body.get("status").is_none());
    }

    #[test]
    fn classify_adopts_mirrors_and_reclaims_the_rest() {
        let live: BTreeMap<String, Value> = [
            ("pods/kube-system/a".to_string(), static_pod("s-uid", "b")),
            ("pods/default/gone".to_string(), static_pod("g-uid", "b")),
            ("pods/default/edit".to_string(), static_pod("e-uid", "b")),
        ]
        .into_iter()
        .collect();
        let items = vec![
            json!({"metadata": {"name": "a", "namespace": "kube-system", "uid": "api-a",
                "annotations": {"kubernetes.io/config.mirror": "s-uid",
                    "kubernetes.io/config.hash": "h"}},
                "spec": {"nodeName": "node-a"}}),
            // a mirror of a manifest whose file is gone
            json!({"metadata": {"name": "gone", "namespace": "default", "uid": "api-g",
                "annotations": {"kubernetes.io/config.mirror": "stale-uid"}},
                "spec": {"nodeName": "node-a"}}),
            // an API pod wearing the name of a live manifest
            json!({"metadata": {"name": "a", "namespace": "kube-system", "uid": "api-x"},
                "spec": {"nodeName": "node-a"}}),
            // an ordinary workload pod of this node: not ours to touch
            json!({"metadata": {"name": "web", "namespace": "default", "uid": "api-w"},
                "spec": {"nodeName": "node-a"}}),
            // a pod rescheduled away from this node must not be reclaimed
            json!({"metadata": {"name": "elsewhere", "namespace": "default", "uid": "api-e",
                "annotations": {"kubernetes.io/config.mirror": "s-uid"}},
                "spec": {"nodeName": "node-b"}}),
            // a mirror at an old manifest hash: reclaimed so the new spec is republished
            json!({"metadata": {"name": "edit", "namespace": "default", "uid": "api-d",
                "annotations": {"kubernetes.io/config.mirror": "e-uid",
                    "kubernetes.io/config.hash": "old"}},
                "spec": {"nodeName": "node-a"}}),
        ];
        let (owns, doomed) = classify_mirrors(&live, &items, "node-a");
        assert_eq!(owns.get("pods/kube-system/a").map(uid), Some("api-a"));
        assert_eq!(owns.len(), 1);
        let dead: Vec<String> = doomed
            .iter()
            .map(|p| format!("{}/{}", ns(p), name(p)))
            .collect();
        assert_eq!(dead, ["default/gone", "kube-system/a", "default/edit"]);
    }

    #[test]
    fn a_mirror_published_under_the_legacy_raw_hash_is_still_adopted() {
        let live: BTreeMap<String, Value> =
            [("pods/kube-system/a".to_string(), static_pod("s-uid", "b"))]
                .into_iter()
                .collect();
        let mirror = |uid: &str, hash: &str| {
            json!({"metadata": {"name": "a", "namespace": "kube-system", "uid": uid,
                "annotations": {"kubernetes.io/config.mirror": "s-uid",
                    "kubernetes.io/config.hash": hash}},
                "spec": {"nodeName": "node-a"}})
        };
        // an agent before the spec hash published the raw file bytes hash
        let (owns, doomed) = classify_mirrors(&live, &[mirror("api-raw", "r")], "node-a");
        assert_eq!(owns.get("pods/kube-system/a").map(uid), Some("api-raw"));
        assert!(doomed.is_empty());
        // the hash of different file content is still reclaimed
        let (owns, doomed) = classify_mirrors(&live, &[mirror("api-x", "r2")], "node-a");
        assert!(owns.is_empty());
        assert_eq!(doomed.iter().map(uid).collect::<Vec<_>>(), ["api-x"]);
    }

    #[derive(Clone)]
    struct Recreate {
        state: Arc<std::sync::Mutex<RecreateState>>,
    }

    struct RecreateState {
        t0: std::time::Instant,
        old: Value,
        terminating: Option<std::time::Instant>,
        gone: bool,
        conflicts: usize,
        deletes: usize,
        created_after: Option<f64>,
        status_patched: bool,
        status_codes: &'static [u16],
        status_requests: Vec<(String, String, Value)>,
        owner_patches: Vec<(String, Value)>,
        owner_patch_code: Option<u16>,
        event_codes: &'static [u16],
        event_requests: Vec<(String, String, Value)>,
    }

    impl RecreateState {
        fn settle(&mut self) {
            let done = self.terminating.is_some_and(|t| {
                !self.gone && t.elapsed() >= std::time::Duration::from_millis(800)
            });
            if done {
                self.gone = true;
            }
        }
    }

    fn json_response(
        code: u16,
        body: &Value,
    ) -> hyper::Response<http_body_util::Full<bytes::Bytes>> {
        hyper::Response::builder()
            .status(code)
            .header("content-type", "application/json")
            .body(http_body_util::Full::new(bytes::Bytes::from(
                body.to_string(),
            )))
            .unwrap()
    }

    fn stale_mirror() -> Value {
        json!({"apiVersion": "v1", "kind": "Pod",
            "metadata": {"name": "p1", "namespace": "default", "uid": "api-old",
                "annotations": {"kubernetes.io/config.mirror": "old-uid",
                    "kubernetes.io/config.hash": "h0"}},
            "spec": {"nodeName": "n1", "containers": [{"name": "c", "image": "busybox"}]},
            "status": {"phase": "Running"}})
    }

    fn manifest_p1() -> Value {
        json!({"apiVersion": "v1", "kind": "Pod",
            "metadata": {"name": "p1", "namespace": "default", "uid": "new-uid",
                "annotations": {"krab.io/source": "static", "krab.io/static-hash": "h1",
                    "krab.io/static-path": "/etc/krab/p1.yaml"}},
            "spec": {"nodeName": "n1", "containers": [{"name": "c", "image": "busybox"}]},
            "status": {"phase": "Running"}})
    }

    async fn handle(
        api: Recreate,
        req: hyper::Request<hyper::body::Incoming>,
    ) -> std::io::Result<hyper::Response<http_body_util::Full<bytes::Bytes>>> {
        use bytes::Buf;
        use http_body_util::BodyExt;
        let method = req.method().to_string();
        let path = req.uri().path().to_string();
        let ctype = req
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string();
        let mut body = Value::Null;
        if let Ok(collected) = req.into_body().collect().await {
            let mut buf = collected.aggregate();
            let mut raw = vec![0u8; buf.remaining()];
            buf.copy_to_slice(&mut raw);
            if !raw.is_empty() {
                body = serde_json::from_slice(&raw).unwrap_or(Value::Null);
            }
        }
        let mut st = api.state.lock().unwrap();
        if path.starts_with("/api/v1/namespaces/default/events") {
            let code = st.event_codes[st.event_requests.len()];
            st.event_requests.push((method, path, body));
            return Ok(json_response(code, &json!({"code": code})));
        }
        st.settle();
        match (method.as_str(), path.as_str()) {
            ("GET", "/api/v1/pods") => {
                let items: Vec<Value> = if st.gone {
                    vec![]
                } else {
                    vec![st.old.clone()]
                };
                Ok(json_response(
                    200,
                    &json!({"metadata": {"resourceVersion": "7"}, "items": items}),
                ))
            }
            ("POST", "/api/v1/namespaces/default/pods") => {
                if !st.gone {
                    st.conflicts += 1;
                    return Ok(json_response(409, &json!({"kind": "Status", "code": 409})));
                }
                if st.created_after.is_none() {
                    st.created_after = Some(st.t0.elapsed().as_secs_f64());
                }
                let mut obj = body.clone();
                obj["metadata"]["uid"] = json!("api-new");
                st.old = obj.clone();
                Ok(json_response(201, &obj))
            }
            ("GET", "/api/v1/namespaces/default/pods/p1") => {
                if st.gone && st.created_after.is_none() {
                    return Ok(json_response(404, &json!({"kind": "Status", "code": 404})));
                }
                Ok(json_response(200, &st.old.clone()))
            }
            ("DELETE", "/api/v1/namespaces/default/pods/p1") => {
                if st.gone {
                    return Ok(json_response(404, &json!({"kind": "Status", "code": 404})));
                }
                st.deletes += 1;
                if st.terminating.is_none() {
                    st.terminating = Some(std::time::Instant::now());
                    st.old["metadata"]["deletionTimestamp"] = json!("2026-12-17T00:00:00Z");
                    st.old["metadata"]["deletionGracePeriodSeconds"] = json!(0);
                }
                Ok(json_response(200, &st.old.clone()))
            }
            ("PATCH", "/api/v1/namespaces/default/pods/p1") => {
                st.owner_patches.push((ctype, body.clone()));
                if let Some(code) = st.owner_patch_code {
                    return Ok(json_response(
                        code,
                        &json!({"kind": "Status", "code": code}),
                    ));
                }
                st.old["metadata"]["ownerReferences"] = body["metadata"]["ownerReferences"].clone();
                Ok(json_response(200, &st.old.clone()))
            }
            ("PATCH", "/api/v1/namespaces/default/pods/p1/status") => {
                let code = st.status_codes.get(st.status_requests.len()).copied();
                st.status_requests
                    .push((method.clone(), path.clone(), body.clone()));
                match code {
                    None | Some(200) => {
                        st.status_patched = true;
                        Ok(json_response(200, &st.old.clone()))
                    }
                    Some(code) => Ok(json_response(
                        code,
                        &json!({"kind": "Status", "code": code}),
                    )),
                }
            }
            _ => Ok(json_response(404, &json!({"kind": "Status", "code": 404}))),
        }
    }

    async fn serve_api(
        listener: tokio::net::TcpListener,
        acceptor: tokio_rustls::TlsAcceptor,
        api: Recreate,
    ) {
        loop {
            let Ok((tcp, _)) = listener.accept().await else {
                return;
            };
            let (acc, api) = (acceptor.clone(), api.clone());
            tokio::spawn(async move {
                let Ok(tls) = acc.accept(tcp).await else {
                    return;
                };
                let io = hyper_util::rt::TokioIo::new(tls);
                let svc = hyper::service::service_fn(move |req| {
                    let api = api.clone();
                    async move { handle(api, req).await }
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(io, svc)
                    .await;
            });
        }
    }

    async fn recreate_fixture(
        event_codes: &'static [u16],
        status_codes: &'static [u16],
    ) -> (tempfile::TempDir, Arc<Client>, Recreate) {
        let dir = tempfile::TempDir::new().unwrap();
        let pki = krab_tls::pki::ensure(dir.path(), "agent", &[]).unwrap();
        let acceptor = krab_tls::tls::acceptor(&pki).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let api = Recreate {
            state: Arc::new(std::sync::Mutex::new(RecreateState {
                t0: std::time::Instant::now(),
                old: stale_mirror(),
                terminating: None,
                gone: false,
                conflicts: 0,
                deletes: 0,
                created_after: None,
                status_patched: false,
                status_codes,
                status_requests: Vec::new(),
                owner_patches: Vec::new(),
                owner_patch_code: None,
                event_codes,
                event_requests: Vec::new(),
            })),
        };
        tokio::spawn(serve_api(listener, acceptor, api.clone()));
        std::fs::write(dir.path().join("ca-test.pem"), pki.ca_cert_pem.as_bytes()).unwrap();
        let kc = format!(
            "apiVersion: v1\nclusters:\n- cluster:\n    certificate-authority: ca-test.pem\n    server: https://127.0.0.1:{}\n  name: k\ncontexts:\n- context:\n    cluster: k\n    user: u\n  name: k\ncurrent-context: k\nkind: Config\nusers:\n- name: u\n  user:\n    token: test\n",
            port
        );
        std::fs::write(dir.path().join("kc"), kc).unwrap();
        let client = Arc::new(Client::from_kubeconfig(&dir.path().join("kc")).unwrap());
        (dir, client, api)
    }

    #[tokio::test]
    async fn republishes_an_expired_event_and_retries_a_failed_create() {
        let (_dir, client, api) = recreate_fixture(&[201, 404, 503, 201, 200], &[]).await;
        let mut posted = HashSet::new();
        let key = "events/default/p1.event";
        let mut event = json!({
            "apiVersion": "v1", "kind": "Event",
            "metadata": {"namespace": "default", "name": "p1.event", "uid": "local", "resourceVersion": "7"},
            "source": {"component": "krab"}, "reason": "FailedMount",
            "count": 1, "lastTimestamp": "2026-12-16T00:00:00Z"
        });
        assert!(push_event(&client, key, &event, "n1", &mut posted).await);

        event["count"] = json!(2);
        event["lastTimestamp"] = json!("2026-12-16T01:00:00Z");
        assert!(!push_event(&client, key, &event, "n1", &mut posted).await);
        assert!(push_event(&client, key, &event, "n1", &mut posted).await);

        event["count"] = json!(3);
        assert!(push_event(&client, key, &event, "n1", &mut posted).await);

        let state = api.state.lock().unwrap();
        let collection = "/api/v1/namespaces/default/events";
        let item = "/api/v1/namespaces/default/events/p1.event";
        let requests: Vec<_> = state
            .event_requests
            .iter()
            .map(|(method, path, _)| (method.as_str(), path.as_str()))
            .collect();
        assert_eq!(
            requests,
            [
                ("POST", collection),
                ("PATCH", item),
                ("POST", collection),
                ("POST", collection),
                ("PATCH", item)
            ]
        );
        let republished = &state.event_requests[3].2;
        assert_eq!(republished["count"], 2);
        assert_eq!(republished["lastTimestamp"], event["lastTimestamp"]);
        assert_eq!(republished["reason"], "FailedMount");
        assert_eq!(republished["source"]["host"], "n1");
        assert!(republished["metadata"].get("uid").is_none());
        assert!(republished["metadata"].get("resourceVersion").is_none());
        assert_eq!(state.event_requests[4].2["count"], 3);
    }

    #[tokio::test]
    async fn retries_a_conflicting_event_create_as_an_update() {
        let (_dir, client, api) = recreate_fixture(&[409, 503, 200], &[]).await;
        let mut posted = HashSet::new();
        let key = "events/default/p1.event";
        let mut event = json!({
            "apiVersion": "v1", "kind": "Event",
            "metadata": {"namespace": "default", "name": "p1.event"},
            "count": 2, "lastTimestamp": "2026-12-16T00:00:00Z"
        });
        assert!(!push_event(&client, key, &event, "n1", &mut posted).await);
        assert!(!push_event(&client, key, &event, "n1", &mut posted).await);

        event["count"] = json!(3);
        event["lastTimestamp"] = json!("2026-12-16T00:00:06Z");
        assert!(push_event(&client, key, &event, "n1", &mut posted).await);

        let state = api.state.lock().unwrap();
        let requests = &state.event_requests;
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[0].0, "POST");
        assert_eq!(requests[0].1, "/api/v1/namespaces/default/events");
        for request in &requests[1..] {
            assert_eq!(request.0, "PATCH");
            assert_eq!(request.1, "/api/v1/namespaces/default/events/p1.event");
        }
        assert_eq!(requests[1].2["count"], 2);
        assert_eq!(
            requests[2].2,
            json!({"count": event["count"], "lastTimestamp": event["lastTimestamp"]})
        );
    }

    async fn event_publication_after_local_deletion(queue_len: usize) {
        let (_dir, client, api) = recreate_fixture(&[201, 201, 201, 200], &[]).await;
        let store = MemStore::new(1 << 20, queue_len);
        let mut push = Box::pin(run(client, store.clone(), "n1".to_string(), false));
        tokio::select! {
            biased;
            () = &mut push => panic!("publisher exited"),
            () = std::future::ready(()) => {}
        }
        let handle = tokio::spawn(push);

        let put_event = |event_name: &str| {
            let key = format!("events/default/{event_name}");
            store.put(&key, |_| {
                bytes::Bytes::from(
                    json!({"metadata": {"namespace": "default", "name": event_name}}).to_string(),
                )
            });
        };
        for (count, event_name) in ["old", "live", "old", "live"].into_iter().enumerate() {
            if count == 1 {
                store.delete("events/default/old", |_, bytes| bytes.clone());
            }
            put_event(event_name);
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if api.state.lock().unwrap().event_requests.len() > count {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
        }

        handle.abort();
        let _ = handle.await;
        let state = api.state.lock().unwrap();
        let methods: Vec<_> = state
            .event_requests
            .iter()
            .map(|(method, _, _)| method.as_str())
            .collect();
        assert_eq!(methods, ["POST", "POST", "POST", "PATCH"]);
    }

    #[tokio::test]
    async fn forgets_a_deleted_local_event() {
        event_publication_after_local_deletion(16).await;
    }

    #[tokio::test]
    async fn forgets_a_deleted_local_event_after_lag() {
        event_publication_after_local_deletion(1).await;
    }

    // A status version the API server rejects (validation, content type, bad
    // request) is retried on the regular retry schedule, not marked published:
    // the retried request carries the same status under the same uid.
    #[tokio::test]
    async fn a_rejected_status_patch_is_retried_not_dropped() {
        let (_dir, client, api) = recreate_fixture(&[], &[422, 400, 415, 200]).await;
        let mut last = HashMap::new();
        let pod = json!({
            "apiVersion": "v1", "kind": "Pod",
            "metadata": {"uid": "live-1", "namespace": "default", "name": "p1"},
            "spec": {"containers": [{"name": "c", "image": "busybox"}]},
            "status": {"phase": "Running", "conditions": [
                {"type": "Ready", "status": "True", "lastTransitionTime": "t"}]}});
        assert!(!push_pod(&client, &pod, "live-1", false, &mut last).await);
        assert!(!push_pod(&client, &pod, "live-1", false, &mut last).await);
        assert!(!push_pod(&client, &pod, "live-1", false, &mut last).await);
        assert!(last.is_empty(), "a rejected version is not published");
        assert!(push_pod(&client, &pod, "live-1", false, &mut last).await);
        assert!(last.contains_key("live-1"));
        let state = api.state.lock().unwrap();
        let requests = &state.status_requests;
        assert_eq!(requests.len(), 4);
        for request in requests {
            assert_eq!(request.0, "PATCH");
            assert_eq!(request.1, "/api/v1/namespaces/default/pods/p1/status");
            assert_eq!(request.2["metadata"]["uid"], "live-1");
            assert_eq!(request.2["status"]["phase"], "Running");
        }
    }

    // A status the agent owns without a phase — conditions the API object
    // carried before the Pod got one — still rides the status patch, while a
    // phaseless status without conditions stays unpublished.
    #[tokio::test]
    async fn a_condition_only_status_without_a_phase_is_published() {
        let (_dir, client, api) = recreate_fixture(&[], &[200]).await;
        let mut last = HashMap::new();
        let pod = json!({
            "apiVersion": "v1", "kind": "Pod",
            "metadata": {"uid": "live-1", "namespace": "default", "name": "p1"},
            "spec": {"containers": [{"name": "c", "image": "busybox"}]},
            "status": {"conditions": [
                {"type": "PodScheduled", "status": "True", "lastTransitionTime": "t"}]}});
        assert!(push_pod(&client, &pod, "live-1", false, &mut last).await);
        assert!(last.contains_key("live-1"));
        assert!(push_pod(&client, &pod, "live-1", false, &mut last).await);

        let phaseless = json!({
            "apiVersion": "v1", "kind": "Pod",
            "metadata": {"uid": "live-2", "namespace": "default", "name": "p2"},
            "spec": {"containers": [{"name": "c", "image": "busybox"}]},
            "status": {"message": "waiting"}});
        assert!(push_pod(&client, &phaseless, "live-2", false, &mut last).await);
        assert!(!last.contains_key("live-2"));

        let state = api.state.lock().unwrap();
        let requests = &state.status_requests;
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].0, "PATCH");
        assert_eq!(requests[0].1, "/api/v1/namespaces/default/pods/p1/status");
        assert_eq!(requests[0].2["metadata"]["uid"], "live-1");
        assert!(requests[0].2["status"].get("phase").is_none());
        assert_eq!(
            requests[0].2["status"]["conditions"][0]["type"],
            "PodScheduled"
        );
    }

    // A recreated manifest (new uid) collides with its terminating stale mirror:
    // the first create conflicts, the reclaim delete takes time to finalize, and
    // the retake must land on the next 300 ms retry, not on the 15 s periodic
    // ensure. The Pod status must then ride the mirror.
    #[tokio::test]
    async fn a_mirror_conflicting_with_a_stale_object_is_retaken_on_the_next_tick() {
        let (_dir, client, api) = recreate_fixture(&[], &[]).await;
        let store = MemStore::new(1 << 20, 16);
        store.put("nodes/n1", |_| {
            bytes::Bytes::from_static(br#"{"metadata": {"uid": "node-uid"}}"#)
        });
        let handle = tokio::spawn(run(client, store.clone(), "n1".to_string(), true));
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        store.put("pods/default/p1", |_| {
            bytes::Bytes::from(manifest_p1().to_string())
        });
        api.state.lock().unwrap().t0 = std::time::Instant::now();
        let mut got = (false, false);
        for _ in 0..100 {
            got = {
                let st = api.state.lock().unwrap();
                (st.created_after.is_some(), st.status_patched)
            };
            if got.0 && got.1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        let st = api.state.lock().unwrap();
        let created = st
            .created_after
            .expect("a conflicting stale mirror must be retaken, not waited on");
        assert!(
            created < 2.5,
            "mirror retake took {created}s after the manifest event, want one short retry cycle"
        );
        assert!(
            st.conflicts > 0,
            "the fixture must exercise the create-409 conflict path"
        );
        assert!(st.status_patched, "status must ride the retaken mirror");
        assert!(got.0 && got.1);
        handle.abort();
    }

    #[tokio::test]
    async fn a_stale_mirror_waiting_for_finalizers_is_not_deleted_again() {
        let (_dir, client, api) = recreate_fixture(&[], &[]).await;
        {
            let mut st = api.state.lock().unwrap();
            st.old["metadata"]["deletionTimestamp"] = json!("2026-12-17T00:00:00Z");
            st.old["metadata"]["deletionGracePeriodSeconds"] = json!(0);
            st.old["metadata"]["finalizers"] = json!(["example.com/cleanup"]);
        }
        let store = MemStore::new(1 << 20, 16);
        store.put("nodes/n1", |_| {
            bytes::Bytes::from_static(br#"{"metadata":{"uid":"node-uid"}}"#)
        });
        store.put("pods/default/p1", |_| {
            bytes::Bytes::from(manifest_p1().to_string())
        });
        let (mut mirrors, mut deleted, mut pending_del, mut logged, mut mirror_repairs) =
            Default::default();
        for expected_conflicts in 1..=2 {
            assert!(
                sync_mirrors(
                    &client,
                    &store,
                    "n1",
                    &mut mirrors,
                    &mut deleted,
                    &mut pending_del,
                    &mut logged,
                    &mut mirror_repairs,
                )
                .await
            );
            let st = api.state.lock().unwrap();
            assert!(st.terminating.is_none(), "must not send another DELETE");
            assert!(deleted.is_empty(), "must not queue another DELETE");
            assert!(mirrors.is_empty());
            assert_eq!(st.conflicts, expected_conflicts);
        }

        api.state.lock().unwrap().gone = true;
        assert!(
            !sync_mirrors(
                &client,
                &store,
                "n1",
                &mut mirrors,
                &mut deleted,
                &mut pending_del,
                &mut logged,
                &mut mirror_repairs,
            )
            .await
        );
        assert_eq!(
            mirrors["pods/default/p1"],
            ("new-uid".into(), "api-new".into())
        );
    }

    #[tokio::test]
    async fn an_owned_mirror_outliving_its_node_object_gets_the_owner_repointed() {
        let (_dir, client, api) = recreate_fixture(&[], &[]).await;
        {
            let mut st = api.state.lock().unwrap();
            st.old = json!({"apiVersion": "v1", "kind": "Pod",
                "metadata": {"name": "p1", "namespace": "default", "uid": "api-own",
                    "annotations": {"kubernetes.io/config.mirror": "new-uid",
                        "kubernetes.io/config.hash": "h1"},
                    "ownerReferences": [{"apiVersion": "v1", "kind": "Node", "name": "n1",
                        "uid": "node-gone", "controller": true}]},
                "spec": {"nodeName": "n1", "containers": [{"name": "c", "image": "busybox"}]},
                "status": {"phase": "Running"}});
        }
        let store = MemStore::new(1 << 20, 16);
        store.put("nodes/n1", |_| {
            bytes::Bytes::from_static(br#"{"metadata":{"uid":"node-live"}}"#)
        });
        store.put("pods/default/p1", |_| {
            bytes::Bytes::from(manifest_p1().to_string())
        });
        let (mut mirrors, mut deleted, mut pending_del, mut logged, mut mirror_repairs) =
            Default::default();
        for _ in 0..2 {
            assert!(
                !sync_mirrors(
                    &client,
                    &store,
                    "n1",
                    &mut mirrors,
                    &mut deleted,
                    &mut pending_del,
                    &mut logged,
                    &mut mirror_repairs,
                )
                .await
            );
        }
        assert_eq!(
            mirrors["pods/default/p1"],
            ("new-uid".into(), "api-own".into())
        );
        assert!(deleted.is_empty(), "repointing must not doom the mirror");
        let st = api.state.lock().unwrap();
        assert_eq!(
            st.owner_patches.len(),
            1,
            "the owner is fixed once the object carries the live uid"
        );
        let ref_uid = &st.owner_patches[0].1["metadata"]["ownerReferences"][0];
        assert_eq!(
            st.owner_patches[0].0.as_str(),
            "application/merge-patch+json",
            "ownerReferences is merge/uid-keyed on real servers: a strategic \
             patch would append beside the dangling ref and yield two controllers"
        );
        assert_eq!(ref_uid["kind"], "Node");
        assert_eq!(ref_uid["name"], "n1");
        assert_eq!(ref_uid["uid"], "node-live");
        assert_eq!(ref_uid["controller"], true);
        assert_eq!(
            st.old["metadata"]["ownerReferences"][0]["uid"], "node-live",
            "the fixture server applied the patch"
        );
    }

    #[tokio::test]
    async fn a_refused_owner_repair_is_reported_once_until_it_lands() {
        let (_dir, client, api) = recreate_fixture(&[], &[]).await;
        {
            let mut st = api.state.lock().unwrap();
            st.old = json!({"apiVersion": "v1", "kind": "Pod",
                "metadata": {"name": "p1", "namespace": "default", "uid": "api-own",
                    "annotations": {"kubernetes.io/config.mirror": "new-uid",
                        "kubernetes.io/config.hash": "h1"},
                    "ownerReferences": [{"apiVersion": "v1", "kind": "Node", "name": "n1",
                        "uid": "node-gone", "controller": true}]},
                "spec": {"nodeName": "n1", "containers": [{"name": "c", "image": "busybox"}]},
                "status": {"phase": "Running"}});
            st.owner_patch_code = Some(403);
        }
        let store = MemStore::new(1 << 20, 16);
        store.put("nodes/n1", |_| {
            bytes::Bytes::from_static(br#"{"metadata":{"uid":"node-live"}}"#)
        });
        store.put("pods/default/p1", |_| {
            bytes::Bytes::from(manifest_p1().to_string())
        });
        let (mut mirrors, mut deleted, mut pending_del, mut logged, mut mirror_repairs) =
            Default::default();
        for round in 1..=2 {
            assert!(
                !sync_mirrors(
                    &client,
                    &store,
                    "n1",
                    &mut mirrors,
                    &mut deleted,
                    &mut pending_del,
                    &mut logged,
                    &mut mirror_repairs,
                )
                .await
            );
            let report = mirror_repairs
                .get("pods/default/p1")
                .expect("a refused repair is reported on its first round");
            assert!(
                report.contains("403") && report.contains("node-live"),
                "the report names the refusal and the wanted uid: {report}"
            );
            assert!(
                logged.is_empty(),
                "an owner report is not a create failure: it must not gate the status path"
            );
            assert!(deleted.is_empty(), "a refusal must not doom the mirror");
            let st = api.state.lock().unwrap();
            assert_eq!(
                st.owner_patches.len(),
                round,
                "the repair retries every round"
            );
            assert_eq!(
                st.old["metadata"]["ownerReferences"][0]["uid"], "node-gone",
                "a refused patch leaves the owner alone"
            );
        }
        assert_eq!(
            mirrors["pods/default/p1"],
            ("new-uid".into(), "api-own".into()),
            "a refused repair still rides the mirror"
        );

        // kubeadm grants the node the patch (or GC recreates the mirror):
        // the repair lands and re-arms the report for the next failure.
        api.state.lock().unwrap().owner_patch_code = None;
        assert!(
            !sync_mirrors(
                &client,
                &store,
                "n1",
                &mut mirrors,
                &mut deleted,
                &mut pending_del,
                &mut logged,
                &mut mirror_repairs,
            )
            .await
        );
        assert!(
            mirror_repairs.is_empty(),
            "a repair that landed clears the report"
        );
        let st = api.state.lock().unwrap();
        assert_eq!(
            st.owner_patches.len(),
            3,
            "the success is the third attempt"
        );
        assert_eq!(st.old["metadata"]["ownerReferences"][0]["uid"], "node-live");
    }

    // kubelet folds a labels or annotations edit into the config hash and
    // restarts the Pod. krab keeps the containers: sync_mirrors must notice
    // the adopted copy's manifest-owned metadata drifting and republish it.
    #[tokio::test]
    async fn an_adopted_mirror_with_stale_manifest_metadata_is_republished() {
        let (_dir, client, api) = recreate_fixture(&[], &[]).await;
        {
            let mut st = api.state.lock().unwrap();
            st.old = json!({"apiVersion": "v1", "kind": "Pod",
                "metadata": {"name": "p1", "namespace": "default", "uid": "api-own",
                    "labels": {"tier": "old"},
                    "annotations": {"kubernetes.io/config.mirror": "new-uid",
                        "kubernetes.io/config.source": "file",
                        "kubernetes.io/config.hash": "h1",
                        "example.com/dropped": "1"},
                    "ownerReferences": [{"apiVersion": "v1", "kind": "Node", "name": "n1",
                        "uid": "node-uid", "controller": true}]},
                "spec": {"nodeName": "n1", "containers": [{"name": "c", "image": "busybox"}]},
                "status": {"phase": "Running"}});
        }
        let store = MemStore::new(1 << 20, 16);
        store.put("nodes/n1", |_| {
            bytes::Bytes::from_static(br#"{"metadata":{"uid":"node-uid"}}"#)
        });
        let mut manifest = manifest_p1();
        manifest["metadata"]["labels"] = json!({"tier": "new"});
        store.put("pods/default/p1", |_| {
            bytes::Bytes::from(manifest.to_string())
        });
        let (mut mirrors, mut deleted, mut pending_del, mut logged, mut mirror_repairs) =
            Default::default();
        let mut republished = false;
        for _ in 0..100 {
            let _ = sync_mirrors(
                &client,
                &store,
                "n1",
                &mut mirrors,
                &mut deleted,
                &mut pending_del,
                &mut logged,
                &mut mirror_repairs,
            )
            .await;
            if mirrors["pods/default/p1"].1 != "api-own" {
                republished = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert!(
            republished,
            "the drifted copy must be republished, not left stale"
        );
        assert_eq!(
            mirrors["pods/default/p1"],
            ("new-uid".into(), "api-new".into())
        );
        assert!(
            deleted.is_empty(),
            "a republished copy is replaced in place, not queued as doomed"
        );
        assert!(logged.is_empty(), "a republish is not a create failure");
        assert!(
            mirror_repairs.is_empty(),
            "a repair that landed clears its report"
        );
        {
            let st = api.state.lock().unwrap();
            assert_eq!(
                st.deletes, 1,
                "the stale copy is deleted once, then the terminating object is waited for"
            );
            assert_eq!(
                st.conflicts, 1,
                "the create conflicts once with the live copy"
            );
            assert_eq!(st.old["metadata"]["labels"]["tier"], "new");
            assert!(
                st.old["metadata"]["annotations"]
                    .get("example.com/dropped")
                    .is_none(),
                "an annotation removed from the manifest is gone with the new copy"
            );
            assert_eq!(
                st.old["metadata"]["annotations"]["kubernetes.io/config.hash"], "h1",
                "the republished copy carries the manifest's spec hash"
            );
            assert_eq!(
                st.old["metadata"]["annotations"]["kubernetes.io/config.source"],
                "file"
            );
            assert_eq!(st.old["spec"]["nodeName"], "n1");
            assert_eq!(st.old["metadata"]["ownerReferences"][0]["uid"], "node-uid");
        }
        for _ in 0..2 {
            assert!(
                !sync_mirrors(
                    &client,
                    &store,
                    "n1",
                    &mut mirrors,
                    &mut deleted,
                    &mut pending_del,
                    &mut logged,
                    &mut mirror_repairs,
                )
                .await
            );
        }
        let st = api.state.lock().unwrap();
        assert_eq!(st.deletes, 1, "a current mirror is never republished");
    }

    // A mirror published under the raw-byte hash an older agent issued is
    // adopted with that hash and not republished for it: the config hash is
    // agent bookkeeping, not manifest metadata (ADR 0029).
    #[test]
    fn the_legacy_config_hash_is_not_metadata_drift() {
        let mut manifest = manifest_p1();
        manifest["metadata"]["labels"] = json!({"tier": "new"});
        let api = json!({"apiVersion": "v1", "kind": "Pod",
            "metadata": {"name": "p1", "namespace": "default", "uid": "api-own",
                "labels": {"tier": "new"},
                "annotations": {"kubernetes.io/config.mirror": "new-uid",
                    "kubernetes.io/config.source": "file",
                    "kubernetes.io/config.hash": "legacy-raw-hash"}}});
        assert!(!mirror_metadata_stale(&api, &manifest));
        manifest["metadata"]["labels"] = json!({});
        assert!(mirror_metadata_stale(&api, &manifest));
    }

    #[test]
    fn the_backoff_schedule_doubles_up_to_the_cap() {
        for seed in ["a", "p-12", "n1"] {
            // base 300 ms doubling, the per-seed jitter adds at most a quarter
            for (attempts, base) in [(1, 300u64), (2, 600), (3, 1_200), (4, 2_400), (5, 4_800)] {
                let d = backoff_delay(attempts, seed);
                assert!(
                    d >= Duration::from_millis(base) && d <= Duration::from_millis(base + base / 4),
                    "backoff({attempts}, {seed}) = {d:?}, want {base}..={} ms",
                    base + base / 4
                );
            }
            let capped = backoff_delay(20, seed);
            assert!(
                capped >= Duration::from_millis(30_000) && capped <= Duration::from_millis(37_500),
                "backoff(20, {seed}) = {capped:?}, want capped at 30 s + jitter"
            );
            assert_eq!(
                backoff_delay(3, seed),
                backoff_delay(3, seed),
                "the schedule must stay repeatable for tests"
            );
        }
    }

    #[derive(Clone)]
    struct Hammer {
        state: Arc<std::sync::Mutex<HammerState>>,
    }

    struct HammerState {
        t0: std::time::Instant,
        deletes: Vec<(String, f64)>,
        posts: Vec<f64>,
        fail_deletes: bool,
        stale: Option<Value>,
    }

    fn hammer_json(code: u16, body: &Value) -> hyper::Response<http_body_util::Full<bytes::Bytes>> {
        hyper::Response::builder()
            .status(code)
            .header("content-type", "application/json")
            .body(http_body_util::Full::new(bytes::Bytes::from(
                body.to_string(),
            )))
            .unwrap()
    }

    async fn hammer_handle(
        api: Hammer,
        req: hyper::Request<hyper::body::Incoming>,
    ) -> std::io::Result<hyper::Response<http_body_util::Full<bytes::Bytes>>> {
        use http_body_util::BodyExt;
        let method = req.method().to_string();
        let path = req.uri().path().to_string();
        if let Ok(collected) = req.into_body().collect().await {
            drop(collected);
        }
        let mut st = api.state.lock().unwrap();
        let elapsed = st.t0.elapsed().as_secs_f64();
        match (method.as_str(), path.as_str()) {
            ("GET", "/api/v1/pods") => {
                let items: Vec<Value> = st.stale.iter().cloned().collect();
                Ok(hammer_json(
                    200,
                    &json!({"metadata": {"resourceVersion": "3"}, "items": items}),
                ))
            }
            ("POST", "/api/v1/namespaces/default/pods") => {
                st.posts.push(elapsed);
                Ok(hammer_json(409, &json!({"kind": "Status", "code": 409})))
            }
            ("GET", "/api/v1/namespaces/default/pods/p1") => match st.stale.clone() {
                Some(old) => Ok(hammer_json(200, &old)),
                None => Ok(hammer_json(404, &json!({"kind": "Status", "code": 404}))),
            },
            ("DELETE", p) if p.starts_with("/api/v1/namespaces/default/pods/") => {
                let pod = p["/api/v1/namespaces/default/pods/".len()..].to_string();
                st.deletes.push((pod, elapsed));
                if st.fail_deletes {
                    return Ok(hammer_json(500, &json!({"kind": "Status", "code": 500})));
                }
                Ok(hammer_json(200, &json!({"kind": "Status"})))
            }
            _ => Ok(hammer_json(200, &json!({"kind": "Status"}))),
        }
    }

    async fn serve_hammer(
        listener: tokio::net::TcpListener,
        acceptor: tokio_rustls::TlsAcceptor,
        api: Hammer,
    ) {
        loop {
            let Ok((tcp, _)) = listener.accept().await else {
                return;
            };
            let (acc, api) = (acceptor.clone(), api.clone());
            tokio::spawn(async move {
                let Ok(tls) = acc.accept(tcp).await else {
                    return;
                };
                let io = hyper_util::rt::TokioIo::new(tls);
                let svc = hyper::service::service_fn(move |req| {
                    let api = api.clone();
                    async move { hammer_handle(api, req).await }
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(io, svc)
                    .await;
            });
        }
    }

    async fn hammer_fixture(fail_deletes: bool) -> (tempfile::TempDir, Arc<Client>, Hammer) {
        let dir = tempfile::TempDir::new().unwrap();
        let pki = krab_tls::pki::ensure(dir.path(), "agent", &[]).unwrap();
        let acceptor = krab_tls::tls::acceptor(&pki).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let api = Hammer {
            state: Arc::new(std::sync::Mutex::new(HammerState {
                t0: std::time::Instant::now(),
                deletes: Vec::new(),
                posts: Vec::new(),
                fail_deletes,
                stale: None,
            })),
        };
        tokio::spawn(serve_hammer(listener, acceptor, api.clone()));
        let kc = format!(
            "apiVersion: v1\nclusters:\n- cluster:\n    certificate-authority-data: {}\n    server: https://127.0.0.1:{}\n  name: k\ncontexts:\n- context:\n    cluster: k\n    user: u\n  name: k\ncurrent-context: k\nkind: Config\nusers:\n- name: u\n  user:\n    token: test\n",
            krab_tls::b64::encode_std(pki.ca_cert_pem.as_bytes()),
            port
        );
        std::fs::write(dir.path().join("kc"), kc).unwrap();
        let client = Arc::new(Client::from_kubeconfig(&dir.path().join("kc")).unwrap());
        (dir, client, api)
    }

    fn timeline(hits: &[f64], from: f64) -> Vec<f64> {
        let mut late: Vec<f64> = hits.iter().copied().filter(|t| *t >= from).collect();
        late.sort_by(|a, b| a.total_cmp(b));
        late
    }

    fn longest_gap(times: &[f64]) -> f64 {
        times.windows(2).map(|w| w[1] - w[0]).fold(0.0f64, f64::max)
    }

    // A Lagged retention or resync can enqueue hundreds of orphan deletions
    // while the API is already degraded (5xx). Retrying every 300 ms without
    // escalation turns N orphans into a sustained N/0.3 s flood. The queue
    // must back off per entry: 0.3 s, 0.6 s, 1.2 s ...
    #[tokio::test]
    async fn a_bulk_of_failing_deletes_backs_off_instead_of_hammering_the_api() {
        let (_dir, client, api) = hammer_fixture(true).await;
        let store = MemStore::new(1 << 20, 1024);
        let handle = tokio::spawn(run(client, store.clone(), "n1".to_string(), false));
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        for i in 0..50 {
            store.put(&format!("pods/default/pod-{i}"), |_| {
                bytes::Bytes::from(
                    json!({"apiVersion": "v1", "kind": "Pod", "metadata": {
                        "name": format!("pod-{i}"), "namespace": "default", "uid": format!("u-{i}")
                    }, "spec": {"nodeName": "n1"}})
                    .to_string(),
                )
            });
        }
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        api.state.lock().unwrap().t0 = std::time::Instant::now();
        for i in 0..50 {
            store.delete(&format!("pods/default/pod-{i}"), |_, obj| {
                bytes::Bytes::copy_from_slice(obj)
            });
        }
        tokio::time::sleep(std::time::Duration::from_secs(6)).await;
        handle.abort();
        let deletes: Vec<(String, f64)> = {
            let st = api.state.lock().unwrap();
            st.deletes.clone()
        };
        assert!(
            deletes.len() < 500,
            "50 orphans with failing deletes produced {} attempts in 6 s: want escalating \
             backoff, not a full retry every 300 ms",
            deletes.len()
        );
        // The contract is per entry, not per timeline: 50 correctly backed-off
        // chains interleave into a dense merged timeline whose longest gap can
        // stay small under load. Each entry's own gaps have a hard floor — the
        // client arms the next due at response time plus the delay, and the
        // server stamps the request after it arrived — so load can only widen
        // a gap, never shrink it below the doubling schedule.
        for i in 0..50 {
            let key = format!("pod-{i}");
            let mut times: Vec<f64> = deletes
                .iter()
                .filter(|(pod, _)| *pod == key)
                .map(|(_, at)| *at)
                .collect();
            times.sort_by(|a, b| a.total_cmp(b));
            let fired = times.len();
            assert!(
                fired >= 3,
                "pod-{i} fired {fired} delete attempts in 6 s: the first retries (0.3 s, \
                 0.6 s) must land well inside the window",
            );
            for (g, win) in times.windows(2).enumerate() {
                let gap = win[1] - win[0];
                let retry_no = g + 1;
                let floor = 0.3 * 2f64.powi(g as i32) * 0.9;
                assert!(
                    gap >= floor,
                    "pod-{i} retry {retry_no} fired after {gap:.2} s, floor {floor:.2} s: \
                     each entry must double its own schedule (0.3 s, 0.6 s, 1.2 s ...), \
                     not re-fire every tick"
                );
            }
        }
    }

    // The mirror retake wake (T318) must not degrade into a hammer when the
    // conflict is permanent: POST+GET+DELETE every 300 ms on the same record
    // is ~13 req/s into a degraded API. Retries escalate 0.3, 0.6, 1.2 ...
    #[tokio::test]
    async fn a_permanent_mirror_conflict_retries_on_an_escalating_schedule() {
        let (_dir, client, api) = hammer_fixture(false).await;
        api.state.lock().unwrap().stale = Some(stale_mirror());
        let store = MemStore::new(1 << 20, 1024);
        store.put("nodes/n1", |_| {
            bytes::Bytes::from_static(br#"{"metadata": {"uid": "node-uid"}}"#)
        });
        let handle = tokio::spawn(run(client, store.clone(), "n1".to_string(), true));
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        api.state.lock().unwrap().t0 = std::time::Instant::now();
        store.put("pods/default/p1", |_| {
            bytes::Bytes::from(manifest_p1().to_string())
        });
        tokio::time::sleep(std::time::Duration::from_secs(7)).await;
        handle.abort();
        let posts: Vec<f64> = {
            let st = api.state.lock().unwrap();
            st.posts.clone()
        };
        assert!(
            posts.len() < 24,
            "a permanent mirror conflict produced {} creates in 7 s: the retake wake must \
             escalate, not retry every 300 ms",
            posts.len()
        );
        let late = timeline(&posts, 2.0);
        let gap = longest_gap(&late);
        assert!(
            gap > 1.0,
            "late conflict retries stayed ~300 ms apart (longest gap {gap:.2} s): want the \
             escalating schedule"
        );
    }
}
