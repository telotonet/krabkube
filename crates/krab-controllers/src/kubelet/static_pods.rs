use serde_json::Value;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use krab_runtime::policy::dns_label;

#[derive(Debug, Clone)]
pub struct StaticPod {
    pub path: PathBuf,
    pub uid: String,
    pub hash: u128,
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
    let raw = fs::read(path).map_err(|e| format!("read failed: {e}"))?;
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
    let ns = {
        let n = pod["metadata"]["namespace"].as_str().unwrap_or_default();
        if n.is_empty() {
            "default".to_string()
        } else {
            n.to_string()
        }
    };
    let hash = fnv1a128(&raw);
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
        pod,
    })
}

pub fn load_static_pods(dir: &Path, node_name: &str) -> (Vec<StaticPod>, Vec<LoadError>) {
    let mut files: BTreeMap<String, PathBuf> = BTreeMap::new();
    if let Ok(entries) = fs::read_dir(dir) {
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
    }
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
}
