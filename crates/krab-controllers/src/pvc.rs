use crate::util::{self, Recorder, name, ns, s, uid};
use krab_store::MemStore;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

pub const PROVISIONER: &str = "krab.io/local-path";
pub const DEFAULT_CLASS: &str = "local-path";
pub const PROTECTION: &str = "kubernetes.io/pvc-protection";
const PROVISIONED_BY: &str = "pv.kubernetes.io/provisioned-by";
const DEFAULT_ANN: &str = "storageclass.kubernetes.io/is-default-class";

fn safe_part(p: &str) -> bool {
    !p.is_empty()
        && p.len() <= 253
        && p.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'.')
        && p != "."
        && p != ".."
}

fn safe_uid(u: &str) -> bool {
    !u.is_empty() && u.len() <= 64 && u.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
}

fn real_dir(p: &Path) -> bool {
    fs::symlink_metadata(p).is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink())
}

pub fn claim_dir(
    root: &Path,
    namespace: &str,
    claim: &str,
    claim_uid: &str,
) -> Result<PathBuf, String> {
    if !safe_part(namespace) || !safe_part(claim) || !safe_uid(claim_uid) {
        return Err(format!("invalid claim {namespace}/{claim}"));
    }
    let short = if claim.len() > 100 {
        format!("{}-{:08x}", &claim[..100], util::fnv32a(claim.as_bytes()))
    } else {
        claim.to_string()
    };
    Ok(root
        .join("pvc")
        .join(format!("{namespace}_{short}_{claim_uid}")))
}

pub fn checked_dir(
    root: &Path,
    namespace: &str,
    claim: &str,
    claim_uid: &str,
) -> Result<PathBuf, String> {
    let dir = claim_dir(root, namespace, claim, claim_uid)?;
    let base = root.join("pvc");
    if !real_dir(&base) || !real_dir(&dir) {
        return Err(format!(
            "volume directory {} is missing or not a directory",
            dir.display()
        ));
    }
    let real = fs::canonicalize(&dir).map_err(|e| e.to_string())?;
    let real_base = fs::canonicalize(&base).map_err(|e| e.to_string())?;
    if real.parent() != Some(real_base.as_path()) {
        return Err(format!(
            "volume directory {} escapes {}",
            dir.display(),
            base.display()
        ));
    }
    Ok(real)
}

fn make_dir(p: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    match fs::DirBuilder::new().mode(0o700).create(p) {
        Ok(()) => fs::set_permissions(p, fs::Permissions::from_mode(0o700)),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && real_dir(p) => Ok(()),
        Err(e) => Err(e),
    }
}

fn provision(
    root: &Path,
    namespace: &str,
    claim: &str,
    claim_uid: &str,
) -> Result<PathBuf, String> {
    let dir = claim_dir(root, namespace, claim, claim_uid)?;
    fs::create_dir_all(root).map_err(|e| e.to_string())?;
    make_dir(&root.join("pvc")).map_err(|e| e.to_string())?;
    make_dir(&dir).map_err(|e| e.to_string())?;
    checked_dir(root, namespace, claim, claim_uid)
}

pub fn ensure_default_class(store: &MemStore) {
    if util::list(store, "storageclasses/").is_empty() {
        util::create(
            store,
            &format!("storageclasses/{DEFAULT_CLASS}"),
            json!({"apiVersion": "storage.k8s.io/v1", "kind": "StorageClass",
                "metadata": {"name": DEFAULT_CLASS, "annotations": {DEFAULT_ANN: "true"}},
                "provisioner": PROVISIONER, "reclaimPolicy": "Delete", "volumeBindingMode": "Immediate"}),
        );
    }
}

fn claim_in_use(pods: &[(String, Value)], namespace: &str, claim: &str) -> bool {
    pods.iter().any(|(_, p)| {
        ns(p) == namespace
            && !matches!(s(p, "/status/phase"), "Succeeded" | "Failed")
            && p["spec"]["volumes"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|v| s(v, "/persistentVolumeClaim/claimName") == claim)
    })
}

