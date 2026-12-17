use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use crate::util;
use krab_runtime::policy::dns_label;
use krab_store::MemStore;

pub const STATIC_SOURCE: &str = "static";
const SOURCE_PTR: &str = "/metadata/annotations/krab.io~1source";
const HASH_PTR: &str = "/metadata/annotations/krab.io~1static-hash";
const HASH_RAW_PTR: &str = "/metadata/annotations/krab.io~1static-hash-raw";
const PATH_PTR: &str = "/metadata/annotations/krab.io~1static-path";
const SCAN_EVERY: Duration = Duration::from_secs(2);
const MAX_MANIFEST_BYTES: u64 = 1024 * 1024;

#[derive(Debug, Clone)]
pub struct StaticPod {
    pub path: PathBuf,
    pub uid: String,
    pub hash: u128,
    pub raw_hash: u128,
    pub pod: Value,
}

#[derive(Debug)]
pub struct LoadError {
    pub path: PathBuf,
    pub message: String,
}

fn fnv1a128(bytes: &[u8]) -> u128 {
    const PRIME: u128 = 0x0000_0100_0000_0000_0000_0000_0000_013b;
    let mut h: u128 = 0x6bc1_afe5_d78f_763a_863f_df00_40ab_b97a;
    for b in bytes {
        h ^= *b as u128;
        h = h.wrapping_mul(PRIME);
    }
    h
}

/// The content hash kubelet's `hashConfig` counterpart: FNV-1a over the JSON
/// encoding of the Pod spec with object keys sorted, so comments, key order,
/// whitespace, the file format and the manifest's own status block leave it
/// alone and only a real spec edit moves it.
fn content_hash(pod: &Value) -> u128 {
    let mut buf = Vec::new();
    write_canonical(&pod["spec"], &mut buf);
    fnv1a128(&buf)
}

fn write_canonical(value: &Value, out: &mut Vec<u8>) {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort_unstable();
            out.push(b'{');
            for (i, key) in keys.iter().enumerate() {
                if i > 0 {
                    out.push(b',');
                }
                out.extend(serde_json::to_vec(key).unwrap_or_default());
                out.push(b':');
                write_canonical(&map[*key], out);
            }
            out.push(b'}');
        }
        Value::Array(items) => {
            out.push(b'[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(b',');
                }
                write_canonical(item, out);
            }
            out.push(b']');
        }
        other => out.extend(serde_json::to_vec(other).unwrap_or_default()),
    }
}

fn uuid_from(h: u128) -> String {
    let h = (h & !(0xFu128 << 76)) | (0x5u128 << 76);
    let h = (h & !(0xFu128 << 60)) | (0xAu128 << 60);
    let s = format!("{h:032x}");
    format!(
        "{}-{}-{}-{}-{}",
        &s[0..8],
        &s[8..12],
        &s[12..16],
        &s[16..20],
        &s[20..32]
    )
}

fn parse_manifest(path: &Path) -> Result<(Value, Vec<u8>), String> {
    let file = fs::File::open(path).map_err(|e| format!("read failed: {e}"))?;
    let size = file
        .metadata()
        .map_err(|e| format!("read failed: {e}"))?
        .len();
    let too_large = || format!("manifest exceeds {MAX_MANIFEST_BYTES} bytes");
    if size > MAX_MANIFEST_BYTES {
        return Err(too_large());
    }
    let mut raw = Vec::with_capacity(size as usize + 1);
    file.take(MAX_MANIFEST_BYTES + 1)
        .read_to_end(&mut raw)
        .map_err(|e| format!("read failed: {e}"))?;
    if raw.len() as u64 > MAX_MANIFEST_BYTES {
        return Err(too_large());
    }
    let is_json = path.extension().map(|e| e == "json").unwrap_or(false);
    let pod = if is_json {
        serde_json::from_slice(&raw).map_err(|e| format!("invalid JSON: {e}"))
    } else {
        serde_norway::from_slice(&raw).map_err(|e| format!("invalid YAML: {e}"))
    }?;
    Ok((pod, raw))
}

fn validate_pod(pod: &Value, path: &Path) -> Result<(), String> {
    let name = pod["metadata"]["name"].as_str().unwrap_or_default();
    if name.is_empty() {
        return Err("metadata.name is required".to_string());
    }
    if !dns_label(name) {
        return Err(format!("metadata.name \"{name}\" is not a valid DNS label"));
    }
    let file_stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default();
    if file_stem != name {
        return Err(format!(
            "file name \"{file_stem}\" must match metadata.name \"{name}\""
        ));
    }
    if let Some(ns) = pod["metadata"]["namespace"].as_str()
        && !ns.is_empty()
        && !dns_label(ns)
    {
        return Err(format!(
            "metadata.namespace \"{ns}\" is not a valid DNS label"
        ));
    }
    if pod["apiVersion"].as_str() != Some("v1") || pod["kind"].as_str() != Some("Pod") {
        return Err("manifest must be a v1 Pod".to_string());
    }
    match pod["spec"]["restartPolicy"].as_str() {
        None | Some("Always") | Some("OnFailure") => {}
        Some("Never") => {
            return Err(
                "static pod's restartPolicy \"Never\" is not supported, use \"Always\"".to_string(),
            );
        }
        Some(other) => return Err(format!("invalid restartPolicy \"{other}\"")),
    }
    let mut names: Vec<String> = Vec::new();
    for key in ["containers", "initContainers"] {
        let list = pod["spec"][key].as_array();
        if key == "containers" && list.as_ref().map(|l| l.is_empty()).unwrap_or(true) {
            return Err("spec.containers must not be empty".to_string());
        }
        for c in list.into_iter().flatten() {
            let cname = c["name"].as_str().unwrap_or_default();
            if cname.is_empty() || !dns_label(cname) {
                return Err(format!("{key} entry has an invalid name"));
            }
            if key == "containers" && c["image"].as_str().unwrap_or_default().is_empty() {
                return Err(format!("container \"{cname}\" has no image"));
            }
            if names.iter().any(|n| n == cname) {
                return Err(format!(
                    "container name \"{cname}\" is not unique in the pod"
                ));
            }
            names.push(cname.to_string());
        }
    }
    Ok(())
}