fn ours(pv: &Value) -> bool {
    pv["metadata"]["annotations"][PROVISIONED_BY] == PROVISIONER
}

pub fn sync_all(store: &MemStore, rec: &Recorder, root: &Path) {
    let pvcs = util::list(store, "persistentvolumeclaims/");
    let pvs = util::list(store, "persistentvolumes/");
    if pvcs.is_empty() && pvs.is_empty() {
        return;
    }
    let classes: HashMap<String, Value> = util::list(store, "storageclasses/")
        .into_iter()
        .map(|(_, c)| (name(&c).to_string(), c))
        .collect();
    let default_class = classes
        .values()
        .find(|c| c["metadata"]["annotations"][DEFAULT_ANN] == "true")
        .map(|c| name(c).to_string());
    let pods = util::list(store, "pods/");
    for (key, pvc) in &pvcs {
        let (pns, pname, puid) = (ns(pvc), name(pvc), uid(pvc));
        if !pvc["metadata"]["deletionTimestamp"].is_null() {
            if claim_in_use(&pods, pns, pname) {
                continue;
            }
            let others = pvc["metadata"]["finalizers"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|f| f != PROTECTION);
            if !others {
                util::delete(store, key);
            } else if pvc["metadata"]["finalizers"]
                .as_array()
                .is_some_and(|a| a.iter().any(|f| f == PROTECTION))
            {
                util::update(store, key, |o| {
                    if let Some(a) = o["metadata"]["finalizers"].as_array_mut() {
                        a.retain(|f| f != PROTECTION);
                    }
                    true
                });
            }
            continue;
        }
        if s(pvc, "/status/phase") == "Bound" {
            continue;
        }
        let class = match pvc["spec"]["storageClassName"].as_str() {
            Some(c) => c.to_string(),
            None => match &default_class {
                Some(d) => {
                    let d = d.clone();
                    util::update(store, key, |o| {
                        if o["spec"]["storageClassName"].is_null() {
                            o["spec"]["storageClassName"] = json!(d);
                            true
                        } else {
                            false
                        }
                    });
                    d
                }
                None => continue,
            },
        };
        let Some(sc) = classes
            .get(&class)
            .filter(|c| c["provisioner"] == PROVISIONER)
        else {
            continue;
        };
        let requested = s(pvc, "/spec/volumeName");
        if !requested.is_empty() {
            rec.event(
                store,
                pvc,
                "ProvisioningSkipped",
                &format!(
                    "{requested} is already set in spec.volumeName: clear the field to let krab provision a local-path volume"
                ),
                true,
            );
            continue;
        }
        let dir = match provision(root, pns, pname, puid) {
            Ok(d) => d,
            Err(e) => {
                rec.event(store, pvc, "ProvisioningFailed", &e, true);
                continue;
            }
        };
        let pv_name = format!("pvc-{puid}");
        let size = pvc["spec"]["resources"]["requests"]["storage"].clone();
        let modes = pvc["spec"]["accessModes"].clone();
        let policy = sc["reclaimPolicy"].as_str().unwrap_or("Delete").to_string();
        util::create(
            store,
            &format!("persistentvolumes/{pv_name}"),
            json!({"apiVersion": "v1", "kind": "PersistentVolume",
                "metadata": {"name": pv_name, "annotations": {PROVISIONED_BY: PROVISIONER}},
                "spec": {"capacity": {"storage": size}, "accessModes": modes,
                    "persistentVolumeReclaimPolicy": policy, "storageClassName": class,
                    "volumeMode": "Filesystem", "local": {"path": dir.to_string_lossy()},
                    "claimRef": {"kind": "PersistentVolumeClaim", "apiVersion": "v1", "namespace": pns, "name": pname, "uid": puid}},
                "status": {"phase": "Bound"}}),
        );
        util::update(store, key, |o| {
            o["spec"]["volumeName"] = json!(pv_name);
            o["metadata"]["annotations"]["pv.kubernetes.io/bind-completed"] = json!("yes");
            o["metadata"]["annotations"]["volume.kubernetes.io/storage-provisioner"] =
                json!(PROVISIONER);
            o["status"] =
                json!({"phase": "Bound", "accessModes": modes, "capacity": {"storage": size}});
            true
        });
        rec.event(
            store,
            pvc,
            "ProvisioningSucceeded",
            &format!("Successfully provisioned volume {pv_name}"),
            false,
        );
    }
    let live: HashMap<(&str, &str), &str> = pvcs
        .iter()
        .map(|(_, p)| ((ns(p), name(p)), uid(p)))
        .collect();
    for (key, pv) in &pvs {
        if !ours(pv) {
            continue;
        }
        let r = &pv["spec"]["claimRef"];
        let (cns, cname, cuid) = (s(r, "/namespace"), s(r, "/name"), s(r, "/uid"));
        if live.get(&(cns, cname)) == Some(&cuid) {
            continue;
        }
        if pv["spec"]["persistentVolumeReclaimPolicy"] != "Delete" {
            if s(pv, "/status/phase") != "Released" {
                util::update(store, key, |o| {
                    o["status"]["phase"] = json!("Released");
                    true
                });
            }
            continue;
        }
        let dir = claim_dir(root, cns, cname, cuid).ok();
        let path = s(pv, "/spec/local/path");
        let matches = name(pv) == format!("pvc-{cuid}")
            && dir.as_ref().is_some_and(|d| {
                fs::symlink_metadata(d).is_err()
                    || fs::canonicalize(d).is_ok_and(|c| c == Path::new(path))
            });
        let gone = match dir {
            Some(d) if matches && real_dir(&d) => fs::remove_dir_all(&d).is_ok(),
            Some(d) if matches => fs::symlink_metadata(&d).is_err(),
            _ => false,
        };
        if gone {
            util::delete(store, key);
        } else {
            rec.event(
                store,
                pv,
                "VolumeFailedDelete",
                &format!("not deleting {path}: it does not match claim {cns}/{cname}"),
                true,
            );
        }
    }
}

pub async fn run(store: Arc<MemStore>, rec: Arc<Recorder>, root: PathBuf) {
    ensure_default_class(&store);
    let st = store.clone();
    util::level_loop(
        &store,
        &[
            "persistentvolumeclaims/",
            "persistentvolumes/",
            "storageclasses/",
            "pods/",
        ],
        Duration::from_secs(10),
        || sync_all(&st, &rec, &root),
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pvc(name: &str, class: Option<&str>) -> Value {
        let mut v = json!({"apiVersion": "v1", "kind": "PersistentVolumeClaim",
            "metadata": {"name": name, "namespace": "default", "finalizers": [PROTECTION]},
            "spec": {"accessModes": ["ReadWriteOnce"], "resources": {"requests": {"storage": "1Gi"}}},
            "status": {"phase": "Pending"}});
        if let Some(c) = class {
            v["spec"]["storageClassName"] = json!(c);
        }
        v
    }

    #[test]
    fn provisions_binds_protects_and_reclaims() {
        let st = MemStore::new(1 << 22, 1024);
        let rec = Recorder::default();
        let root = std::env::temp_dir().join(format!("krab-pvc-{}", util::rand_suffix(6)));
        ensure_default_class(&st);
        ensure_default_class(&st);
        assert_eq!(util::list(&st, "storageclasses/").len(), 1);
        util::create(
            &st,
            "storageclasses/keep",
            json!({"metadata": {"name": "keep"}, "provisioner": PROVISIONER, "reclaimPolicy": "Retain"}),
        );
        util::create(
            &st,
            "persistentvolumeclaims/default/data",
            pvc("data", None),
        );
        util::create(
            &st,
            "persistentvolumeclaims/default/kept",
            pvc("kept", Some("keep")),
        );
        util::create(
            &st,
            "persistentvolumeclaims/default/other",
            pvc("other", Some("nfs")),
        );
        sync_all(&st, &rec, &root);
        let c = util::get(&st, "persistentvolumeclaims/default/data").unwrap();
        assert_eq!(s(&c, "/status/phase"), "Bound");
        assert_eq!(s(&c, "/spec/storageClassName"), DEFAULT_CLASS);
        let pv_key = format!("persistentvolumes/pvc-{}", uid(&c));
        let pv = util::get(&st, &pv_key).unwrap();
        assert_eq!(s(&pv, "/spec/claimRef/uid"), uid(&c));
        assert_eq!(s(&pv, "/spec/persistentVolumeReclaimPolicy"), "Delete");
        let dir = checked_dir(&root, "default", "data", uid(&c)).unwrap();
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert!(dir.ends_with(format!("default_data_{}", uid(&c))));
        let other = util::get(&st, "persistentvolumeclaims/default/other").unwrap();
        assert_eq!(s(&other, "/status/phase"), "Pending");
        util::create(
            &st,
            "pods/default/user",
            json!({"metadata": {"name": "user", "namespace": "default"}, "spec": {"volumes": [{"name": "v", "persistentVolumeClaim": {"claimName": "data"}}]}, "status": {"phase": "Running"}}),
        );
        util::update(&st, "persistentvolumeclaims/default/data", |o| {
            o["metadata"]["deletionTimestamp"] = json!(util::now_rfc());
            true
        });
        sync_all(&st, &rec, &root);
        assert!(st.get("persistentvolumeclaims/default/data").is_some());
        assert!(dir.is_dir());
        util::delete(&st, "pods/default/user");
        sync_all(&st, &rec, &root);
        assert!(st.get("persistentvolumeclaims/default/data").is_none());
        sync_all(&st, &rec, &root);
        assert!(!dir.exists());
        assert!(st.get(&pv_key).is_none());
        let kept = util::get(&st, "persistentvolumeclaims/default/kept").unwrap();
        let kept_dir = checked_dir(&root, "default", "kept", uid(&kept)).unwrap();
        util::delete(&st, "persistentvolumeclaims/default/kept");
        sync_all(&st, &rec, &root);
        assert!(kept_dir.is_dir());
        let kpv = util::get(&st, &format!("persistentvolumes/pvc-{}", uid(&kept))).unwrap();
        assert_eq!(s(&kpv, "/status/phase"), "Released");
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn reclaim_checks_volume_identity_and_finalizers() {
        let st = MemStore::new(1 << 22, 1024);
        let rec = Recorder::default();
        let root = std::env::temp_dir().join(format!("krab-pvcid-{}", util::rand_suffix(6)));
        ensure_default_class(&st);
        let long = "n".repeat(253);
        util::create(
            &st,
            &format!("persistentvolumeclaims/default/{long}"),
            pvc(&long, None),
        );
        util::create(&st, "persistentvolumeclaims/default/a", pvc("a", None));
        sync_all(&st, &rec, &root);
        let lc = util::get(&st, &format!("persistentvolumeclaims/default/{long}")).unwrap();
        let ld = checked_dir(&root, "default", &long, uid(&lc)).unwrap();
        assert!(ld.file_name().unwrap().len() < 255);
        let a = util::get(&st, "persistentvolumeclaims/default/a").unwrap();
        let adir = checked_dir(&root, "default", "a", uid(&a)).unwrap();
        let apv = format!("persistentvolumes/pvc-{}", uid(&a));
        util::update(&st, &apv, |o| {
            o["spec"]["local"]["path"] = json!("/etc");
            true
        });
        util::update(&st, "persistentvolumeclaims/default/a", |o| {
            o["metadata"]["deletionTimestamp"] = json!(util::now_rfc());
            o["metadata"]["finalizers"] = json!([PROTECTION, "example.com/keep"]);
            true
        });
        sync_all(&st, &rec, &root);
        let a2 = util::get(&st, "persistentvolumeclaims/default/a").unwrap();
        assert_eq!(a2["metadata"]["finalizers"], json!(["example.com/keep"]));
        util::delete(&st, "persistentvolumeclaims/default/a");
        sync_all(&st, &rec, &root);
        assert!(adir.is_dir());
        assert!(st.get(&apv).is_some());
        let lpv = format!("persistentvolumes/pvc-{}", uid(&lc));
        util::update(&st, &lpv, |o| {
            o["spec"]["persistentVolumeReclaimPolicy"] = json!("Recycle");
            true
        });
        util::delete(&st, &format!("persistentvolumeclaims/default/{long}"));
        sync_all(&st, &rec, &root);
        assert!(ld.is_dir());
        assert_eq!(
            s(&util::get(&st, &lpv).unwrap(), "/status/phase"),
            "Released"
        );
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_prebound_claim_warns_once_and_binds_after_a_clear() {
        let st = MemStore::new(1 << 22, 1024);
        let rec = Recorder::default();
        let root = std::env::temp_dir().join(format!("krab-pvcpre-{}", util::rand_suffix(6)));
        ensure_default_class(&st);
        util::create(
            &st,
            "persistentvolumeclaims/default/claim",
            pvc("claim", None),
        );
        util::update(&st, "persistentvolumeclaims/default/claim", |o| {
            o["spec"]["volumeName"] = json!("manual");
            true
        });
        sync_all(&st, &rec, &root);
        let c = util::get(&st, "persistentvolumeclaims/default/claim").unwrap();
        assert_eq!(s(&c, "/status/phase"), "Pending");
        assert!(util::list(&st, "persistentvolumes/").is_empty());
        sync_all(&st, &rec, &root);
        let skip: Vec<(i64, String, String)> = util::list(&st, "events/")
            .into_iter()
            .filter(|(_, e)| s(e, "/reason") == "ProvisioningSkipped")
            .map(|(_, e)| {
                (
                    e["count"].as_i64().unwrap(),
                    s(&e, "/type").to_string(),
                    s(&e, "/message").to_string(),
                )
            })
            .collect();
        assert_eq!(skip.len(), 1);
        assert_eq!(skip[0].0, 2);
        assert_eq!(skip[0].1, "Warning");
        assert!(
            skip[0]
                .2
                .starts_with("manual is already set in spec.volumeName")
        );
        assert_eq!(
            util::list(&st, "events/")
                .into_iter()
                .filter(|(_, e)| s(e, "/reason") == "ProvisioningFailed")
                .count(),
            0,
        );
        util::update(&st, "persistentvolumeclaims/default/claim", |o| {
            o["spec"].as_object_mut().unwrap().remove("volumeName");
            true
        });
        sync_all(&st, &rec, &root);
        let c = util::get(&st, "persistentvolumeclaims/default/claim").unwrap();
        assert_eq!(s(&c, "/status/phase"), "Bound");
        assert_eq!(s(&c, "/spec/volumeName"), format!("pvc-{}", uid(&c)));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn claim_dirs_cannot_escape() {
        let root = std::env::temp_dir().join(format!("krab-pvcesc-{}", util::rand_suffix(6)));
        for (n, c, u) in [
            ("..", "x", "ab"),
            ("default", "../x", "ab"),
            ("default", "x", "a/b"),
            ("default", "x", ""),
            ("de/fault", "x", "ab"),
        ] {
            assert!(claim_dir(&root, n, c, u).is_err(), "{n} {c} {u}");
        }
        let outside = root.join("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::create_dir_all(root.join("pvc")).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("pvc/default_x_ab")).unwrap();
        assert!(checked_dir(&root, "default", "x", "ab").is_err());
        assert!(provision(&root, "default", "x", "ab").is_err());
        assert!(checked_dir(&root, "default", "y", "ab").is_err());
        provision(&root, "default", "y", "ab").unwrap();
        assert!(checked_dir(&root, "default", "y", "ab").is_ok());
        fs::remove_dir_all(&root).unwrap();
    }
}