fn load_one(path: &Path, node_name: &str) -> Result<StaticPod, String> {
    let (mut pod, raw) = parse_manifest(path)?;
    validate_pod(&pod, path)?;
    if let Some(obj) = pod.as_object_mut() {
        obj.remove("status");
    }
    let ns = {
        let n = pod["metadata"]["namespace"].as_str().unwrap_or_default();
        if n.is_empty() {
            "default".to_string()
        } else {
            n.to_string()
        }
    };
    let hash = content_hash(&pod);
    let raw_hash = fnv1a128(&raw);
    let name = pod["metadata"]["name"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let uid = uuid_from(fnv1a128(
        format!("{node_name}\0{ns}/{name}\0{}", path.display()).as_bytes(),
    ));
    pod["metadata"]["namespace"] = Value::from(ns);
    pod["metadata"]["uid"] = Value::from(uid.clone());
    pod["spec"]["nodeName"] = Value::from(node_name);
    Ok(StaticPod {
        path: path.to_path_buf(),
        uid,
        hash,
        raw_hash,
        pod,
    })
}

fn list_manifests(dir: &Path) -> Result<BTreeMap<String, PathBuf>, std::io::Error> {
    let mut files: BTreeMap<String, PathBuf> = BTreeMap::new();
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(files),
        Err(error) => return Err(error),
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let ext_ok = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| matches!(e.to_ascii_lowercase().as_str(), "yaml" | "yml" | "json"))
            .unwrap_or(false);
        if ext_ok {
            files.insert(
                path.file_name().unwrap().to_string_lossy().into_owned(),
                path,
            );
        }
    }
    Ok(files)
}

pub fn load_static_pods(dir: &Path, node_name: &str) -> (Vec<StaticPod>, Vec<LoadError>) {
    let files = list_manifests(dir).unwrap_or_default();
    let mut pods = Vec::new();
    let mut errors = Vec::new();
    for (_, path) in files {
        match load_one(&path, node_name) {
            Ok(p) => pods.push(p),
            Err(message) => errors.push(LoadError { path, message }),
        }
    }
    (pods, errors)
}

pub fn is_static(pod: &Value) -> bool {
    util::s(pod, SOURCE_PTR) == STATIC_SOURCE
}

pub const MIRROR_UID_PTR: &str = "/metadata/annotations/kubernetes.io~1config.mirror";
pub const MIRROR_SOURCE_PTR: &str = "/metadata/annotations/kubernetes.io~1config.source";
pub const MIRROR_HASH_PTR: &str = "/metadata/annotations/kubernetes.io~1config.hash";

/// The content hash of the manifest's spec, carried by the store object and
/// published on the mirror Pod as `kubernetes.io/config.hash`.
pub fn static_hash(pod: &Value) -> &str {
    util::s(pod, HASH_PTR)
}

/// The manifest's hash over the raw file bytes, computed by agents before the
/// spec became the hash input. A mirror published with it is still adopted.
pub fn static_hash_raw(pod: &Value) -> &str {
    util::s(pod, HASH_RAW_PTR)
}

/// True when `kubernetes.io/config.hash` on a mirror was issued by this very
/// manifest: either its current spec hash or the raw-byte hash an older agent
/// published for the file as it stands now. A real spec edit moves both, so a
/// mirror from before the spec hash still gets adopted until its first edit.
pub fn hash_matches(live: &Value, published: &str) -> bool {
    published == static_hash(live) || published == static_hash_raw(live)
}

/// True for API-side mirror Pods. kubelet and krab both mark mirrors with
/// `kubernetes.io/config.mirror`, so the agent never admits one back from the
/// API: the manifest file owns the Pod.
pub fn is_mirror(pod: &Value) -> bool {
    !util::s(pod, MIRROR_UID_PTR).is_empty()
}

pub fn mirror_uid(pod: &Value) -> &str {
    util::s(pod, MIRROR_UID_PTR)
}

fn store_key(pod: &Value) -> String {
    format!("pods/{}/{}", util::ns(pod), util::name(pod))
}

fn stamp(sp: &StaticPod) -> Value {
    let mut pod = sp.pod.clone();
    let a = &mut pod["metadata"]["annotations"];
    if !a.is_object() {
        *a = json!({});
    }
    let a = a.as_object_mut().unwrap();
    a.insert("krab.io/source".into(), json!(STATIC_SOURCE));
    a.insert(
        "krab.io/static-hash".into(),
        json!(format!("{:032x}", sp.hash)),
    );
    a.insert(
        "krab.io/static-hash-raw".into(),
        json!(format!("{:032x}", sp.raw_hash)),
    );
    a.insert(
        "krab.io/static-path".into(),
        json!(sp.path.display().to_string()),
    );
    pod
}

/// True when the manifest's own metadata (labels, annotations outside the
/// krab.io namespace) differs from what the store object carries. The stamps
/// under krab.io are agent-owned bookkeeping, not manifest metadata.
fn manifest_metadata_edited(cur: &Value, sp: &StaticPod) -> bool {
    let map = |v: &Value| match v {
        Value::Object(m) => m.clone(),
        _ => serde_json::Map::new(),
    };
    if map(&cur["metadata"]["labels"]) != map(&sp.pod["metadata"]["labels"]) {
        return true;
    }
    let mut mine = map(&cur["metadata"]["annotations"]);
    mine.retain(|k, _| !k.starts_with("krab.io/"));
    let mut theirs = map(&sp.pod["metadata"]["annotations"]);
    theirs.retain(|k, _| !k.starts_with("krab.io/"));
    mine != theirs
}

/// Reconcile the manifest directory into the local store. Static Pods own
/// their store key: a manifest replaces an API Pod of the same namespace and
/// name, as kubelet rejects colliding API Pods. A manifest that exists but
/// does not parse keeps its last valid object; removing the file deletes it,
/// while a directory that merely cannot be scanned changes nothing. A spec
/// edit to a manifest of a Pod that already reached a terminal phase
/// recreates the store object, so the next worker starts fresh like under
/// kubelet; a labels or annotations edit follows into the object in place.
/// When several files claim the same namespace and name the last one in
/// sorted file-name order owns the Pod, as in kubelet's file source.
pub fn sync_store(store: &MemStore, dir: &Path, node_name: &str) -> Vec<LoadError> {
    let files = match list_manifests(dir) {
        Ok(files) => files,
        Err(error) => {
            return vec![LoadError {
                path: dir.to_path_buf(),
                message: format!("manifest directory is not readable: {error}"),
            }];
        }
    };
    let mut loaded = Vec::new();
    let mut errors = Vec::new();
    for (_, path) in files {
        match load_one(&path, node_name) {
            Ok(p) => loaded.push(p),
            Err(message) => errors.push(LoadError { path, message }),
        }
    }
    let mut by_key: BTreeMap<String, &StaticPod> = BTreeMap::new();
    for sp in &loaded {
        let key = store_key(&sp.pod);
        // kubelet's file source replaces its store with the files in sorted
        // name order, so a later file owns the Pod and the earlier one is
        // superseded; its path takes the report.
        if let Some(loser) = by_key.insert(key.clone(), sp) {
            errors.push(LoadError {
                path: loser.path.clone(),
                message: format!(
                    "duplicate manifest for pod {key}, superseded by {}",
                    sp.path.display()
                ),
            });
        }
    }
    for (key, pod) in util::list(store, "pods/") {
        if !is_static(&pod) {
            continue;
        }
        if by_key.get(&key).is_some_and(|sp| sp.uid == util::uid(&pod)) {
            continue;
        }
        let path = util::s(&pod, PATH_PTR);
        if path.is_empty() {
            util::delete(store, &key);
            continue;
        }
        match fs::metadata(path) {
            Ok(meta) if meta.is_file() => {}
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => continue,
            _ => {
                util::delete(store, &key);
                continue;
            }
        }
        let moved = loaded
            .iter()
            .any(|sp| sp.path == Path::new(&path) && store_key(&sp.pod) != key);
        if moved {
            util::delete(store, &key);
        }
    }
    for (key, sp) in by_key {
        let hash = format!("{:032x}", sp.hash);
        match util::get(store, &key) {
            Some(cur) if is_static(&cur) && util::uid(&cur) == sp.uid => {
                let spec_edited = util::s(&cur, HASH_PTR) != hash;
                if !spec_edited && !manifest_metadata_edited(&cur, sp) {
                    continue;
                }
                if spec_edited && matches!(util::s(&cur, "/status/phase"), "Failed" | "Succeeded") {
                    util::delete(store, &key);
                    util::create(store, &key, stamp(sp));
                    continue;
                }
                // kubelet counts a labels or annotations edit as a new config
                // and restarts the Pod; krab keeps the containers and lets the
                // object's manifest-owned metadata follow the file in place.
                let manifest = stamp(sp);
                util::update(store, &key, |p| {
                    if util::uid(p) != sp.uid {
                        return false;
                    }
                    let edited_spec = util::s(p, HASH_PTR) != hash;
                    let before = p.clone();
                    if edited_spec {
                        p["spec"] = manifest["spec"].clone();
                    }
                    p["metadata"]["labels"] = manifest["metadata"]["labels"].clone();
                    let mut annotations = manifest["metadata"]["annotations"]
                        .as_object()
                        .cloned()
                        .unwrap_or_default();
                    if !edited_spec {
                        // A metadata-only edit leaves the stored hashes alone:
                        // the raw-file hash is what keeps a mirror an older
                        // agent published adopted (ADR 0029).
                        if let Some(current) = p["metadata"]["annotations"].as_object() {
                            for (key, value) in current {
                                if key.starts_with("krab.io/") {
                                    annotations.insert(key.clone(), value.clone());
                                }
                            }
                        }
                    }
                    p["metadata"]["annotations"] = Value::Object(annotations);
                    *p != before
                });
            }
            Some(cur) => {
                if !is_static(&cur) {
                    eprintln!(
                        "krab: static Pod {key} takes the key from the API pod uid {}",
                        util::uid(&cur)
                    );
                }
                util::delete(store, &key);
                util::create(store, &key, stamp(sp));
            }
            None => {
                util::create(store, &key, stamp(sp));
            }
        }
    }
    errors
}

pub async fn scan_loop(store: Arc<MemStore>, dir: PathBuf, node_name: String) {
    let mut tick = tokio::time::interval(SCAN_EVERY);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut reported: Vec<String> = Vec::new();
    loop {
        tick.tick().await;
        let msgs: Vec<String> = sync_store(&store, &dir, &node_name)
            .iter()
            .map(|e| format!("{}: {}", e.path.display(), e.message))
            .collect();
        if msgs != reported {
            for m in &msgs {
                eprintln!("krab: static manifest: {m}");
            }
            reported = msgs;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("krab-staticpods-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn write(d: &Path, name: &str, body: &str) -> PathBuf {
        let p = d.join(name);
        fs::write(&p, body).unwrap();
        p
    }

    fn good_pod(name: &str) -> Value {
        json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {"name": name},
            "spec": {"containers": [{"name": "c", "image": "busybox:1.37"}]}
        })
    }

    #[test]
    fn loads_yaml_and_json_in_stable_order() {
        let d = tmp("load");
        write(
            &d,
            "bbb.yaml",
            &serde_norway::to_string(&good_pod("bbb")).unwrap(),
        );
        write(
            &d,
            "aaa.json",
            &serde_json::to_string(&good_pod("aaa")).unwrap(),
        );
        write(&d, "notes.txt", "not a manifest");
        let (mut pods, errors) = load_static_pods(&d, "node-a");
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(pods.len(), 2);
        pods.sort_by(|a, b| {
            a.pod["metadata"]["name"]
                .as_str()
                .cmp(&b.pod["metadata"]["name"].as_str())
        });
        assert_eq!(pods[0].pod["metadata"]["name"], "aaa");
        assert_eq!(pods[1].pod["metadata"]["name"], "bbb");
        assert_eq!(pods[0].pod["metadata"]["namespace"], "default");
        assert_eq!(pods[0].pod["spec"]["nodeName"], "node-a");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn uid_is_deterministic_and_node_bound() {
        let d = tmp("uid");
        write(
            &d,
            "eth0.yaml",
            &serde_norway::to_string(&good_pod("eth0")).unwrap(),
        );
        let a = load_static_pods(&d, "node-a");
        let b = load_static_pods(&d, "node-a");
        let c = load_static_pods(&d, "node-b");
        assert!(a.1.is_empty());
        assert_eq!(a.0[0].uid, b.0[0].uid);
        assert_ne!(a.0[0].uid, c.0[0].uid);
        let uid = a.0[0].uid.clone();
        assert_eq!(uid.len(), 36);
        assert_eq!(&uid[14..15], "5");
        assert!(matches!(&uid[19..20], "8" | "9" | "a" | "b"));
        assert_eq!(a.0[0].pod["metadata"]["uid"], uid.as_str());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn content_hash_tracks_edits() {
        let d = tmp("hash");
        let p = write(
            &d,
            "x.yaml",
            &serde_norway::to_string(&good_pod("x")).unwrap(),
        );
        let (pods, _) = load_static_pods(&d, "node-a");
        let h1 = pods[0].hash;
        fs::write(
            &p,
            serde_norway::to_string(&json!({
                "apiVersion": "v1",
                "kind": "Pod",
                "metadata": {"name": "x"},
                "spec": {"containers": [{"name": "c", "image": "alpine:3"}]}
            }))
            .unwrap(),
        )
        .unwrap();
        let (pods, _) = load_static_pods(&d, "node-a");
        assert_ne!(h1, pods[0].hash);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn spec_edits_move_the_hash_and_formatting_edits_do_not() {
        let d = tmp("hash-style");
        let p = write(
            &d,
            "x.yaml",
            &serde_norway::to_string(&good_pod("x")).unwrap(),
        );
        let (pods, _) = load_static_pods(&d, "node-a");
        let h1 = pods[0].hash;
        fs::write(
            &p,
            "# tuned by ops\napiVersion: v1\nspec:\n  containers:\n  - image: busybox:1.37 \n    name: c\nkind: Pod\nmetadata:\n  name: x\nstatus:\n  phase: Running\n",
        )
        .unwrap();
        let (pods, _) = load_static_pods(&d, "node-a");
        assert_eq!(
            h1, pods[0].hash,
            "a comment and layout-only edit must not recreate the Pod"
        );
        fs::write(
            &p,
            serde_json::to_string(&json!({
                "apiVersion": "v1",
                "kind": "Pod",
                "metadata": {"name": "x"},
                "spec": {"containers": [{"name": "c", "image": "alpine:3"}]}
            }))
            .unwrap(),
        )
        .unwrap();
        let (pods, _) = load_static_pods(&d, "node-a");
        assert_ne!(h1, pods[0].hash, "a spec edit must move the hash");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_comment_edit_leaves_the_store_object_untouched() {
        let d = tmp("hash-store");
        write(
            &d,
            "a.yaml",
            &serde_norway::to_string(&good_pod("a")).unwrap(),
        );
        let store = MemStore::new(1 << 22, 1024);
        assert!(sync_store(&store, &d, "node-a").is_empty());
        let before = util::get(&store, "pods/default/a").unwrap();
        assert_eq!(
            util::s(&before, HASH_RAW_PTR).len(),
            32,
            "the raw-file hash is carried for mirrors an older agent published"
        );
        write(
            &d,
            "a.yaml",
            "# ops notes\nstatus:\n  phase: Running\napiVersion: v1\nkind: Pod\nmetadata:\n  name: a\nspec:\n  containers:\n  - image: busybox:1.37\n    name: c\n",
        );
        assert!(sync_store(&store, &d, "node-a").is_empty());
        assert_eq!(
            util::get(&store, "pods/default/a").unwrap(),
            before,
            "a comment edit must not touch the store object"
        );
        write(
            &d,
            "a.yaml",
            &serde_norway::to_string(&json!({
                "apiVersion": "v1",
                "kind": "Pod",
                "metadata": {"name": "a"},
                "spec": {"containers": [{"name": "c", "image": "alpine:3"}]}
            }))
            .unwrap(),
        );
        assert!(sync_store(&store, &d, "node-a").is_empty());
        let after = util::get(&store, "pods/default/a").unwrap();
        assert_ne!(util::s(&after, HASH_PTR), util::s(&before, HASH_PTR));
        assert_ne!(
            util::s(&after, HASH_RAW_PTR),
            util::s(&before, HASH_RAW_PTR)
        );
        fs::remove_dir_all(d).unwrap();
    }

    // kubelet counts a labels or annotations edit as a new config and restarts
    // the Pod; krab lets the manifest-owned metadata follow the file in place,
    // keeps the status and the agent's own annotations, and leaves the stored
    // raw hash alone so legacy mirror adoption survives (ADR 0029).
    #[test]
    fn a_metadata_only_edit_follows_the_manifest_in_place() {
        let d = tmp("meta-edit");
        let mut pod = good_pod("a");
        pod["metadata"]["labels"] = json!({"tier": "old"});
        pod["metadata"]["annotations"] = json!({"example.com/dropped": "1"});
        write(&d, "a.yaml", &serde_norway::to_string(&pod).unwrap());
        let store = MemStore::new(1 << 22, 1024);
        assert!(sync_store(&store, &d, "node-a").is_empty());
        let before = util::get(&store, "pods/default/a").unwrap();
        util::update(&store, "pods/default/a", |p| {
            p["status"]["phase"] = json!("Running");
            p["metadata"]["annotations"]["krab.io/evict"] = json!("pressure");
            true
        });

        pod["metadata"]["labels"] = json!({"tier": "new"});
        pod["metadata"]["annotations"] = json!({"example.com/added": "2"});
        write(&d, "a.yaml", &serde_norway::to_string(&pod).unwrap());
        assert!(sync_store(&store, &d, "node-a").is_empty());
        let after = util::get(&store, "pods/default/a").unwrap();
        assert_eq!(util::uid(&after), util::uid(&before), "same uid");
        assert_eq!(static_hash(&after), static_hash(&before));
        assert_eq!(
            util::s(&after, HASH_RAW_PTR),
            util::s(&before, HASH_RAW_PTR),
            "the stored raw hash stays: it keeps a mirror an older agent published adopted"
        );
        assert_eq!(after["status"]["phase"], "Running", "status survives");
        assert_eq!(after["spec"], before["spec"], "spec survives");
        assert_eq!(after["metadata"]["labels"]["tier"], "new");
        let anns = &after["metadata"]["annotations"];
        assert!(
            anns.get("example.com/dropped").is_none(),
            "the manifest owns its annotations both ways"
        );
        assert_eq!(anns["example.com/added"], "2");
        assert_eq!(
            anns["krab.io/evict"], "pressure",
            "agent annotations survive"
        );
        fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn oversized_manifest_preserves_the_last_valid_pod_without_blocking_others() {
        let d = tmp("manifest-limit");
        let mut body = serde_json::to_string(&good_pod("a")).unwrap();
        body.extend(std::iter::repeat_n(
            ' ',
            MAX_MANIFEST_BYTES as usize - body.len(),
        ));
        let path = write(&d, "a.json", &body);
        let store = MemStore::new(1 << 22, 1024);
        assert!(sync_store(&store, &d, "node-a").is_empty());
        let previous = util::get(&store, "pods/default/a").unwrap();

        body.push(' ');
        fs::write(&path, &body).unwrap();
        write(&d, "b.json", &good_pod("b").to_string());
        let errors = sync_store(&store, &d, "node-a");
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert_eq!(errors[0].path, path);
        assert_eq!(errors[0].message, "manifest exceeds 1048576 bytes");
        assert_eq!(util::get(&store, "pods/default/a"), Some(previous.clone()));
        assert!(util::get(&store, "pods/default/b").is_some());

        fs::write(&path, good_pod("a").to_string()).unwrap();
        assert!(sync_store(&store, &d, "node-a").is_empty());
        let recovered = util::get(&store, "pods/default/a").unwrap();
        assert_eq!(util::uid(&recovered), util::uid(&previous));
        assert_eq!(
            static_hash(&recovered),
            static_hash(&previous),
            "dropping the padding must not recreate the Pod"
        );
        fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn rejects_bad_manifests_without_blocking_good_ones() {
        let d = tmp("bad");
        write(
            &d,
            "ok.yaml",
            &serde_norway::to_string(&good_pod("ok")).unwrap(),
        );
        write(
            &d,
            "deployment.yaml",
            &serde_norway::to_string(&json!({"apiVersion": "apps/v1", "kind": "Deployment", "metadata": {"name": "deployment"}})).unwrap(),
        );
        let mut never = good_pod("never");
        never["spec"]["restartPolicy"] = json!("Never");
        write(&d, "never.yaml", &serde_norway::to_string(&never).unwrap());
        let mut empty = good_pod("empty");
        empty["spec"]["containers"] = json!([]);
        write(&d, "empty.yaml", &serde_norway::to_string(&empty).unwrap());
        let mut dup = good_pod("dup");
        dup["spec"]["containers"] = json!([
            {"name": "c", "image": "a"},
            {"name": "c", "image": "b"}
        ]);
        write(&d, "dup.yaml", &serde_norway::to_string(&dup).unwrap());
        write(&d, "broken.yaml", "not: [valid: yaml");
        let (pods, errors) = load_static_pods(&d, "node-a");
        assert_eq!(pods.len(), 1);
        assert_eq!(pods[0].pod["metadata"]["name"], "ok");
        let msgs: Vec<String> = errors
            .iter()
            .map(|e| {
                format!(
                    "{}: {}",
                    e.path.file_name().unwrap().to_str().unwrap(),
                    e.message
                )
            })
            .collect();
        assert!(
            msgs.iter()
                .any(|m| m.starts_with("deployment.yaml:") && m.contains("v1 Pod")),
            "{msgs:?}"
        );
        assert!(msgs.iter().any(|m| m.contains("Never")), "{msgs:?}");
        assert!(
            msgs.iter()
                .any(|m| m.contains("containers must not be empty")),
            "{msgs:?}"
        );
        assert!(msgs.iter().any(|m| m.contains("not unique")), "{msgs:?}");
        assert!(
            msgs.iter().any(|m| m.starts_with("broken.yaml:")),
            "{msgs:?}"
        );
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn file_stem_must_match_pod_name() {
        let d = tmp("stem");
        write(
            &d,
            "other.yaml",
            &serde_norway::to_string(&good_pod("right")).unwrap(),
        );
        let (pods, errors) = load_static_pods(&d, "node-a");
        assert!(pods.is_empty());
        assert!(errors[0].message.contains("must match metadata.name"));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn strips_a_status_carried_by_the_manifest() {
        let d = tmp("strip-status");
        let mut pod = good_pod("a");
        pod["status"] = json!({"phase": "Succeeded", "startTime": "2026-01-01T00:00:00Z"});
        write(&d, "a.yaml", &serde_norway::to_string(&pod).unwrap());
        let (pods, errors) = load_static_pods(&d, "node-a");
        assert!(errors.is_empty(), "{errors:?}");
        assert!(pods[0].pod.get("status").is_none());
        let store = MemStore::new(1 << 22, 1024);
        sync_store(&store, &d, "node-a");
        let stored = util::get(&store, "pods/default/a").expect("static pod");
        assert!(stored["status"]["phase"].is_null());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn an_unreadable_manifest_directory_changes_nothing() {
        let d = tmp("unreadable");
        write(
            &d,
            "a.yaml",
            &serde_norway::to_string(&good_pod("a")).unwrap(),
        );
        let store = MemStore::new(1 << 22, 1024);
        sync_store(&store, &d, "node-a");
        assert!(util::get(&store, "pods/default/a").is_some());
        let body = fs::read(d.join("a.yaml")).unwrap();
        fs::remove_dir_all(&d).unwrap();
        fs::write(&d, "not a directory").unwrap();
        let errors = sync_store(&store, &d, "node-a");
        assert!(
            errors.iter().any(|e| e.message.contains("not readable")),
            "{errors:?}"
        );
        assert!(
            util::get(&store, "pods/default/a").is_some(),
            "a directory that cannot be scanned is not an empty directory"
        );
        fs::remove_file(&d).unwrap();
        fs::create_dir_all(&d).unwrap();
        sync_store(&store, &d, "node-a");
        assert!(
            util::get(&store, "pods/default/a").is_none(),
            "an empty directory still deletes the Pods"
        );
        fs::write(d.join("a.yaml"), &body).unwrap();
        sync_store(&store, &d, "node-a");
        assert!(util::get(&store, "pods/default/a").is_some());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn an_edited_namespace_replaces_the_old_store_key() {
        let d = tmp("ns-edit");
        write(
            &d,
            "a.yaml",
            &serde_norway::to_string(&good_pod("a")).unwrap(),
        );
        let store = MemStore::new(1 << 22, 1024);
        sync_store(&store, &d, "node-a");
        write(
            &d,
            "a.yaml",
            &serde_norway::to_string(&json!({
                "apiVersion": "v1",
                "kind": "Pod",
                "metadata": {"name": "a", "namespace": "kube-system"},
                "spec": {"containers": [{"name": "c", "image": "busybox:1.37"}]}
            }))
            .unwrap(),
        );
        sync_store(&store, &d, "node-a");
        let keys: Vec<String> = util::list(&store, "pods/")
            .iter()
            .map(|(k, _)| k.clone())
            .collect();
        assert_eq!(keys, vec!["pods/kube-system/a".to_string()]);
        write(
            &d,
            "a.yaml",
            &serde_norway::to_string(&good_pod("a")).unwrap(),
        );
        sync_store(&store, &d, "node-a");
        let keys: Vec<String> = util::list(&store, "pods/")
            .iter()
            .map(|(k, _)| k.clone())
            .collect();
        assert_eq!(keys, vec!["pods/default/a".to_string()]);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn an_edit_after_a_terminal_phase_restarts_the_pod() {
        let d = tmp("terminal-edit");
        write(
            &d,
            "a.yaml",
            &serde_norway::to_string(&good_pod("a")).unwrap(),
        );
        let store = MemStore::new(1 << 22, 1024);
        sync_store(&store, &d, "node-a");
        let uid = util::uid(&util::get(&store, "pods/default/a").unwrap()).to_string();
        util::update(&store, "pods/default/a", |p| {
            p["status"]["phase"] = json!("Failed");
            p["status"]["reason"] = json!("UnexpectedAdmissionError");
            true
        });
        write(
            &d,
            "a.yaml",
            &serde_norway::to_string(&json!({
                "apiVersion": "v1",
                "kind": "Pod",
                "metadata": {"name": "a"},
                "spec": {"containers": [{"name": "c", "image": "alpine:3"}]}
            }))
            .unwrap(),
        );
        sync_store(&store, &d, "node-a");
        let edited = util::get(&store, "pods/default/a").unwrap();
        assert_eq!(edited["spec"]["containers"][0]["image"], "alpine:3");
        assert!(
            edited["status"].get("phase").is_none(),
            "an edit over a terminal phase starts the status fresh, like a recreated Pod"
        );
        assert_eq!(util::uid(&edited), uid, "the Pod keeps its identity");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn sync_injects_edits_and_removes() {
        let d = tmp("sync");
        let p = write(
            &d,
            "a.yaml",
            &serde_norway::to_string(&good_pod("a")).unwrap(),
        );
        let store = MemStore::new(1 << 22, 1024);
        sync_store(&store, &d, "node-a");
        let (sp, _) = load_static_pods(&d, "node-a");
        let pod = util::get(&store, "pods/default/a").expect("static pod");
        assert!(is_static(&pod));
        assert_eq!(pod["metadata"]["uid"], sp[0].uid.as_str());
        assert_eq!(pod["spec"]["nodeName"], "node-a");
        assert_eq!(
            util::s(&pod, HASH_PTR),
            format!("{:032x}", sp[0].hash),
            "hash annotation"
        );
        assert!(!pod["metadata"]["creationTimestamp"].is_null());
        let rev = pod["metadata"]["resourceVersion"].clone();
        sync_store(&store, &d, "node-a");
        assert_eq!(
            util::get(&store, "pods/default/a").unwrap()["metadata"]["resourceVersion"],
            rev,
            "an unchanged manifest must not touch the store"
        );
        util::update(&store, "pods/default/a", |p| {
            p["status"]["phase"] = json!("Running");
            true
        });
        write(
            &d,
            "a.yaml",
            &serde_norway::to_string(&json!({
                "apiVersion": "v1",
                "kind": "Pod",
                "metadata": {"name": "a"},
                "spec": {"containers": [{"name": "c", "image": "alpine:3"}]}
            }))
            .unwrap(),
        );
        sync_store(&store, &d, "node-a");
        let edited = util::get(&store, "pods/default/a").unwrap();
        assert_eq!(edited["spec"]["containers"][0]["image"], "alpine:3");
        assert_eq!(
            edited["status"]["phase"], "Running",
            "status survives edits"
        );
        assert_eq!(
            edited["metadata"]["uid"],
            sp[0].uid.as_str(),
            "uid survives edits"
        );
        write(&d, "a.yaml", "not: [valid: yaml");
        let errors = sync_store(&store, &d, "node-a");
        assert!(errors.iter().any(|e| e.message.contains("invalid YAML")));
        assert_eq!(
            util::get(&store, "pods/default/a").unwrap()["spec"]["containers"][0]["image"],
            "alpine:3",
            "the last valid parse stays authoritative"
        );
        fs::remove_file(&p).unwrap();
        sync_store(&store, &d, "node-a");
        assert!(util::get(&store, "pods/default/a").is_none());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn sync_takes_the_key_from_a_colliding_api_pod() {
        let d = tmp("collision");
        write(
            &d,
            "a.yaml",
            &serde_norway::to_string(&good_pod("a")).unwrap(),
        );
        let store = MemStore::new(1 << 22, 1024);
        util::create(
            &store,
            "pods/default/a",
            json!({"apiVersion": "v1", "kind": "Pod",
                "metadata": {"name": "a", "namespace": "default", "uid": "api-uid"},
                "spec": {"nodeName": "node-a", "containers": [{"name": "c", "image": "api:1"}]}}),
        );
        sync_store(&store, &d, "node-a");
        let pod = util::get(&store, "pods/default/a").expect("static pod");
        assert!(is_static(&pod));
        assert_ne!(util::uid(&pod), "api-uid");
        let rev = pod["metadata"]["resourceVersion"].clone();
        sync_store(&store, &d, "node-a");
        assert_eq!(
            util::get(&store, "pods/default/a").unwrap()["metadata"]["resourceVersion"],
            rev
        );
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn sync_duplicate_manifests_let_the_last_file_own_the_pod() {
        let d = tmp("dupes");
        write(
            &d,
            "a.json",
            &serde_json::to_string(&good_pod("a")).unwrap(),
        );
        let mut later = good_pod("a");
        later["spec"]["containers"][0]["image"] = json!("busybox:1.36");
        write(&d, "a.yaml", &serde_norway::to_string(&later).unwrap());
        let store = MemStore::new(1 << 22, 1024);
        let errors = sync_store(&store, &d, "node-a");
        assert_eq!(util::list(&store, "pods/").len(), 1);
        let pod = util::list(&store, "pods/")[0].1.clone();
        assert_eq!(pod["spec"]["containers"][0]["image"], json!("busybox:1.36"));
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].path.file_name().unwrap(), "a.json");
        assert!(errors[0].message.contains("duplicate manifest"));
        assert!(errors[0].message.contains("a.yaml"));
        // The winner keeps owning the pod across further scans.
        let errors = sync_store(&store, &d, "node-a");
        assert_eq!(errors.len(), 1);
        assert_eq!(
            util::list(&store, "pods/")[0].1["spec"]["containers"][0]["image"],
            json!("busybox:1.36")
        );
        // Removing the winner hands the pod back to the surviving file.
        fs::remove_file(d.join("a.yaml")).unwrap();
        let errors = sync_store(&store, &d, "node-a");
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(
            util::list(&store, "pods/")[0].1["spec"]["containers"][0]["image"],
            json!("busybox:1.37")
        );
        let _ = fs::remove_dir_all(&d);
    }

    #[tokio::test(start_paused = true)]
    async fn static_manifest_runs_and_stops_with_the_file() {
        let d = tmp("e2e");
        write(
            &d,
            "a.yaml",
            &serde_norway::to_string(&good_pod("a")).unwrap(),
        );
        let st = MemStore::new(1 << 22, 1024);
        let rt = Arc::new(crate::fake::Fake::with_images(&["busybox:1.37"]));
        let mut c = crate::kubelet::Config::new("node-a");
        c.volume_root = d.join("volumes");
        super::super::tests::seed_kubernetes_service(&st);
        let _t = tokio::spawn(crate::kubelet::run(
            st.clone(),
            rt.clone(),
            Arc::new(crate::util::Recorder::default()),
            c,
        ));
        sync_store(&st, &d, "node-a");
        let mut runs = false;
        for _ in 0..600 {
            if rt
                .by_name("krab_default_a_c")
                .is_some_and(|c| c.state == "running")
            {
                runs = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(runs, "the manifest never produced a container");
        fs::remove_dir_all(&d).unwrap();
        sync_store(&st, &d, "node-a");
        let mut stopped = false;
        for _ in 0..600 {
            if rt.by_name("krab_default_a_c").is_none() {
                stopped = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(stopped, "the container outlived its manifest");
    }

    #[tokio::test(start_paused = true)]
    async fn scan_loop_applies_manifest_edits_to_the_running_pod() {
        let d = tmp("scan-edit");
        write(
            &d,
            "a.yaml",
            &serde_norway::to_string(&json!({
                "apiVersion": "v1",
                "kind": "Pod",
                "metadata": {"name": "a"},
                "spec": {"containers": [{
                    "name": "c", "image": "busybox:1.37",
                    "command": ["sh", "-c", "echo static-alpha"]
                }]}
            }))
            .unwrap(),
        );
        let st = MemStore::new(1 << 22, 1024);
        let rt = Arc::new(crate::fake::Fake::with_images(&["busybox:1.37"]));
        let mut c = crate::kubelet::Config::new("node-a");
        c.volume_root = d.join("volumes");
        super::super::tests::seed_kubernetes_service(&st);
        let _t = tokio::spawn(crate::kubelet::run(
            st.clone(),
            rt.clone(),
            Arc::new(crate::util::Recorder::default()),
            c,
        ));
        let _s = tokio::spawn(scan_loop(st.clone(), d.clone(), "node-a".into()));
        for _ in 0..600 {
            if rt
                .by_name("krab_default_a_c")
                .is_some_and(|c| c.state == "running")
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(
            rt.by_name("krab_default_a_c")
                .is_some_and(|c| c.image == "busybox:1.37"),
            "the manifest never produced a container"
        );
        let hash1 = util::s(&util::get(&st, "pods/default/a").unwrap(), HASH_PTR).to_string();
        assert!(!hash1.is_empty());
        write(
            &d,
            "a.yaml",
            &serde_norway::to_string(&json!({
                "apiVersion": "v1",
                "kind": "Pod",
                "metadata": {"name": "a"},
                "spec": {"containers": [{
                    "name": "c", "image": "busybox:1.37",
                    "command": ["sh", "-c", "echo static-alpha-v2"]
                }]}
            }))
            .unwrap(),
        );
        let mut edited = false;
        for _ in 0..600 {
            if rt
                .by_name("krab_default_a_c")
                .is_some_and(|c| c.state == "running")
                && util::s(&util::get(&st, "pods/default/a").unwrap(), HASH_PTR) != hash1
                && rt.count("create") == 2
            {
                edited = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(
            edited,
            "a command-only manifest edit never recreated the container: {:?} {:?}",
            util::get(&st, "pods/default/a").map(|p| {
                (
                    util::s(&p, HASH_PTR).to_string(),
                    p["spec"]["containers"][0].clone(),
                )
            }),
            rt.count("create"),
        );
        let _ = fs::remove_dir_all(&d);
    }
}
