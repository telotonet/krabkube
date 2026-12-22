use crate::util::{self, base64_decode, name, ns, quantity, s, uid};
use krab_runtime::native::registry::{Credentials, docker_config_lookup, parse_reference};
use krab_runtime::policy::{dns_label, host_path, rel_path_ok};
use krab_runtime::subpath::MEMORY_EMPTY_DIR;
use krab_runtime::{
    ContainerSpec, DEFAULT_CAPS, DnsMode, MANAGED_LABEL, Mount, PortSpec, RestartPolicy,
    container_name,
};
use krab_store::MemStore;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io::Write;
use std::net::IpAddr;
use std::path::{Path, PathBuf};

pub struct Ctx<'a> {
    pub store: &'a MemStore,
    pub pod: &'a Value,
    pub node: &'a str,
    pub cluster_domain: &'a str,
    pub pod_ip: &'a str,
    pub pod_ip6: &'a str,
    pub host_ips: &'a [&'a str],
    pub subpaths: Option<&'a Path>,
    pub allow_host_network: bool,
    pub allow_caps: &'a [String],
    pub allow_privileged: bool,
}

pub const SPEC_HASH: &str = krab_runtime::CONTAINER_SPEC_HASH_LABEL;

pub fn spec_hash(c: &Value) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in c.to_string().bytes() {
        h = (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3);
    }
    format!("{h:016x}")
}

pub fn volume_name(pod_uid: &str, vol: &str) -> String {
    let short: String = pod_uid.chars().filter(|c| *c != '-').take(12).collect();
    format!("krab_{short}_{vol}")
}

fn data_of(
    store: &MemStore,
    kind: &str,
    namespace: &str,
    obj: &str,
) -> Option<BTreeMap<String, Vec<u8>>> {
    let v = util::get(store, &format!("{kind}/{namespace}/{obj}"))?;
    volume_data(&v, kind == "secrets")
}

fn volume_data(v: &Value, secret: bool) -> Option<BTreeMap<String, Vec<u8>>> {
    let mut out = BTreeMap::new();
    if let Some(m) = v["data"].as_object() {
        for (k, val) in m {
            let raw = val.as_str().unwrap_or("");
            let bytes = if secret {
                base64_decode(raw)?
            } else {
                raw.as_bytes().to_vec()
            };
            out.insert(k.clone(), bytes);
        }
    }
    if let Some(m) = v["stringData"].as_object().filter(|_| secret) {
        for (k, val) in m {
            out.insert(k.clone(), val.as_str().unwrap_or("").as_bytes().to_vec());
        }
    }
    if let Some(m) = v["binaryData"].as_object() {
        for (k, val) in m {
            out.insert(k.clone(), base64_decode(val.as_str().unwrap_or(""))?);
        }
    }
    Some(out)
}

pub fn pull_credentials(store: &MemStore, pod: &Value, image: &str) -> Option<Credentials> {
    let reference = parse_reference(image).ok()?;
    let namespace = ns(pod);
    for item in pod["spec"]["imagePullSecrets"]
        .as_array()
        .into_iter()
        .flatten()
    {
        let name = s(item, "/name");
        if name.is_empty() {
            continue;
        }
        let Some(secret) = util::get(store, &format!("secrets/{namespace}/{name}")) else {
            continue;
        };
        let Some(raw) = secret["data"][".dockerconfigjson"].as_str() else {
            continue;
        };
        let Some(json) = base64_decode(raw) else {
            continue;
        };
        let Ok(config) = serde_json::from_slice::<Value>(&json) else {
            continue;
        };
        if let Some(creds) = docker_config_lookup(&config, &reference.registry) {
            return Some(creds);
        }
    }
    None
}

fn write_file(
    dir: &Path,
    rel: &str,
    data: &[u8],
    mode: u32,
    gid: Option<u32>,
) -> Result<(), String> {
    let mode = if gid.is_some() { mode | 0o040 } else { mode };
    if !rel_path_ok(rel) {
        return Err(format!("invalid file path {rel:?}"));
    }
    let parts: Vec<&str> = rel.split('/').collect();
    let mut cur = dir.to_path_buf();
    for (i, part) in parts.iter().enumerate() {
        cur.push(part);
        let last = i + 1 == parts.len();
        match fs::symlink_metadata(&cur) {
            Ok(m) if m.file_type().is_symlink() => {
                return Err(format!("refusing to follow symlink {}", cur.display()));
            }
            Ok(m) if !last && !m.is_dir() => {
                return Err(format!("{} is not a directory", cur.display()));
            }
            Ok(m) if last && m.is_dir() => {
                return Err(format!("{} is a directory", cur.display()));
            }
            Ok(_) if last => {}
            Ok(_) => {}
            Err(_) if !last => fs::create_dir(&cur).map_err(|e| e.to_string())?,
            Err(_) => {}
        }
    }
    if let Ok(m) = fs::symlink_metadata(&cur)
        && m.is_file()
        && {
            #[cfg(unix)]
            {
                use std::os::unix::fs::{MetadataExt, PermissionsExt};
                m.permissions().mode() & 0o777 == mode && gid.is_none_or(|gid| m.gid() == gid)
            }
            #[cfg(not(unix))]
            {
                true
            }
        }
        && fs::read(&cur).is_ok_and(|b| b == data)
    {
        return Ok(());
    }
    let mut o = fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(if gid.is_some() { 0o600 } else { mode });
    }
    let tmp = cur.with_file_name(format!(
        ".{}.krab-tmp",
        cur.file_name().and_then(|n| n.to_str()).unwrap_or("f")
    ));
    let _ = fs::remove_file(&tmp);
    let mut f = o.open(&tmp).map_err(|e| e.to_string())?;
    let result = (|| {
        f.write_all(data)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::{PermissionsExt, fchown};
            if let Some(gid) = gid {
                fchown(&f, None, Some(gid))?;
            }
            f.set_permissions(fs::Permissions::from_mode(mode))?;
        }
        fs::rename(&tmp, &cur)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result.map_err(|e| e.to_string())
}

pub(super) fn real_dir(dir: &Path) -> Result<(), String> {
    fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    match fs::symlink_metadata(dir) {
        Ok(m) if m.is_dir() => Ok(()),
        _ => Err(format!("{} is not a directory", dir.display())),
    }
}

#[cfg_attr(all(feature = "csi", target_os = "linux"), derive(PartialEq, Eq))]
pub enum VolSrc {
    Bind(String),
    ReadOnly(String),
    Named(String),
    Tmpfs,
    Image(String),
    ImagePending,
}

pub fn uid_ok(u: &str) -> bool {
    !u.is_empty() && u.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

fn claim_volume(
    store: &MemStore,
    namespace: &str,
    claim: &str,
    root: &Path,
) -> Result<String, String> {
    let pvc = util::get(
        store,
        &format!("persistentvolumeclaims/{namespace}/{claim}"),
    )
    .ok_or_else(|| format!("persistentvolumeclaim \"{claim}\" not found"))?;
    if !pvc["metadata"]["deletionTimestamp"].is_null() {
        return Err(format!(
            "persistentvolumeclaim \"{claim}\" is being deleted"
        ));
    }
    if s(&pvc, "/status/phase") != "Bound" {
        return Err(format!("persistentvolumeclaim \"{claim}\" is not bound"));
    }
    let pv_ok = util::get(
        store,
        &format!("persistentvolumes/{}", s(&pvc, "/spec/volumeName")),
    )
    .is_some_and(|pv| {
        s(&pv, "/spec/claimRef/uid") == uid(&pvc)
            && s(
                &pv,
                "/metadata/annotations/pv.kubernetes.io~1provisioned-by",
            ) == crate::pvc::PROVISIONER
    });
    if !pv_ok {
        return Err(format!(
            "persistentvolumeclaim \"{claim}\" has no local-path volume"
        ));
    }
    crate::pvc::checked_dir(root, namespace, claim, uid(&pvc))
        .map(|p| p.to_string_lossy().into_owned())
}

fn prune(dir: &Path, prefix: &str, keep: &std::collections::HashSet<String>) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let rel = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}/{name}")
        };
        let p = e.path();
        if e.file_type().is_ok_and(|t| t.is_dir()) {
            let nested = format!("{rel}/");
            if !keep.iter().any(|k| k.starts_with(&nested)) {
                let _ = fs::remove_dir_all(&p);
                continue;
            }
            prune(&p, &rel, keep);
        } else if !keep.contains(&rel) {
            let _ = fs::remove_file(&p);
        }
    }
}

fn host_path_check(real: &Path, path: &str, kind: &str) -> Result<(), String> {
    let m = fs::metadata(real)
        .map_err(|_| format!("hostPath type check failed: {path} does not exist"))?;
    let t = m.file_type();
    let ok = match kind {
        "Directory" => m.is_dir(),
        "File" => m.is_file(),
        other => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::FileTypeExt;
                match other {
                    "Socket" => t.is_socket(),
                    "CharDevice" => t.is_char_device(),
                    "BlockDevice" => t.is_block_device(),
                    _ => false,
                }
            }
            #[cfg(not(unix))]
            {
                let _ = other;
                false
            }
        }
    };
    if ok {
        return Ok(());
    }
    let want = match kind {
        "Directory" => "directory",
        "Socket" => "socket",
        "CharDevice" => "char device",
        "BlockDevice" => "block device",
        _ => "file",
    };
    Err(format!(
        "hostPath type check failed: {path} is not a {want}"
    ))
}

pub const PROJECTION_REJECT: &str = "krabReject";
pub const PUBLISHED_PROJECTION: &str = "krabProjection";

pub fn projected_volume_key(namespace: &str, pod_uid: &str, volume: &str) -> String {
    format!("projectedvolumes/{namespace}/{pod_uid}/{volume}")
}

pub fn has_pod_certificate(volume: &Value) -> bool {
    volume["projected"]["sources"]
        .as_array()
        .is_some_and(|sources| {
            sources
                .iter()
                .any(|source| source["podCertificate"].is_object())
        })
}

pub fn prepare_volumes(
    store: &MemStore,
    pod: &Value,
    root: &Path,
    allow: &[PathBuf],
    native_tmpfs: bool,
) -> Result<HashMap<String, VolSrc>, String> {
    prepare_volume_sources(store, pod, root, allow, native_tmpfs, HashMap::new())
}

pub(super) fn prepare_volume_sources(
    store: &MemStore,
    pod: &Value,
    root: &Path,
    allow: &[PathBuf],
    native_tmpfs: bool,
    mut claims: HashMap<String, VolSrc>,
) -> Result<HashMap<String, VolSrc>, String> {
    let mut out = HashMap::new();
    let namespace = ns(pod);
    if !uid_ok(uid(pod)) {
        return Err(format!("invalid pod uid {:?}", uid(pod)));
    }
    let pod_dir = root.join(uid(pod));
    for v in pod["spec"]["volumes"].as_array().into_iter().flatten() {
        let vname = s(v, "/name").to_string();
        if !dns_label(&vname) {
            return Err(format!("invalid volume name {vname:?}"));
        }
        let src = if let Some(claim) = claims.remove(&vname) {
            claim
        } else if v["emptyDir"].is_object() {
            if s(v, "/emptyDir/medium") == "Memory" {
                if native_tmpfs {
                    real_dir(&pod_dir)?;
                    let memory_dir = pod_dir.join(MEMORY_EMPTY_DIR);
                    real_dir(&memory_dir)?;
                    let dir = memory_dir.join(vname.replace('-', "_"));
                    real_dir(&dir)?;
                    let size = v.pointer("/emptyDir/sizeLimit").filter(|v| !v.is_null());
                    let size = size
                        .map(|v| {
                            v.as_str()
                                .and_then(quantity)
                                .or_else(|| v.as_f64())
                                .filter(|n| n.is_finite() && *n >= 0.0)
                                .ok_or_else(|| {
                                    format!("volume {vname}: invalid emptyDir sizeLimit")
                                })
                        })
                        .transpose()?
                        .filter(|n| *n > 0.0)
                        .map(|n| n.ceil() as u64);
                    let dir = krab_runtime::subpath::ensure_tmpfs(&dir, size, fs_group(pod))
                        .map_err(|e| format!("volume {vname}: {e}"))?;
                    VolSrc::Bind(dir.to_string_lossy().into_owned())
                } else {
                    VolSrc::Tmpfs
                }
            } else {
                VolSrc::Named(volume_name(uid(pod), &vname))
            }
        } else if v["hostPath"].is_object() {
            let path = s(v, "/hostPath/path");
            let mut real = host_path(path, allow)?;
            // Upstream host_path.go: an unset type mounts as is and is never
            // created; only OrCreate types are created and every declared
            // type must pass the same check the kubelet runs before start.
            match s(v, "/hostPath/type") {
                "" => {}
                "DirectoryOrCreate" => {
                    if !real.is_dir() {
                        if real.exists() {
                            return Err(format!(
                                "hostPath type check failed: {path} is not a directory"
                            ));
                        }
                        fs::create_dir_all(&real).map_err(|e| format!("hostPath {path:?}: {e}"))?;
                        real = host_path(path, allow)?;
                    }
                }
                "FileOrCreate" => {
                    if !real.is_file() {
                        if real.exists() {
                            return Err(format!(
                                "hostPath type check failed: {path} is not a file"
                            ));
                        }
                        if let Some(parent) = real.parent() {
                            fs::create_dir_all(parent)
                                .map_err(|e| format!("hostPath {path:?}: {e}"))?;
                        }
                        #[cfg(unix)]
                        {
                            use std::os::unix::fs::OpenOptionsExt;
                            fs::OpenOptions::new()
                                .write(true)
                                .create(true)
                                .truncate(false)
                                .mode(0o644)
                                .open(&real)
                                .map_err(|e| format!("hostPath {path:?}: {e}"))?;
                        }
                        #[cfg(not(unix))]
                        fs::OpenOptions::new()
                            .write(true)
                            .create(true)
                            .truncate(false)
                            .open(&real)
                            .map_err(|e| format!("hostPath {path:?}: {e}"))?;
                        real = host_path(path, allow)?;
                    }
                }
                kind @ ("Directory" | "File" | "Socket" | "CharDevice" | "BlockDevice") => {
                    host_path_check(&real, path, kind)?;
                }
                other => return Err(format!("unknown hostPath type {other:?}")),
            }
            VolSrc::Bind(real.to_string_lossy().into_owned())
        } else if let Some(projection) = v.get(PUBLISHED_PROJECTION).filter(|p| p.is_object()) {
            let key = projected_volume_key(namespace, uid(pod), &vname);
            let obj = util::get(store, &key)
                .ok_or_else(|| format!("volume {vname}: projected source is not available yet"))?;
            let data = volume_data(&obj, false)
                .ok_or_else(|| format!("volume {vname}: invalid projected data"))?;
            let dir = pod_dir.join(&vname);
            real_dir(&dir)?;
            let default_mode = projection["defaultMode"].as_u64().unwrap_or(0o644);
            let mut keep = std::collections::HashSet::new();
            for path in data.keys() {
                if !rel_path_ok(path) {
                    return Err(format!("volume {vname}: invalid file path {path:?}"));
                }
                keep.insert(path.clone());
            }
            prune(&dir, "", &keep);
            let gid = fs_group(pod);
            for (path, bytes) in &data {
                let mode = obj["modes"][path].as_u64().unwrap_or(default_mode) as u32 & 0o777;
                write_file(&dir, path, bytes, mode, gid)?;
            }
            VolSrc::ReadOnly(dir.to_string_lossy().into_owned())
        } else if v["configMap"].is_object() || v["secret"].is_object() {
            let secret = v["secret"].is_object();
            let (kind, src, obj) = if secret {
                ("secrets", &v["secret"], s(v, "/secret/secretName"))
            } else {
                ("configmaps", &v["configMap"], s(v, "/configMap/name"))
            };
            let dir = pod_dir.join(&vname);
            let optional = src["optional"].as_bool() == Some(true);
            match data_of(store, kind, namespace, obj) {
                None if !optional => return Err(format!("{kind} \"{obj}\" not found")),
                found => {
                    real_dir(&dir)?;
                    let data = found.unwrap_or_default();
                    let mode = src["defaultMode"].as_u64().unwrap_or(0o644) as u32 & 0o777;
                    let items: Vec<(String, String, u32)> = match src["items"].as_array() {
                        Some(items) => items
                            .iter()
                            .map(|i| {
                                (
                                    s(i, "/key").to_string(),
                                    s(i, "/path").to_string(),
                                    i["mode"].as_u64().map_or(mode, |m| m as u32 & 0o777),
                                )
                            })
                            .collect(),
                        None => data.keys().map(|k| (k.clone(), k.clone(), mode)).collect(),
                    };
                    let mut keep = std::collections::HashSet::new();
                    for (k, rel, mode) in items {
                        if let Some(bytes) = data.get(&k) {
                            keep.insert(rel.clone());
                            write_file(&dir, &rel, bytes, mode, None)?;
                            if let Some(g) = fs_group(pod) {
                                share_with_group(&dir.join(&rel), g, mode);
                            }
                        }
                    }
                    prune(&dir, "", &keep);
                    VolSrc::ReadOnly(dir.to_string_lossy().into_owned())
                }
            }
        } else if v["image"].is_object() {
            VolSrc::ImagePending
        } else if v["projected"].is_object() || v["downwardAPI"].is_object() {
            let reason = s(v, &format!("/{PROJECTION_REJECT}"));
            return Err(if reason.is_empty() {
                format!("volume {vname}: projected source is not available yet")
            } else {
                format!("volume {vname}: {reason}")
            });
        } else if v["persistentVolumeClaim"].is_object() {
            let dir = claim_volume(
                store,
                namespace,
                s(v, "/persistentVolumeClaim/claimName"),
                root,
            )?;
            if v["persistentVolumeClaim"]["readOnly"].as_bool() == Some(true) {
                VolSrc::ReadOnly(dir)
            } else {
                VolSrc::Bind(dir)
            }
        } else if v.as_object().is_some_and(|m| m.keys().any(|k| k != "name")) {
            return Err(format!("volume {vname}: unsupported volume type"));
        } else {
            VolSrc::Named(volume_name(uid(pod), &vname))
        };
        out.insert(vname, src);
    }
    Ok(out)
}

fn sub_path(base: &str, sub: &str, is_dir: bool) -> Result<String, String> {
    if sub.is_empty() {
        return Ok(base.to_string());
    }
    if !rel_path_ok(sub) {
        return Err(format!("invalid subPath {sub:?}"));
    }
    let root = fs::canonicalize(base).map_err(|e| format!("volume {base}: {e}"))?;
    let parts: Vec<&str> = sub.split('/').collect();
    let mut cur = root.clone();
    for (i, part) in parts.iter().enumerate() {
        cur.push(part);
        match fs::symlink_metadata(&cur) {
            Ok(m) if m.file_type().is_symlink() => {
                return Err(format!("subPath {sub:?} must not contain symlinks"));
            }
            Ok(_) => {}
            Err(_) if i + 1 == parts.len() && !is_dir => {
                fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&cur)
                    .map_err(|e| e.to_string())?;
            }
            Err(_) => fs::create_dir(&cur).map_err(|e| e.to_string())?,
        }
    }
    let real = fs::canonicalize(&cur).map_err(|e| e.to_string())?;
    if !real.starts_with(&root) {
        return Err(format!("subPath {sub:?} escapes the volume"));
    }
    Ok(real.to_string_lossy().into_owned())
}

fn pinned(
    base: &str,
    sub: &str,
    pin: Option<&Path>,
    i: usize,
    is_dir: bool,
) -> Result<String, String> {
    let Some(dir) = pin.filter(|_| !sub.is_empty()) else {
        return sub_path(base, sub, is_dir);
    };
    if !rel_path_ok(sub) {
        return Err(format!("invalid subPath {sub:?}"));
    }
    let target = dir.join(i.to_string());
    let root = fs::canonicalize(base).map_err(|e| format!("volume {base}: {e}"))?;
    krab_runtime::subpath::pin(&root, sub, &target, is_dir)
        .map_err(|e| format!("subPath {sub:?}: {e}"))?;
    Ok(target.to_string_lossy().into_owned())
}

pub fn mounts(c: &Value, vols: &HashMap<String, VolSrc>) -> Result<Vec<Mount>, String> {
    mounts_in(c, vols, None)
}

pub fn mounts_in(
    c: &Value,
    vols: &HashMap<String, VolSrc>,
    pin: Option<&Path>,
) -> Result<Vec<Mount>, String> {
    mounts_with_env(c, vols, pin, &[], &|_| Ok(None))
}

fn mounts_with_env(
    c: &Value,
    vols: &HashMap<String, VolSrc>,
    pin: Option<&Path>,
    env: &[(String, String)],
    local_volume: &impl Fn(&str) -> std::io::Result<Option<PathBuf>>,
) -> Result<Vec<Mount>, String> {
    let mut out = Vec::new();
    for (i, m) in c["volumeMounts"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
    {
        let dst = s(m, "/mountPath").to_string();
        if !dst.starts_with('/') || dst.contains(':') {
            return Err(format!("invalid mountPath {dst:?}"));
        }
        let as_dir = dst.ends_with('/');
        let ro = m["readOnly"].as_bool() == Some(true);
        let raw_sub = s(m, "/subPath");
        let expression = s(m, "/subPathExpr");
        let Some(v) = vols.get(s(m, "/name")) else {
            continue;
        };
        let expanded;
        let sub = if expression.is_empty() {
            raw_sub
        } else {
            if !raw_sub.is_empty() {
                return Err("subPath and subPathExpr are mutually exclusive".into());
            }
            expanded = expand_sub_path(expression, env)?;
            expanded.as_str()
        };
        out.push(match v {
            VolSrc::Bind(p) => Mount::Bind {
                src: pinned(p, sub, pin, i, as_dir)?,
                dst,
                read_only: ro,
            },
            VolSrc::ReadOnly(p) => Mount::Bind {
                src: pinned(p, sub, pin, i, as_dir)?,
                dst,
                read_only: true,
            },
            VolSrc::Image(p) => Mount::ImageVolume {
                src: pinned(p, sub, pin, i, as_dir)?,
                dst,
            },
            VolSrc::ImagePending => {
                return Err(format!("image volume {} is not mounted", s(m, "/name")));
            }
            VolSrc::Named(name) if !sub.is_empty() => {
                let path = local_volume(name)
                    .map_err(|e| format!("volume {:?}: {e}", s(m, "/name")))?
                    .ok_or_else(|| {
                        format!(
                            "subPath {sub:?} is not supported for emptyDir volume {:?}",
                            s(m, "/name")
                        )
                    })?;
                let base = path.to_str().ok_or("volume path is not valid UTF-8")?;
                Mount::Bind {
                    src: pinned(base, sub, pin, i, as_dir)?,
                    dst,
                    read_only: ro,
                }
            }
            VolSrc::Named(n) => Mount::Volume {
                name: n.clone(),
                dst,
                read_only: ro,
            },
            VolSrc::Tmpfs if !sub.is_empty() => {
                return Err(format!(
                    "subPath is not supported for volume {:?}",
                    s(m, "/name")
                ));
            }
            VolSrc::Tmpfs => Mount::Tmpfs { dst },
        });
    }
    Ok(out)
}

fn env_name(svc: &str) -> String {
    svc.to_uppercase().replace(['-', '.'], "_")
}

pub fn service_env(store: &MemStore, namespace: &str) -> Vec<(String, String)> {
    service_env_for_domain(store, namespace, super::DEFAULT_CLUSTER_DOMAIN)
}

fn service_env_for_domain(
    store: &MemStore,
    namespace: &str,
    domain: &str,
) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut services = util::list(store, &format!("services/{namespace}/"));
    if namespace != "default"
        && let Some(master) = util::get(store, "services/default/kubernetes")
    {
        services.push(("services/default/kubernetes".into(), master));
    }
    for (_, svc) in services {
        if s(&svc, "/spec/clusterIP") == "None" {
            continue;
        }
        let ports = svc["spec"]["ports"].as_array().cloned().unwrap_or_default();
        let Some(first) = ports.first() else { continue };
        let n = env_name(name(&svc));
        let routed = s(&svc, "/metadata/annotations/krab.io~1routed-clusterip") == "true";
        let host = match s(&svc, "/spec/clusterIP").parse::<std::net::IpAddr>() {
            Ok(ip) if routed => ip.to_string(),
            _ => format!(
                "{}.{}.svc.{domain}",
                name(&svc),
                Some(ns(&svc))
                    .filter(|n| !n.is_empty())
                    .unwrap_or(namespace)
            ),
        };
        let port = first["port"].as_i64().unwrap_or(0);
        let proto = first["protocol"].as_str().unwrap_or("TCP").to_lowercase();
        let url_host = if host.contains(':') {
            format!("[{host}]")
        } else {
            host.clone()
        };
        out.push((format!("{n}_SERVICE_HOST"), host.clone()));
        out.push((format!("{n}_SERVICE_PORT"), port.to_string()));
        for p in &ports {
            if let Some(pn) = p["name"].as_str().filter(|x| !x.is_empty()) {
                out.push((
                    format!("{n}_SERVICE_PORT_{}", env_name(pn)),
                    p["port"].as_i64().unwrap_or(0).to_string(),
                ));
            }
        }
        out.push((format!("{n}_PORT"), format!("{proto}://{url_host}:{port}")));
        for p in &ports {
            let pp = p["port"].as_i64().unwrap_or(0);
            let pr = p["protocol"].as_str().unwrap_or("TCP");
            let base = format!("{n}_PORT_{pp}_{}", pr.to_uppercase());
            out.push((
                base.clone(),
                format!("{}://{url_host}:{pp}", pr.to_lowercase()),
            ));
            out.push((format!("{base}_PROTO"), pr.to_lowercase()));
            out.push((format!("{base}_PORT"), pp.to_string()));
            out.push((format!("{base}_ADDR"), host.clone()));
        }
    }
    out
}

fn expand_refs(v: &str, mut resolve: impl FnMut(&str, &mut String)) -> String {
    let mut out = String::with_capacity(v.len());
    let mut rest = v;
    while let Some((head, tail)) = rest.split_once('$') {
        out.push_str(head);
        if let Some(after) = tail.strip_prefix('$') {
            out.push('$');
            rest = after;
        } else if let Some((key, after)) = tail.strip_prefix('(').and_then(|v| v.split_once(')')) {
            resolve(key, &mut out);
            rest = after;
        } else {
            out.push('$');
            rest = tail;
        }
    }
    out.push_str(rest);
    out
}

fn env_value<'a>(env: &'a [(String, String)], key: &str) -> Option<&'a str> {
    env.iter()
        .rev()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.as_str())
}

fn expand(v: &str, env: &[(String, String)]) -> String {
    expand_refs(v, |key, out| match env_value(env, key) {
        Some(value) => out.push_str(value),
        None => {
            out.push_str("$(");
            out.push_str(key);
            out.push(')');
        }
    })
}

fn expand_sub_path(expression: &str, env: &[(String, String)]) -> Result<String, String> {
    let mut missing = BTreeSet::new();
    let expanded = expand_refs(expression, |key, out| {
        if let Some(value) = env_value(env, key).filter(|v| !v.is_empty()) {
            out.push_str(value);
        } else {
            missing.insert(key.to_string());
        }
    });
    if !missing.is_empty() {
        return Err(format!(
            "missing value for {}",
            missing.into_iter().collect::<Vec<_>>().join(", ")
        ));
    }
    if !rel_path_ok(&expanded) {
        return Err("expanded subPath must be relative and stay within the volume".into());
    }
    Ok(expanded)
}

fn dns1123_label(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 63
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !name.starts_with('-')
        && !name.ends_with('-')
}

fn qualified_name(key: &str) -> bool {
    match key.split_once('/') {
        Some((p, n)) => p.len() <= 253 && p.split('.').all(dns1123_label) && dns1123_label(n),
        None => dns1123_label(key),
    }
}

fn format_map(p: &Value, field: &str) -> String {
    let mut lines: Vec<String> = p["metadata"][field]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(k, v)| format!("{k}={:?}", v.as_str().unwrap_or("")))
        .collect();
    lines.sort();
    lines.join("\n")
}

fn field_ref(ctx: &Ctx, path: &str) -> Result<String, String> {
    let p = ctx.pod;
    if let Some(rest) = path.strip_suffix("']")
        && rest
            .split_once("['")
            .is_some_and(|(head, _)| !head.is_empty())
    {
        let (field, key) = match rest
            .strip_prefix("metadata.labels['")
            .map(|k| ("labels", k))
            .or_else(|| {
                rest.strip_prefix("metadata.annotations['")
                    .map(|k| ("annotations", k))
            }) {
            Some(fk) => fk,
            None => return Err(format!("fieldPath \"{path}\" does not support subscript")),
        };
        let valid = if field == "annotations" {
            qualified_name(&key.to_lowercase())
        } else {
            qualified_name(key)
        };
        if !valid {
            return Err(format!("invalid key subscript in {path}"));
        }
        return Ok(p["metadata"][field][key]
            .as_str()
            .unwrap_or_default()
            .to_string());
    }
    Ok(match path {
        "metadata.name" => name(p).to_string(),
        "metadata.namespace" => ns(p).to_string(),
        "metadata.uid" => uid(p).to_string(),
        "spec.nodeName" => ctx.node.to_string(),
        "spec.serviceAccountName" => s(p, "/spec/serviceAccountName").to_string(),
        "metadata.labels" | "metadata.annotations" => {
            format_map(p, path.trim_start_matches("metadata."))
        }
        "status.podIP" | "status.podIPs" if ctx.pod_ip.is_empty() => {
            krab_runtime::POD_IP_TOKEN.to_string()
        }
        "status.podIPs" if !ctx.pod_ip6.is_empty() => format!("{},{}", ctx.pod_ip, ctx.pod_ip6),
        "status.podIP" | "status.podIPs" => ctx.pod_ip.to_string(),
        "status.hostIP" => ctx
            .host_ips
            .first()
            .copied()
            .unwrap_or_default()
            .to_string(),
        "status.hostIPs" => ctx.host_ips.join(","),
        _ => return Err(format!("unsupported fieldPath: {path}")),
    })
}

pub fn resource_ref(c: &Value, r: &Value) -> Result<String, String> {
    let res = s(r, "/resource");
    let (kind, what) = res.split_once('.').unwrap_or(("limits", res));
    let known = matches!(
        res,
        "limits.cpu"
            | "limits.memory"
            | "limits.ephemeral-storage"
            | "requests.cpu"
            | "requests.memory"
            | "requests.ephemeral-storage"
    );
    let hugepages = matches!(kind, "limits" | "requests") && what.starts_with("hugepages-");
    if !known && !hugepages {
        return Err(format!("unsupported container resource : {res}"));
    }
    let mut val = c["resources"][kind][what]
        .as_str()
        .and_then(quantity)
        .or_else(|| c["resources"]["limits"][what].as_str().and_then(quantity));
    if val.is_none() && what == "cpu" {
        val = std::thread::available_parallelism()
            .ok()
            .map(|n| n.get() as f64);
    }
    if val.is_none() && what == "memory" {
        val = Some(krab_runtime::host::meminfo().0 as f64 * 1024.0);
    }
    let div = r["divisor"]
        .as_str()
        .and_then(quantity)
        .filter(|d| *d > 0.0)
        .unwrap_or(1.0);
    Ok(format!("{}", (val.unwrap_or(0.0) / div).ceil() as i64))
}

pub fn build_env(ctx: &Ctx, c: &Value) -> Result<Vec<(String, String)>, String> {
    let namespace = ns(ctx.pod);
    let mut env: Vec<(String, String)> = Vec::new();
    let set = |env: &mut Vec<(String, String)>, k: String, v: String| {
        env.retain(|(x, _)| *x != k);
        env.push((k, v));
    };
    if ctx.pod["spec"]["enableServiceLinks"].as_bool() != Some(false) {
        for (k, v) in service_env_for_domain(ctx.store, namespace, ctx.cluster_domain) {
            set(&mut env, k, v);
        }
    }
    for ef in c["envFrom"].as_array().into_iter().flatten() {
        let prefix = s(ef, "/prefix");
        let (kind, r) = if ef["secretRef"].is_object() {
            ("secrets", &ef["secretRef"])
        } else {
            ("configmaps", &ef["configMapRef"])
        };
        match data_of(ctx.store, kind, namespace, s(r, "/name")) {
            Some(d) => {
                for (k, v) in d {
                    set(
                        &mut env,
                        format!("{prefix}{k}"),
                        String::from_utf8_lossy(&v).into_owned(),
                    );
                }
            }
            None if r["optional"].as_bool() == Some(true) => {}
            None => return Err(format!("{kind} \"{}\" not found", s(r, "/name"))),
        }
    }
    for e in c["env"].as_array().into_iter().flatten() {
        let k = s(e, "/name").to_string();
        let vf = &e["valueFrom"];
        let val = if vf.is_object() {
            let key_ref = |kind: &str, r: &Value| -> Result<Option<String>, String> {
                let obj = s(r, "/name");
                let key = s(r, "/key");
                let opt = r["optional"].as_bool() == Some(true);
                match data_of(ctx.store, kind, namespace, obj).and_then(|d| d.get(key).cloned()) {
                    Some(b) => Ok(Some(String::from_utf8_lossy(&b).into_owned())),
                    None if opt => Ok(None),
                    None => Err(format!(
                        "couldn't find key {key} in {kind} {namespace}/{obj}"
                    )),
                }
            };
            if vf["configMapKeyRef"].is_object() {
                key_ref("configmaps", &vf["configMapKeyRef"])?
            } else if vf["secretKeyRef"].is_object() {
                key_ref("secrets", &vf["secretKeyRef"])?
            } else if vf["fieldRef"].is_object() {
                Some(field_ref(ctx, s(vf, "/fieldRef/fieldPath"))?)
            } else if vf["resourceFieldRef"].is_object() {
                let rf = &vf["resourceFieldRef"];
                let cname = s(rf, "/containerName");
                let target = if cname.is_empty() {
                    c
                } else {
                    ["containers", "initContainers"]
                        .iter()
                        .filter_map(|f| ctx.pod["spec"][*f].as_array())
                        .flatten()
                        .find(|x| s(x, "/name") == cname)
                        .ok_or_else(|| format!("container {cname} not found"))?
                };
                Some(resource_ref(target, rf)?)
            } else {
                None
            }
        } else {
            Some(expand(s(e, "/value"), &env))
        };
        if let Some(v) = val {
            set(&mut env, k, v);
        }
    }
    Ok(env)
}

pub fn default_pull_policy(image: &str) -> &'static str {
    let (_, tag) = krab_runtime::docker::split_image(image);
    if tag == "latest" {
        "Always"
    } else {
        "IfNotPresent"
    }
}

fn seccomp_profile(pod: &Value, c: &Value) -> Result<Option<String>, String> {
    let p = c
        .pointer("/securityContext/seccompProfile")
        .filter(|v| !v.is_null())
        .or_else(|| {
            pod.pointer("/spec/securityContext/seccompProfile")
                .filter(|v| !v.is_null())
        });
    let Some(p) = p else {
        return Ok(None);
    };
    match s(p, "/type") {
        t @ ("Unconfined" | "RuntimeDefault") => Ok(Some(t.to_string())),
        "Localhost" => {
            if s(p, "/localhostProfile").is_empty() {
                return Err("seccompProfile type Localhost requires localhostProfile".into());
            }
            Ok(Some("Localhost".to_string()))
        }
        t => Err(format!("unsupported seccompProfile type {t:?}")),
    }
}

fn fs_group(pod: &Value) -> Option<u32> {
    pod["spec"]["securityContext"]["fsGroup"]
        .as_u64()
        .and_then(|g| u32::try_from(g).ok())
}

fn share_with_group(path: &Path, gid: u32, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    if std::os::unix::fs::chown(path, None, Some(gid)).is_ok() {
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode | 0o040));
    }
}

fn extra_gids(pod: &Value) -> Vec<u32> {
    let mut out: Vec<u32> = pod["spec"]["securityContext"]["supplementalGroups"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|g| g.as_u64().and_then(|g| u32::try_from(g).ok()))
        .collect();
    out.extend(fs_group(pod));
    out.sort_unstable();
    out.dedup();
    out
}

const SAFE_SYSCTLS: &[&str] = &[
    "kernel.shm_rmid_forced",
    "net.ipv4.ip_local_port_range",
    "net.ipv4.tcp_syncookies",
    "net.ipv4.ping_group_range",
    "net.ipv4.ip_unprivileged_port_start",
    "net.ipv4.ip_local_reserved_ports",
    "net.ipv4.tcp_keepalive_time",
    "net.ipv4.tcp_fin_timeout",
    "net.ipv4.tcp_keepalive_intvl",
    "net.ipv4.tcp_keepalive_probes",
];

pub fn forbidden_sysctl(pod: &Value) -> Option<String> {
    pod["spec"]["securityContext"]["sysctls"]
        .as_array()?
        .iter()
        .map(|x| s(x, "/name"))
        .find(|n| !SAFE_SYSCTLS.contains(&n.replace('/', ".").as_str()))
        .map(str::to_string)
}

const CRI_DEFAULT_SYSCTLS: &[(&str, &str)] = &[
    ("net.ipv4.ip_unprivileged_port_start", "0"),
    ("net.ipv4.ping_group_range", "0 2147483647"),
];

fn sysctls(pod: &Value, host_net: bool) -> Result<Vec<(String, String)>, String> {
    let mut out = Vec::new();
    for x in pod["spec"]["securityContext"]["sysctls"]
        .as_array()
        .into_iter()
        .flatten()
    {
        let name = s(x, "/name");
        let canon = name.replace('/', ".");
        if !SAFE_SYSCTLS.contains(&canon.as_str()) {
            return Err(format!("sysctl {name:?} is not in the safe list"));
        }
        out.push((canon, s(x, "/value").to_string()));
    }
    if !host_net {
        for (name, value) in CRI_DEFAULT_SYSCTLS {
            if !out.iter().any(|(k, _)| k == name) {
                out.push(((*name).to_string(), (*value).to_string()));
            }
        }
    }
    Ok(out)
}

fn capabilities(c: &Value, allowed: &[String]) -> Result<(Vec<String>, Vec<String>), String> {
    let list = |k: &str| -> Result<Vec<String>, String> {
        c["securityContext"]["capabilities"][k]
            .as_array()
            .into_iter()
            .flatten()
            .map(|v| {
                let raw = v.as_str().unwrap_or_default().to_ascii_uppercase();
                let n = raw.strip_prefix("CAP_").unwrap_or(&raw).to_string();
                let ok = !n.is_empty() && n.bytes().all(|b| b.is_ascii_uppercase() || b == b'_');
                ok.then_some(n)
                    .ok_or_else(|| format!("invalid capability {v}"))
            })
            .collect()
    };
    let (add, drop) = (list("add")?, list("drop")?);
    for cap in &add {
        if !DEFAULT_CAPS.contains(&cap.as_str()) && !allowed.iter().any(|a| a == cap) {
            return Err(format!(
                "adding capability {cap} is not allowed on this node: start the agent with --allow-capability {cap}"
            ));
        }
    }
    Ok((add, drop))
}

struct DnsSetting {
    mode: DnsMode,
    nameservers: Vec<String>,
    search: Vec<String>,
    options: Vec<String>,
}

fn dns_config(cfg: &Value) -> Result<DnsSetting, String> {
    let mut nameservers = Vec::new();
    if let Some(list) = cfg["nameservers"].as_array() {
        if list.len() > 3 {
            return Err("dnsConfig: more than three nameservers".into());
        }
        for n in list.iter().filter_map(Value::as_str) {
            let ip = n
                .parse::<IpAddr>()
                .map_err(|_| format!("dnsConfig: nameserver {n} is not an IP address"))?;
            nameservers.push(ip.to_string());
        }
    }
    let mut searches = Vec::new();
    if let Some(list) = cfg["searches"].as_array() {
        if list.len() > 32 {
            return Err("dnsConfig: more than 32 search domains".into());
        }
        for d in list.iter().filter_map(Value::as_str) {
            if d.is_empty()
                || d.len() > 256
                || !d.bytes().all(|b| b.is_ascii_graphic() || b == b'.')
            {
                return Err(format!("dnsConfig: invalid search domain {d}"));
            }
            searches.push(d.to_string());
        }
        let search_bytes =
            searches.iter().map(String::len).sum::<usize>() + searches.len().saturating_sub(1);
        if search_bytes > 2048 {
            return Err("dnsConfig: search domains exceed 2048 characters".into());
        }
    }
    let mut options = Vec::new();
    if let Some(list) = cfg["options"].as_array() {
        if list.len() > 256 {
            return Err("dnsConfig: more than 256 options".into());
        }
        for o in list {
            let oname = s(o, "/name");
            if oname.is_empty() || !oname.bytes().all(|b| b.is_ascii_graphic()) {
                return Err("dnsConfig: option without a name".into());
            }
            let value = s(o, "/value");
            if value.is_empty() {
                options.push(oname.to_string());
            } else if value.bytes().all(|b| b.is_ascii_graphic()) {
                options.push(format!("{oname}:{value}"));
            } else {
                return Err(format!("dnsConfig: invalid option value for {oname}"));
            }
        }
    }
    Ok(DnsSetting {
        mode: DnsMode::Custom,
        nameservers,
        search: searches,
        options,
    })
}

fn pod_dns(
    pod: &Value,
    namespace: &str,
    domain: &str,
    host_net: bool,
) -> Result<DnsSetting, String> {
    let extra = dns_config(&pod["spec"]["dnsConfig"])?;
    enum Base {
        Cluster,
        Host,
        None,
    }
    let kind = match s(pod, "/spec/dnsPolicy") {
        "" | "ClusterFirst" if !host_net => Base::Cluster,
        "" | "ClusterFirst" => Base::Host,
        "ClusterFirstWithHostNet" => Base::Cluster,
        "Default" => Base::Host,
        "None" => Base::None,
        other => return Err(format!("unsupported dnsPolicy {other}")),
    };
    match kind {
        Base::None => Ok(extra),
        Base::Host => Ok(DnsSetting {
            mode: DnsMode::Host,
            nameservers: extra.nameservers,
            search: extra.search,
            options: extra.options,
        }),
        Base::Cluster => {
            let mut search = vec![
                format!("{namespace}.svc.{domain}"),
                format!("svc.{domain}"),
                domain.into(),
            ];
            search.extend(extra.search);
            Ok(DnsSetting {
                mode: DnsMode::Cluster,
                nameservers: extra.nameservers,
                search: krab_runtime::policy::omit_dns_duplicates(search),
                options: krab_runtime::policy::merge_dns_options(
                    &["ndots:5".into()],
                    &extra.options,
                ),
            })
        }
    }
}

fn dns_subdomain_error(host: &str) -> Option<&'static str> {
    let label = |l: &str| {
        !l.is_empty()
            && l.len() <= 63
            && l.bytes().enumerate().all(|(i, b)| match b {
                b'a'..=b'z' | b'0'..=b'9' => true,
                b'-' | b'.' => i > 0 && i + 1 < l.len(),
                _ => false,
            })
    };
    if host.is_empty() || host.len() > 253 || !host.split('.').all(label) {
        return Some(
            "a lowercase RFC 1123 subdomain must consist of lower case alphanumeric characters, '-' or '.', and must start and end with an alphanumeric character",
        );
    }
    None
}

fn truncate_hostname(pod: &str, hostname: &str) -> Result<String, String> {
    if hostname.len() <= 63 {
        return Ok(hostname.to_string());
    }
    let mut truncated: String = hostname.chars().take(63).collect();
    while truncated.ends_with('-') || truncated.ends_with('.') {
        truncated.pop();
    }
    if truncated.is_empty() {
        Err(format!(
            "hostname for pod \"{pod}\" was invalid: {hostname:?}"
        ))
    } else {
        Ok(truncated)
    }
}

pub(super) fn memory_limit(c: &Value) -> Option<i64> {
    c["resources"]["limits"]["memory"]
        .as_str()
        .and_then(quantity)
        .map(|bytes| bytes as i64)
}

pub(super) fn nano_cpu_limit(c: &Value) -> Option<i64> {
    c["resources"]["limits"]["cpu"].as_str().and_then(|value| {
        util::cpu_nano(value).or_else(|| quantity(value).map(|cpu| (cpu * 1e9) as i64))
    })
}

pub(super) fn cpu_shares(c: &Value) -> u64 {
    let cpu = c
        .pointer("/resources/requests/cpu")
        .or_else(|| c.pointer("/resources/limits/cpu"))
        .unwrap_or(&Value::Null);
    let milli_cpu = cpu
        .as_str()
        .and_then(|value| {
            if let Some(milli) = value.strip_suffix('m') {
                milli.parse::<f64>().ok()
            } else {
                quantity(value).map(|cpu| cpu * 1000.0)
            }
        })
        .or_else(|| cpu.as_f64().map(|cpu| cpu * 1000.0))
        .filter(|milli| milli.is_finite() && *milli >= 0.0)
        .unwrap_or_default();
    let milli_cpu = milli_cpu.ceil() as u64;
    (milli_cpu.saturating_mul(1024) / 1000).clamp(2, 262_144)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum QosClass {
    Guaranteed,
    Burstable,
    BestEffort,
}

fn qty_value(v: &Value) -> i64 {
    match v.as_str().and_then(quantity).or_else(|| v.as_f64()) {
        Some(x) if x.is_finite() => x.ceil() as i64,
        _ => 0,
    }
}

fn mem_request(res: &Value) -> i64 {
    qty_value(&res["requests"]["memory"])
}

fn requirements_qos(res: &Value) -> QosClass {
    if !res.is_object() {
        return QosClass::BestEffort;
    }
    let empty = |k: &str| res[k].as_object().map(|m| m.is_empty()).unwrap_or(true);
    if empty("requests") && empty("limits") {
        return QosClass::BestEffort;
    }
    let mut qos: Option<QosClass> = None;
    for resource in ["cpu", "memory"] {
        let req = qty_value(&res["requests"][resource]);
        let lim = qty_value(&res["limits"][resource]);
        let cq = if req != lim {
            QosClass::Burstable
        } else if req == 0 {
            QosClass::BestEffort
        } else {
            QosClass::Guaranteed
        };
        if cq == QosClass::Burstable {
            return cq;
        }
        match qos {
            None => qos = Some(cq),
            Some(prev) if prev != cq => return QosClass::Burstable,
            _ => {}
        }
    }
    qos.unwrap_or(QosClass::BestEffort)
}

fn pod_level_set(resources: &Value) -> bool {
    ["requests", "limits"].iter().any(|k| {
        ["cpu", "memory", "ephemeral-storage"]
            .iter()
            .any(|r| resources[*k].get(*r).is_some())
    })
}

fn spec_containers<'a>(pod: &'a Value, path: &str) -> &'a [Value] {
    pod["spec"][path]
        .as_array()
        .map(|a| a.as_slice())
        .unwrap_or(&[])
}

fn is_restartable_init(c: &Value) -> bool {
    c["restartPolicy"].as_str() == Some("Always")
}

fn pod_qos(pod: &Value) -> QosClass {
    match pod["status"]["qosClass"].as_str() {
        Some("Guaranteed") => return QosClass::Guaranteed,
        Some("Burstable") => return QosClass::Burstable,
        Some("BestEffort") => return QosClass::BestEffort,
        _ => {}
    }
    let resources = &pod["spec"]["resources"];
    if resources.is_object() && pod_level_set(resources) {
        return requirements_qos(resources);
    }
    let mut qos: Option<QosClass> = None;
    for c in spec_containers(pod, "initContainers")
        .iter()
        .chain(spec_containers(pod, "containers"))
    {
        let cq = requirements_qos(&c["resources"]);
        if cq == QosClass::Burstable {
            return cq;
        }
        match qos {
            None => qos = Some(cq),
            Some(prev) if prev != cq => return QosClass::Burstable,
            _ => {}
        }
    }
    qos.unwrap_or(QosClass::BestEffort)
}

fn is_sidecar_container(pod: &Value, container: &Value) -> bool {
    container["restartPolicy"].as_str() == Some("Always")
        && container["name"].as_str().is_some_and(|name| {
            spec_containers(pod, "initContainers")
                .iter()
                .any(|c| c["name"].as_str() == Some(name))
        })
}

fn min_regular_container_memory(pod: &Value) -> i64 {
    spec_containers(pod, "containers")
        .iter()
        .map(|c| mem_request(&c["resources"]))
        .min()
        .unwrap_or_default()
}

fn node_critical_pod(pod: &Value) -> bool {
    pod["spec"]["priorityClassName"].as_str() == Some("system-node-critical")
        && (super::static_pods::is_static(pod)
            || super::static_pods::is_mirror(pod)
            || pod["spec"]["priority"].as_f64().unwrap_or(f64::MIN) >= 2_000_000_000.0)
}

fn aggregate_container_memory_requests(pod: &Value) -> i64 {
    let mut result: i64 = spec_containers(pod, "containers")
        .iter()
        .map(|c| mem_request(&c["resources"]))
        .sum();
    let mut restartable = 0i64;
    let mut init_max = 0i64;
    for c in spec_containers(pod, "initContainers") {
        let m = mem_request(&c["resources"]);
        let effective = if is_restartable_init(c) {
            result += m;
            restartable += m;
            restartable
        } else {
            m + restartable
        };
        init_max = init_max.max(effective);
    }
    result.max(init_max)
}

fn remaining_pod_mem_req_per_container(pod: &Value) -> i64 {
    let resources = &pod["spec"]["resources"];
    if !resources.is_object() {
        return 0;
    }
    let requested = qty_value(&resources["requests"]["memory"]);
    if requested == 0 {
        return 0;
    }
    let n = spec_containers(pod, "containers").len() + spec_containers(pod, "initContainers").len();
    if n == 0 {
        return 0;
    }
    (requested - aggregate_container_memory_requests(pod)).max(0) / n as i64
}

fn burstable_oom_score_adj(request_bytes: i64, mem_capacity_bytes: i128) -> i64 {
    1_000 - (1_000 * request_bytes.max(0) as i128 / mem_capacity_bytes) as i64
}

/// OOM score adjustment matching kubelet's qos.GetContainerOOMScoreAdjust:
/// system-node-critical pods (kubelet's IsNodeCriticalPod: the class name plus
/// static, mirror or system-critical priority) and Guaranteed pods are last to
/// be killed (-997), BestEffort is 1000, and a Burstable container scores its
/// own memory request plus the pod-level remainder share against the node's
/// memory capacity; a sidecar never scores above the pod's smallest regular
/// container. The result is floored at 3 and 1000 becomes 999.
pub fn container_oom_score_adj(pod: &Value, container: &Value, mem_capacity_bytes: i64) -> i64 {
    if node_critical_pod(pod) {
        return -997;
    }
    match pod_qos(pod) {
        QosClass::Guaranteed => -997,
        QosClass::BestEffort => 1000,
        QosClass::Burstable => {
            if mem_capacity_bytes <= 0 {
                return 999;
            }
            let capacity = mem_capacity_bytes as i128;
            let remaining = remaining_pod_mem_req_per_container(pod);
            let mut adj =
                burstable_oom_score_adj(mem_request(&container["resources"]) + remaining, capacity);
            if is_sidecar_container(pod, container) {
                let min_adj = burstable_oom_score_adj(
                    min_regular_container_memory(pod) + remaining,
                    capacity,
                );
                adj = adj.min(min_adj);
            }
            match adj {
                ..3 => 3,
                1_000 => 999,
                adj => adj,
            }
        }
    }
}

pub fn container_spec(
    ctx: &Ctx,
    c: &Value,
    init: bool,
    vols: &HashMap<String, VolSrc>,
    network: &str,
    aliases: Vec<String>,
) -> Result<ContainerSpec, String> {
    container_spec_with_volume_paths(ctx, c, init, vols, network, aliases, &|_| Ok(None))
}

pub(super) fn container_spec_with_volume_paths(
    ctx: &Ctx,
    c: &Value,
    init: bool,
    vols: &HashMap<String, VolSrc>,
    network: &str,
    aliases: Vec<String>,
    local_volume: &impl Fn(&str) -> std::io::Result<Option<PathBuf>>,
) -> Result<ContainerSpec, String> {
    let pod = ctx.pod;
    let env = build_env(ctx, c)?;
    let strs = |v: &Value| -> Vec<String> {
        v.as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str())
                    .map(|x| expand(x, &env))
                    .collect()
            })
            .unwrap_or_default()
    };
    let cname = s(c, "/name");
    let mut labels = BTreeMap::new();
    labels.insert(MANAGED_LABEL.to_string(), "true".to_string());
    labels.insert("krab.io/pod".into(), name(pod).into());
    labels.insert("krab.io/namespace".into(), ns(pod).into());
    labels.insert("krab.io/uid".into(), uid(pod).into());
    labels.insert("krab.io/container".into(), cname.into());
    labels.insert("krab.io/node".into(), ctx.node.into());
    labels.insert(SPEC_HASH.into(), spec_hash(c));
    if init {
        labels.insert("krab.io/init".into(), "true".into());
    }
    let host_net = pod["spec"]["hostNetwork"].as_bool() == Some(true);
    let override_host = if host_net {
        None
    } else {
        match s(pod, "/spec/hostnameOverride") {
            "" => None,
            h => {
                if let Some(reason) = dns_subdomain_error(h) {
                    return Err(format!(
                        "pod HostnameOverride {h:?} is not a valid DNS subdomain: {reason}"
                    ));
                }
                Some(h)
            }
        }
    };
    let hostname = match override_host {
        Some(h) => h,
        None if host_net => ctx.node,
        None => match s(pod, "/spec/hostname") {
            "" => name(pod),
            h => h,
        },
    };
    let namespace = ns(pod);
    let hostname_domain = match (override_host, s(pod, "/spec/subdomain")) {
        (Some(_), _) | (None, "") => None,
        (None, sub) => Some(format!("{sub}.{namespace}.svc.{}", ctx.cluster_domain)),
    };
    let ports = c["ports"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| {
            Some(PortSpec {
                container_port: u16::try_from(p["containerPort"].as_u64()?).ok()?,
                protocol: p["protocol"].as_str().unwrap_or("TCP").to_string(),
                host_port: p["hostPort"].as_u64().and_then(|x| u16::try_from(x).ok()),
                host_ip: p["hostIP"].as_str().map(str::to_string),
            })
        })
        .collect();
    let run_as = |k: &str| {
        c["securityContext"][k]
            .as_i64()
            .or_else(|| pod["spec"]["securityContext"][k].as_i64())
    };
    let user = run_as("runAsUser").map(|u| match run_as("runAsGroup") {
        Some(g) => format!("{u}:{g}"),
        None => u.to_string(),
    });
    let seccomp = seccomp_profile(pod, c)?;
    if host_net && !ctx.allow_host_network {
        return Err(
            "hostNetwork is not allowed on this node: start the agent with --allow-host-network"
                .into(),
        );
    }
    if host_net && ctx.host_ips.is_empty() {
        return Err("hostNetwork: the node has no InternalIP yet".into());
    }
    let privileged = c["securityContext"]["privileged"].as_bool() == Some(true);
    if privileged && !ctx.allow_privileged {
        return Err(
            "privileged containers are not allowed on this node: start the agent with --allow-privileged"
                .into(),
        );
    }
    let (cap_add, cap_drop) = capabilities(c, ctx.allow_caps)?;
    let sysctls = sysctls(pod, host_net)?;
    if host_net && sysctls.iter().any(|(k, _)| k.starts_with("net.")) {
        return Err("net.* sysctls are not allowed with hostNetwork".into());
    }
    let dns = pod_dns(pod, namespace, ctx.cluster_domain, host_net)?;
    Ok(ContainerSpec {
        name: container_name(namespace, name(pod), cname),
        image: s(c, "/image").to_string(),
        command: strs(&c["command"]),
        args: strs(&c["args"]),
        env: env.iter().map(|(k, v)| format!("{k}={v}")).collect(),
        working_dir: c["workingDir"].as_str().map(str::to_string),
        ports,
        labels,
        restart: RestartPolicy::Never,
        memory_bytes: memory_limit(c),
        nano_cpus: nano_cpu_limit(c),
        cpu_shares: Some(cpu_shares(c)),
        oom_score_adj: 0,
        mounts: mounts_with_env(c, vols, ctx.subpaths, &env, local_volume)?,
        hostname: Some(truncate_hostname(name(pod), hostname)?),
        hostname_domain,
        dns_search: dns.search,
        dns_options: dns.options,
        dns_mode: dns.mode,
        dns_nameservers: dns.nameservers,
        network: (!host_net).then(|| network.to_string()),
        host_network: host_net.then(|| {
            ctx.host_ips
                .first()
                .copied()
                .unwrap_or_default()
                .to_string()
        }),
        share_process_namespace: pod["spec"]["shareProcessNamespace"].as_bool() == Some(true),
        cap_add,
        cap_drop,
        privileged,
        aliases: if host_net { Vec::new() } else { aliases },
        sysctls,
        extra_gids: extra_gids(pod),
        host_aliases: pod["spec"]["hostAliases"]
            .as_array()
            .into_iter()
            .flatten()
            .flat_map(|h| {
                let ip = s(h, "/ip").to_string();
                h["hostnames"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|n| n.as_str().map(|n| (ip.clone(), n.to_string())))
                    .collect::<Vec<_>>()
            })
            .collect(),
        user,
        tty: c["tty"].as_bool() == Some(true),
        stdin: c["stdin"].as_bool() == Some(true),
        allow_privilege_escalation: privileged
            || c["securityContext"]["allowPrivilegeEscalation"].as_bool() == Some(true),
        read_only_root: c["securityContext"]["readOnlyRootFilesystem"].as_bool() == Some(true),
        seccomp: seccomp.filter(|_| !privileged),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn guaranteed_and_node_critical_pods_are_last_to_be_killed() {
        let guaranteed = json!({"spec": {"containers": [{"name": "c1", "resources": {
            "requests": {"cpu": "20m", "memory": "35Mi"},
            "limits": {"cpu": "20m", "memory": "35Mi"}}}]}});
        assert_eq!(
            container_oom_score_adj(&guaranteed, &guaranteed["spec"]["containers"][0], 8 << 30),
            -997
        );
        let best_effort = json!({"spec": {"containers": [{"name": "c1"}]}});
        assert_eq!(
            container_oom_score_adj(&best_effort, &best_effort["spec"]["containers"][0], 8 << 30),
            1000
        );
        let node_critical = json!({"spec": {
            "priorityClassName": "system-node-critical",
            "priority": 2_000_001_000i64,
            "containers": [{"name": "c1", "resources": {"requests": {"memory": "35Mi"}}}]}});
        assert_eq!(
            container_oom_score_adj(
                &node_critical,
                &node_critical["spec"]["containers"][0],
                8 << 30
            ),
            -997
        );
        // The static or mirror source qualifies the class without a priority.
        let static_critical = json!({
            "metadata": {"annotations": {"krab.io/source": "static"}},
            "spec": {"priorityClassName": "system-node-critical",
                     "containers": [{"name": "c1"}]}});
        assert_eq!(
            container_oom_score_adj(
                &static_critical,
                &static_critical["spec"]["containers"][0],
                8 << 30
            ),
            -997
        );
        // system-cluster-critical is critical but scores like any other pod
        // (upstream policy_test.go "cluster-critical"), and a bare critical
        // priority without the node class must not reach -997 either.
        let cluster_critical = json!({"spec": {
            "priorityClassName": "system-cluster-critical",
            "priority": 2_000_000_000i64,
            "containers": [{"name": "c1", "resources": {"requests": {"memory": "2Gi"}}}]}});
        assert_eq!(
            container_oom_score_adj(
                &cluster_critical,
                &cluster_critical["spec"]["containers"][0],
                8 << 30
            ),
            750
        );
        let critical = json!({"spec": {"priority": 2_000_000_000i64, "containers":
            [{"name": "c1", "resources": {"requests": {"memory": "35Mi"}}}]}});
        assert_eq!(
            container_oom_score_adj(&critical, &critical["spec"]["containers"][0], 8 << 30),
            996
        );
    }

    #[test]
    fn burstable_oom_score_shares_memory_request_against_capacity() {
        let pod = |mem: &str| {
            json!({"spec": {"containers": [{"name": "c1", "resources": {
                "requests": {"cpu": "100m", "memory": mem},
                "limits": {"cpu": "200m", "memory": "1Gi"}}}]}})
        };
        let two = pod("2Gi");
        assert_eq!(
            container_oom_score_adj(&two, &two["spec"]["containers"][0], 8 << 30),
            750
        );
        let whole = pod("8Gi");
        assert_eq!(
            container_oom_score_adj(&whole, &whole["spec"]["containers"][0], 8 << 30),
            3
        );
        let cpu_only = json!({"spec": {"containers": [{"name": "c1", "resources": {
            "requests": {"cpu": "100m"}, "limits": {"cpu": "200m"}}}]}});
        assert_eq!(
            container_oom_score_adj(&cpu_only, &cpu_only["spec"]["containers"][0], 8 << 30),
            999
        );
    }

    #[test]
    fn sidecars_score_their_own_request_clamped_to_the_minimal_regular() {
        // Upstream policy_test.go small/big sidecar fixtures: every container
        // scores its own memory request (no init inheritance), and a sidecar
        // is pulled down to the smallest regular container's score.
        let pod = |sidecar_mem: &str| {
            json!({"spec": {
                "initContainers": [
                    {"name": "setup", "resources": {"requests": {"memory": "1Gi"}}},
                    {"name": "side", "restartPolicy": "Always",
                     "resources": {"requests": {"memory": sidecar_mem}}}
                ],
                "containers": [{"name": "main-1", "resources": {"requests": {"memory": "1Gi"}}}]
            }})
        };
        let small = pod("500Mi");
        let (setup, side) = (
            &small["spec"]["initContainers"][0],
            &small["spec"]["initContainers"][1],
        );
        let main = &small["spec"]["containers"][0];
        assert_eq!(container_oom_score_adj(&small, side, 8 << 30), 875);
        assert_eq!(container_oom_score_adj(&small, setup, 8 << 30), 875);
        assert_eq!(container_oom_score_adj(&small, main, 8 << 30), 875);
        let big = pod("4Gi");
        assert_eq!(
            container_oom_score_adj(&big, &big["spec"]["initContainers"][1], 8 << 30),
            500
        );
        assert_eq!(container_oom_score_adj(&big, main, 8 << 30), 875);
    }

    #[test]
    fn pod_level_memory_request_is_shared_across_containers() {
        let pod = json!({"spec": {
            "resources": {"requests": {"memory": "4Gi"}, "limits": {"memory": "4Gi"}},
            "containers": [{"name": "c1", "resources": {
                "requests": {"cpu": "100m", "memory": "1Gi"},
                "limits": {"cpu": "200m", "memory": "1Gi"}}}]
        }});
        let c = &pod["spec"]["containers"][0];
        assert_eq!(container_oom_score_adj(&pod, c, 8 << 30), 500);
    }

    #[test]
    fn pod_level_sidecar_clamp_includes_the_shared_remainder() {
        let pod = json!({"spec": {
            "resources": {"requests": {"memory": "4Gi"}, "limits": {"memory": "4Gi"}},
            "initContainers": [{"name": "side", "restartPolicy": "Always",
                "resources": {"requests": {"memory": "512Mi"}, "limits": {"memory": "2Gi"}}}],
            "containers": [{"name": "c1", "resources": {
                "requests": {"memory": "1Gi"}, "limits": {"memory": "1Gi"}}}]
        }});
        let side = &pod["spec"]["initContainers"][0];
        let c1 = &pod["spec"]["containers"][0];
        assert_eq!(container_oom_score_adj(&pod, side, 8 << 30), 719);
        assert_eq!(container_oom_score_adj(&pod, c1, 8 << 30), 719);
    }

    #[test]
    fn published_qos_class_wins_and_mixed_shapes_are_burstable() {
        let published = json!({"spec": {"containers":
            [{"name": "c1", "resources": {"requests": {"cpu": "100m"}}}]},
            "status": {"qosClass": "Guaranteed"}});
        assert_eq!(
            container_oom_score_adj(&published, &published["spec"]["containers"][0], 1024),
            -997
        );
        let mixed = json!({"spec": {"containers": [
            {"name": "a", "resources": {"requests": {"cpu": "1", "memory": "1Gi"},
                                        "limits": {"cpu": "1", "memory": "1Gi"}}},
            {"name": "b"}
        ]}});
        assert_eq!(
            container_oom_score_adj(&mixed, &mixed["spec"]["containers"][1], 4 << 30),
            999
        );
    }

    #[test]
    fn env_resolution() {
        let st = MemStore::new(1 << 20, 16);
        util::create(
            &st,
            "configmaps/default/cfg",
            json!({"metadata": {"name": "cfg"}, "data": {"MODE": "prod", "X": "1"}}),
        );
        util::create(
            &st,
            "secrets/default/sec",
            json!({"metadata": {"name": "sec"}, "data": {"PASS": "aHVudGVyMg=="}}),
        );
        util::create(
            &st,
            "services/default/my-db",
            json!({"metadata": {"name": "my-db"}, "spec": {"ports": [{"name": "pg", "port": 5432}]}}),
        );
        let pod = json!({"metadata": {"name": "p", "namespace": "default", "uid": "u1", "labels": {"app": "a"}}, "spec": {}});
        let c = json!({"name": "c", "resources": {"requests": {"cpu": "100m"}, "limits": {"memory": "64Mi", "cpu": "500m"}},
        "envFrom": [{"configMapRef": {"name": "cfg"}, "prefix": "CFG_"}],
        "env": [
            {"name": "A", "value": "x"},
            {"name": "B", "value": "$(A)-y"},
            {"name": "MODE", "valueFrom": {"configMapKeyRef": {"name": "cfg", "key": "MODE"}}},
            {"name": "PASS", "valueFrom": {"secretKeyRef": {"name": "sec", "key": "PASS"}}},
            {"name": "POD", "valueFrom": {"fieldRef": {"fieldPath": "metadata.name"}}},
            {"name": "APP", "valueFrom": {"fieldRef": {"fieldPath": "metadata.labels['app']"}}},
            {"name": "IP", "valueFrom": {"fieldRef": {"fieldPath": "status.podIP"}}},
            {"name": "IPS", "valueFrom": {"fieldRef": {"fieldPath": "status.podIPs"}}},
            {"name": "MEM", "valueFrom": {"resourceFieldRef": {"resource": "limits.memory", "divisor": "1Mi"}}},
            {"name": "CPU", "valueFrom": {"resourceFieldRef": {"resource": "limits.cpu", "divisor": "1m"}}}
        ]});
        let ctx = Ctx {
            store: &st,
            pod: &pod,
            node: "n1",
            cluster_domain: super::super::DEFAULT_CLUSTER_DOMAIN,
            pod_ip: "10.1.1.1",
            pod_ip6: "fd00:1::5",
            host_ips: &[],
            subpaths: None,
            allow_host_network: false,
            allow_caps: &[],
            allow_privileged: false,
        };
        let env: BTreeMap<String, String> = build_env(&ctx, &c).unwrap().into_iter().collect();
        assert_eq!(env["CFG_MODE"], "prod");
        assert_eq!(env["B"], "x-y");
        assert_eq!(env["MODE"], "prod");
        assert_eq!(env["PASS"], "hunter2");
        assert_eq!(env["POD"], "p");
        assert_eq!(env["APP"], "a");
        assert_eq!(env["IP"], "10.1.1.1");
        assert_eq!(env["IPS"], "10.1.1.1,fd00:1::5");
        assert_eq!(env["MEM"], "64");
        assert_eq!(env["CPU"], "500");
        assert_eq!(env["MY_DB_SERVICE_HOST"], "my-db.default.svc.cluster.local");
        assert_eq!(env["MY_DB_SERVICE_PORT"], "5432");
        assert_eq!(env["MY_DB_SERVICE_PORT_PG"], "5432");
        let bad = json!({"name": "c", "env": [{"name": "Z", "valueFrom": {"secretKeyRef": {"name": "nope", "key": "k"}}}]});
        assert!(build_env(&ctx, &bad).is_err());
        let spec = container_spec(&ctx, &c, false, &HashMap::new(), "krab", vec![]).unwrap();
        assert_eq!(spec.name, "krab_default_p_c");
        assert_eq!(spec.memory_bytes, Some(64 << 20));
        assert_eq!(spec.nano_cpus, Some(500_000_000));
        assert_eq!(spec.cpu_shares, Some(102));
        assert_eq!(spec.restart, RestartPolicy::Never);
        assert_eq!(spec.labels["krab.io/uid"], "u1");
        assert_eq!(spec.labels[SPEC_HASH], spec_hash(&c));
        let mut c2 = c.clone();
        c2["image"] = json!("other:1");
        assert_ne!(spec_hash(&c2), spec_hash(&c));
    }

    #[test]
    fn cpu_limit_quantities_become_whole_milli_nanos() {
        let limit = |q: &str| nano_cpu_limit(&json!({"resources": {"limits": {"cpu": q}}}));
        assert_eq!(limit("1001m"), Some(1_001_000_000));
        assert_eq!(limit("750m"), Some(750_000_000));
        assert_eq!(limit("500u"), Some(1_000_000));
        assert_eq!(limit("0.5"), Some(500_000_000));
        assert_eq!(limit("1e3"), Some(1_000_000_000_000));
        assert_eq!(limit("0"), Some(0));
    }

    #[test]
    fn cpu_request_shares_use_the_kubelet_scale_and_bounds() {
        let shares = |request| cpu_shares(&json!({"resources": {"requests": {"cpu": request}}}));
        assert_eq!(shares("0"), 2);
        assert_eq!(shares("1m"), 2);
        assert_eq!(shares("9m"), 9);
        assert_eq!(shares("175m"), 179);
        assert_eq!(shares("1"), 1024);
        assert_eq!(shares("512"), 262_144);
        assert_eq!(
            cpu_shares(&json!({"resources": {"requests": {"cpu": 0.25}}})),
            256
        );
        assert_eq!(cpu_shares(&json!({})), 2);
        assert_eq!(
            cpu_shares(&json!({"resources": {"limits": {"cpu": "500m"}}})),
            512
        );
        assert_eq!(
            cpu_shares(&json!({"resources": {
                "requests": {"cpu": "100m"}, "limits": {"cpu": "500m"}
            }})),
            102
        );
    }

    #[test]
    fn seccomp_profile_resolution() {
        let st = MemStore::new(1 << 20, 16);
        let pod = |sc: Value| {
            json!({"metadata": {"name": "p", "namespace": "default", "uid": "u1"},
                   "spec": {"securityContext": sc}})
        };
        let c = |sc: Value| json!({"name": "c", "securityContext": sc});
        let build = |pod: &Value, c: &Value| {
            let ctx = Ctx {
                store: &st,
                pod,
                node: "n1",
                cluster_domain: super::super::DEFAULT_CLUSTER_DOMAIN,
                pod_ip: "",
                pod_ip6: "",
                host_ips: &[],
                subpaths: None,
                allow_host_network: false,
                allow_caps: &[],
                allow_privileged: false,
            };
            container_spec(&ctx, c, false, &HashMap::new(), "krab", vec![])
        };
        assert_eq!(build(&pod(json!({})), &c(json!({}))).unwrap().seccomp, None);
        let p = pod(json!({"seccompProfile": {"type": "RuntimeDefault"}}));
        assert_eq!(
            build(&p, &c(json!({}))).unwrap().seccomp.as_deref(),
            Some("RuntimeDefault")
        );
        assert_eq!(
            build(&p, &c(json!({"seccompProfile": null})))
                .unwrap()
                .seccomp
                .as_deref(),
            Some("RuntimeDefault")
        );
        let over = c(json!({"seccompProfile": {"type": "Unconfined"}}));
        assert_eq!(
            build(&p, &over).unwrap().seccomp.as_deref(),
            Some("Unconfined")
        );
        for bad in [
            c(json!({"seccompProfile": {"type": "runtimeDefault"}})),
            c(json!({"seccompProfile": {"type": "DockerDefault"}})),
            c(json!({"seccompProfile": {}})),
            c(json!({"seccompProfile": {"type": "Localhost"}})),
        ] {
            assert!(build(&pod(json!({})), &bad).is_err(), "{bad}");
        }
        let local =
            c(json!({"seccompProfile": {"type": "Localhost", "localhostProfile": "x.json"}}));
        assert_eq!(
            build(&pod(json!({})), &local).unwrap().seccomp.as_deref(),
            Some("Localhost")
        );
    }

    #[test]
    fn sub_path_expr_reuses_the_empty_dir_and_retries_with_updated_annotations() {
        let store = MemStore::new(1 << 20, 16);
        let root = std::env::temp_dir().join(format!("krab-subpath-expr-{}", util::rand_suffix(8)));
        fs::create_dir(&root).unwrap();
        let mut pod = json!({
            "metadata": {"name": "p", "namespace": "default", "uid": "u1"},
            "spec": {"volumes": [{"name": "data", "emptyDir": {}}]}
        });
        let container = json!({
            "name": "c",
            "env": [
                {"name": "POD", "valueFrom": {"fieldRef": {"fieldPath": "metadata.name"}}},
                {"name": "DIR", "valueFrom": {"fieldRef": {"fieldPath": "metadata.annotations['dir']"}}}
            ],
            "volumeMounts": [
                {"name": "data", "mountPath": "/path", "subPathExpr": "$(DIR)/$(POD)"},
                {"name": "data", "mountPath": "/whole"}
            ],
        });
        let vols = prepare_volumes(&store, &pod, &root, &[], false).unwrap();
        let build = |pod: &Value| {
            let ctx = Ctx {
                store: &store,
                pod,
                node: "n1",
                cluster_domain: super::super::DEFAULT_CLUSTER_DOMAIN,
                pod_ip: "",
                pod_ip6: "",
                host_ips: &[],
                subpaths: None,
                allow_host_network: false,
                allow_caps: &[],
                allow_privileged: false,
            };
            container_spec_with_volume_paths(
                &ctx,
                &container,
                false,
                &vols,
                "krab",
                vec![],
                &|name| {
                    assert_eq!(name, "krab_u1_data");
                    Ok(Some(root.clone()))
                },
            )
        };
        assert_eq!(build(&pod).unwrap_err(), "missing value for DIR");
        for invalid in ["/tmp", "..", "safe/../other"] {
            pod["metadata"]["annotations"]["dir"] = json!(invalid);
            assert!(build(&pod).unwrap_err().contains("stay within the volume"));
        }
        pod["metadata"]["annotations"]["dir"] = json!("ready");
        let spec = build(&pod).unwrap();
        let expected = fs::canonicalize(&root).unwrap().join("ready/p");
        assert!(expected.is_file());
        assert!(
            matches!(&spec.mounts[0], Mount::Bind { src, dst, read_only: false }
            if Path::new(src) == expected && dst == "/path")
        );
        assert!(matches!(&spec.mounts[1], Mount::Volume { name, dst, .. }
            if name == "krab_u1_data" && dst == "/whole"));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn sub_path_expr_preserves_escaped_references() {
        assert_eq!(
            expand_sub_path("$$(MISSING)/literal", &[]).unwrap(),
            "$(MISSING)/literal"
        );
        assert_eq!(
            expand_sub_path("$(B)/$(A)/$(B)", &[]).unwrap_err(),
            "missing value for A, B"
        );
    }

    #[test]
    fn removed_keys_and_deleted_optional_objects_leave_the_volume() {
        let st = MemStore::new(1 << 20, 16);
        util::create(
            &st,
            "configmaps/default/cfg",
            json!({"metadata": {"name": "cfg"}, "data": {"a": "1", "b": "2"}}),
        );
        let root = std::env::temp_dir().join(format!("krab-test-{}", util::rand_suffix(8)));
        let pod = json!({"metadata": {"name": "p", "namespace": "default", "uid": "u3"}, "spec": {"volumes": [
            {"name": "c", "configMap": {"name": "cfg", "optional": true, "items": [
                {"key": "a", "path": "a"},
                {"key": "b", "path": "deep/b.conf"}
            ]}}
        ]}});
        prepare_volumes(&st, &pod, &root, &[], false).unwrap();
        assert!(root.join("u3/c/a").exists() && root.join("u3/c/deep/b.conf").exists());
        util::update(&st, "configmaps/default/cfg", |c| {
            c["data"] = json!({"a": "1"});
            true
        });
        prepare_volumes(&st, &pod, &root, &[], false).unwrap();
        assert!(root.join("u3/c/a").exists() && !root.join("u3/c/deep/b.conf").exists());
        util::delete(&st, "configmaps/default/cfg");
        prepare_volumes(&st, &pod, &root, &[], false).unwrap();
        assert!(!root.join("u3/c/a").exists());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn projected_volume_prunes_stale_nested_and_conflicting_paths() {
        let st = MemStore::new(1 << 20, 16);
        let key = "projectedvolumes/default/u7/cfg";
        util::create(
            &st,
            key,
            json!({"data": {"a": "1", "sub/b": "2", "sub/gone": "3"}}),
        );
        let root = std::env::temp_dir().join(format!("krab-test-{}", util::rand_suffix(8)));
        let pod = json!({"metadata": {"name": "p", "namespace": "default", "uid": "u7"}, "spec": {"volumes": [
            {"name": "cfg", PUBLISHED_PROJECTION: {}}
        ]}});
        prepare_volumes(&st, &pod, &root, &[], false).unwrap();
        assert_eq!(fs::read(root.join("u7/cfg/sub/gone")).unwrap(), b"3");
        util::update(&st, key, |o| {
            o["data"] = json!({"a": "10", "sub/b": "2"});
            true
        });
        prepare_volumes(&st, &pod, &root, &[], false).unwrap();
        assert_eq!(fs::read(root.join("u7/cfg/a")).unwrap(), b"10");
        assert_eq!(fs::read(root.join("u7/cfg/sub/b")).unwrap(), b"2");
        assert!(!root.join("u7/cfg/sub/gone").exists());
        util::update(&st, key, |o| {
            o["data"] = json!({"a/x": "f"});
            true
        });
        prepare_volumes(&st, &pod, &root, &[], false).unwrap();
        assert_eq!(fs::read(root.join("u7/cfg/a/x")).unwrap(), b"f");
        util::update(&st, key, |o| {
            o["data"] = json!({"a": "back"});
            true
        });
        prepare_volumes(&st, &pod, &root, &[], false).unwrap();
        assert_eq!(fs::read(root.join("u7/cfg/a")).unwrap(), b"back");
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn secret_volume_files() {
        let st = MemStore::new(1 << 20, 16);
        util::create(
            &st,
            "secrets/default/sec",
            json!({"metadata": {"name": "sec"}, "data": {"token": "aHVudGVyMg=="}}),
        );
        util::create(
            &st,
            "configmaps/default/cfg",
            json!({"metadata": {"name": "cfg"}, "data": {"a.conf": "x=1"}}),
        );
        let root = std::env::temp_dir().join(format!("krab-test-{}", util::rand_suffix(8)));
        let pod = json!({"metadata": {"name": "p", "namespace": "default", "uid": "u2"}, "spec": {"volumes": [
            {"name": "s", "secret": {"secretName": "sec"}},
            {"name": "c", "configMap": {"name": "cfg", "items": [{"key": "a.conf", "path": "sub/app.conf", "mode": 256}]}},
            {"name": "e", "emptyDir": {}},
            {"name": "m", "emptyDir": {"medium": "Memory"}}
        ]}});
        let vols = prepare_volumes(&st, &pod, &root, &[], false).unwrap();
        let f = root.join("u2/s/token");
        assert_eq!(fs::read(&f).unwrap(), b"hunter2");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&f).unwrap().permissions().mode() & 0o777,
                0o644
            );
        }
        assert_eq!(
            fs::read_to_string(root.join("u2/c/sub/app.conf")).unwrap(),
            "x=1"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(root.join("u2/c/sub/app.conf"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o400
            );
        }
        let c = json!({"volumeMounts": [{"name": "s", "mountPath": "/s"}, {"name": "e", "mountPath": "/e"}, {"name": "m", "mountPath": "/m"}]});
        let m = mounts(&c, &vols).unwrap();
        assert!(matches!(&m[1], Mount::Volume { name, .. } if name == "krab_u2_e"));
        assert!(matches!(&m[2], Mount::Tmpfs { .. }));
        fs::remove_dir_all(&root).unwrap();
        let missing = json!({"metadata": {"name": "p", "namespace": "default", "uid": "u3"}, "spec": {"volumes": [{"name": "s", "secret": {"secretName": "nope"}}]}});
        assert!(prepare_volumes(&st, &missing, &root, &[], false).is_err());
    }

    #[test]
    fn rejected_projection_reports_the_recorded_reason() {
        let st = MemStore::new(1 << 20, 16);
        let root = std::env::temp_dir().join(format!("krab-projrej-{}", util::rand_suffix(8)));
        let pod = |reject: bool| {
            let mut v =
                json!({"name": "cfg", "projected": {"sources": [{"configMap": {"name": "late"}}]}});
            if reject {
                v[PROJECTION_REJECT] = json!("configmaps \"late\" not found");
            }
            json!({"metadata": {"name": "p", "namespace": "default", "uid": "u1"},
                   "spec": {"volumes": [v]}})
        };
        let plain = match prepare_volumes(&st, &pod(false), &root, &[], false) {
            Err(e) => e,
            Ok(_) => panic!("an unprojected volume must not prepare"),
        };
        assert!(
            plain.contains("volume cfg: projected source is not available yet"),
            "{plain}"
        );
        let stamped = match prepare_volumes(&st, &pod(true), &root, &[], false) {
            Err(e) => e,
            Ok(_) => panic!("an unprojected volume must not prepare"),
        };
        assert_eq!(stamped, "volume cfg: configmaps \"late\" not found");
    }

    #[test]
    fn pvc_volume_binds_provisioned_dir() {
        let st = MemStore::new(1 << 20, 16);
        let rec = util::Recorder::default();
        let root = std::env::temp_dir().join(format!("krab-pvcvol-{}", util::rand_suffix(8)));
        crate::pvc::ensure_default_class(&st);
        let pod = |claim: &str, ro: bool| json!({"metadata": {"name": "p", "namespace": "default", "uid": "u9"}, "spec": {"volumes": [{"name": "d", "persistentVolumeClaim": {"claimName": claim, "readOnly": ro}}]}});
        assert!(prepare_volumes(&st, &pod("data", false), &root, &[], false).is_err());
        util::create(
            &st,
            "persistentvolumeclaims/default/data",
            json!({"metadata": {"name": "data", "namespace": "default"}, "spec": {"accessModes": ["ReadWriteOnce"], "resources": {"requests": {"storage": "1Gi"}}}, "status": {"phase": "Pending"}}),
        );
        assert!(prepare_volumes(&st, &pod("data", false), &root, &[], false).is_err());
        crate::pvc::sync_all(&st, &rec, &root);
        let vols = prepare_volumes(&st, &pod("data", false), &root, &[], false).unwrap();
        let c = json!({"volumeMounts": [{"name": "d", "mountPath": "/data"}, {"name": "d", "mountPath": "/sub", "subPath": "a/b", "readOnly": true}]});
        let m = mounts(&c, &vols).unwrap();
        let claim = util::get(&st, "persistentvolumeclaims/default/data").unwrap();
        let dir = fs::canonicalize(
            root.join("pvc")
                .join(format!("default_data_{}", uid(&claim))),
        )
        .unwrap();
        assert!(
            matches!(&m[0], Mount::Bind { src, read_only: false, .. } if Path::new(src) == dir)
        );
        assert!(
            matches!(&m[1], Mount::Bind { src, read_only: true, .. } if Path::new(src) == dir.join("a/b"))
        );
        let bad = json!({"volumeMounts": [{"name": "d", "mountPath": "/x", "subPath": "../.."}]});
        assert!(mounts(&bad, &vols).is_err());
        let vols = prepare_volumes(&st, &pod("data", true), &root, &[], false).unwrap();
        assert!(matches!(
            &mounts(&c, &vols).unwrap()[0],
            Mount::Bind {
                read_only: true,
                ..
            }
        ));
        util::update(
            &st,
            &format!("persistentvolumes/pvc-{}", uid(&claim)),
            |pv| {
                pv["spec"]["claimRef"]["uid"] = json!("other");
                true
            },
        );
        assert!(prepare_volumes(&st, &pod("data", false), &root, &[], false).is_err());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn volume_paths_cannot_escape() {
        let st = MemStore::new(1 << 20, 16);
        let root = std::env::temp_dir().join(format!("krab-esc-{}", util::rand_suffix(8)));
        let outside = root.join("outside");
        fs::create_dir_all(&outside).unwrap();
        util::create(
            &st,
            "configmaps/default/evil",
            json!({"metadata": {"name": "evil"}, "data": {"/tmp/x": "pwn", "ok": "1"}}),
        );
        let pod = |uid: &str, vols: Value| json!({"metadata": {"name": "p", "namespace": "default", "uid": uid}, "spec": {"volumes": vols}});
        let abs_key = pod("u1", json!([{"name": "c", "configMap": {"name": "evil"}}]));
        assert!(prepare_volumes(&st, &abs_key, &root, &[], false).is_err());
        let abs_item = pod(
            "u2",
            json!([{"name": "c", "configMap": {"name": "evil", "items": [{"key": "ok", "path": outside.join("f").to_string_lossy()}]}}]),
        );
        assert!(prepare_volumes(&st, &abs_item, &root, &[], false).is_err());
        assert!(!outside.join("f").exists());
        for bad in ["/", "../../etc", "a/b"] {
            let p = pod("u3", json!([{"name": bad, "nfs": {}}]));
            assert!(
                prepare_volumes(&st, &p, &root, &[], false).is_err(),
                "{bad}"
            );
        }
        let unknown = pod("u3", json!([{"name": "n", "nfs": {}}]));
        assert!(prepare_volumes(&st, &unknown, &root, &[], false).is_err());
        let host = pod("u4", json!([{"name": "h", "hostPath": {"path": "/"}}]));
        assert!(prepare_volumes(&st, &host, &root, &[], false).is_err());
        let sock = pod(
            "u4",
            json!([{"name": "h", "hostPath": {"path": "/var/run/docker.sock"}}]),
        );
        assert!(prepare_volumes(&st, &sock, &root, &[PathBuf::from("/")], false).is_err());
        let allowed = pod(
            "u5",
            json!([{"name": "h", "hostPath": {
                "path": outside.join("data").to_string_lossy(),
                "type": "DirectoryOrCreate",
            }}]),
        );
        let vols =
            prepare_volumes(&st, &allowed, &root, std::slice::from_ref(&outside), false).unwrap();
        assert!(outside.join("data").is_dir());
        #[cfg(unix)]
        std::os::unix::fs::symlink("/", outside.join("data/up")).unwrap();
        for sub in ["/etc", "../x", "up"] {
            let c = json!({"volumeMounts": [{"name": "h", "mountPath": "/m", "subPath": sub}]});
            assert!(mounts(&c, &vols).is_err(), "{sub}");
        }
        let c = json!({"volumeMounts": [{"name": "h", "mountPath": "/m", "subPath": "inner"}]});
        let m = mounts(&c, &vols).unwrap();
        assert!(matches!(&m[0], Mount::Bind { src, .. } if src.ends_with("data/inner")));
        assert!(matches!(&m[0], Mount::Bind { src, .. } if Path::new(src).is_file()));
        let link_dir = root.join("u6/c");
        fs::create_dir_all(&link_dir).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, link_dir.join("sub")).unwrap();
        util::create(
            &st,
            "configmaps/default/good",
            json!({"metadata": {"name": "good"}, "data": {"a": "1"}}),
        );
        let linked = pod(
            "u6",
            json!([{"name": "c", "configMap": {"name": "good", "items": [{"key": "a", "path": "sub/a"}]}}]),
        );
        assert!(prepare_volumes(&st, &linked, &root, &[], false).is_err());
        assert!(!outside.join("a").exists());
        let ro = pod("u7", json!([{"name": "c", "configMap": {"name": "good"}}]));
        let vols = prepare_volumes(&st, &ro, &root, &[], false).unwrap();
        let c = json!({"volumeMounts": [{"name": "c", "mountPath": "/c"}]});
        assert!(matches!(
            &mounts(&c, &vols).unwrap()[0],
            Mount::Bind {
                read_only: true,
                ..
            }
        ));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn host_path_types_follow_the_kubelet_check_and_create_rules() {
        let st = MemStore::new(1 << 20, 16);
        let root = std::env::temp_dir().join(format!("krab-hptype-{}", util::rand_suffix(8)));
        let base = root.join("base");
        fs::create_dir_all(base.join("dir")).unwrap();
        fs::write(base.join("file"), "x").unwrap();
        let pod = |name: &str, src: Value| {
            json!({"metadata": {"name": "p", "namespace": "default", "uid": "hp1"},
                   "spec": {"volumes": [{"name": name, "hostPath": src}]}})
        };
        let prep = |name: &str, src: Value| -> Result<(), String> {
            let p = pod(name, src);
            prepare_volumes(&st, &p, &root, std::slice::from_ref(&base), false).map(|_| ())
        };
        // An unset type mounts as is and is never created: the mount itself
        // surfaces a missing source, like the kubelet leaving it to the run.
        assert!(
            prep(
                "a1",
                json!({"path": base.join("missing").to_string_lossy()})
            )
            .is_ok()
        );
        assert!(!base.join("missing").exists());
        assert!(
            prep(
                "a2",
                json!({"path": base.join("dir").to_string_lossy(), "type": "Directory"})
            )
            .is_ok()
        );
        let e = prep(
            "a3",
            json!({"path": base.join("file").to_string_lossy(), "type": "Directory"}),
        )
        .unwrap_err();
        assert!(e.contains("is not a directory"), "{e}");
        let e = prep(
            "a4",
            json!({"path": base.join("dir").to_string_lossy(), "type": "File"}),
        )
        .unwrap_err();
        assert!(e.contains("is not a file"), "{e}");
        let e = prep(
            "a5",
            json!({"path": base.join("gone").to_string_lossy(), "type": "File"}),
        )
        .unwrap_err();
        assert!(e.contains("does not exist"), "{e}");
        // Only OrCreate types create, and only when the source is absent.
        assert!(
            prep(
                "a6",
                json!({"path": base.join("dc").to_string_lossy(), "type": "DirectoryOrCreate"})
            )
            .is_ok()
        );
        assert!(base.join("dc").is_dir());
        let e = prep(
            "a7",
            json!({"path": base.join("file").to_string_lossy(), "type": "DirectoryOrCreate"}),
        )
        .unwrap_err();
        assert!(e.contains("is not a directory"), "{e}");
        assert!(
            prep(
                "a8",
                json!({"path": base.join("fc/sub").to_string_lossy(), "type": "FileOrCreate"})
            )
            .is_ok()
        );
        assert!(base.join("fc/sub").is_file());
        #[cfg(unix)]
        {
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            let want = {
                let r = base.join("want-mode");
                fs::OpenOptions::new()
                    .write(true)
                    .create(true)
                    .truncate(false)
                    .mode(0o644)
                    .open(&r)
                    .unwrap();
                fs::metadata(r).unwrap().permissions().mode() & 0o777
            };
            let mode = fs::metadata(base.join("fc/sub"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, want);
        }
        let e = prep(
            "a9",
            json!({"path": base.join("dir").to_string_lossy(), "type": "FileOrCreate"}),
        )
        .unwrap_err();
        assert!(e.contains("is not a file"), "{e}");
        let e = prep(
            "b1",
            json!({"path": base.join("file").to_string_lossy(), "type": "Wat"}),
        )
        .unwrap_err();
        assert!(e.contains("unknown hostPath type"), "{e}");
        #[cfg(unix)]
        {
            let e = prep(
                "b2",
                json!({"path": base.join("file").to_string_lossy(), "type": "Socket"}),
            )
            .unwrap_err();
            assert!(e.contains("is not a socket"), "{e}");
            std::os::unix::net::UnixListener::bind(base.join("sock")).unwrap();
            assert!(
                prep(
                    "b3",
                    json!({"path": base.join("sock").to_string_lossy(), "type": "Socket"})
                )
                .is_ok()
            );
        }
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn subpath_on_emptydir_is_rejected() {
        let mut vols = HashMap::new();
        vols.insert("e".to_string(), VolSrc::Named("krab_x_e".into()));
        let c = json!({"volumeMounts": [{"name": "e", "mountPath": "/m", "subPath": "s"}]});
        let e = mounts(&c, &vols).unwrap_err();
        assert!(e.contains("not supported for emptyDir"), "{e}");
        let ok = json!({"volumeMounts": [{"name": "e", "mountPath": "/m"}]});
        assert!(mounts(&ok, &vols).is_ok());
    }

    #[test]
    fn missing_subpath_type_follows_the_mount_path_suffix() {
        let st = MemStore::new(1 << 20, 16);
        let root = std::env::temp_dir().join(format!("krab-subpath-type-{}", util::rand_suffix(8)));
        util::create(
            &st,
            "configmaps/default/cm",
            json!({"metadata": {"name": "cm"}, "data": {"present": "v"}}),
        );
        let pod = json!({"metadata": {"name": "p", "namespace": "default", "uid": "u8"}, "spec": {"volumes": [{"name": "c", "configMap": {"name": "cm"}}]}});
        let vols = prepare_volumes(&st, &pod, &root, &[], false).unwrap();
        let c = json!({"volumeMounts": [
            {"name": "c", "mountPath": "/file", "subPath": "missing/nested/file.txt"},
            {"name": "c", "mountPath": "/dir/", "subPath": "missingdir"},
            {"name": "c", "mountPath": "/existing", "subPath": "present"},
        ]});
        let m = mounts(&c, &vols).unwrap();
        let Mount::Bind { src, .. } = &m[0] else {
            panic!("expected a bind mount");
        };
        assert!(Path::new(src).is_file(), "{src}");
        assert_eq!(fs::metadata(src).unwrap().len(), 0);
        let Mount::Bind { src, .. } = &m[1] else {
            panic!("expected a bind mount");
        };
        assert!(Path::new(src).is_dir(), "{src}");
        let Mount::Bind { src, .. } = &m[2] else {
            panic!("expected a bind mount");
        };
        assert_eq!(fs::read_to_string(src).unwrap(), "v");
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn resource_ref_treats_zero_divisor_as_one() {
        let c = json!({"resources": {"limits": {"memory": "64Mi", "cpu": "250m"}}});
        assert_eq!(
            resource_ref(&c, &json!({"resource": "limits.memory", "divisor": "0"})).unwrap(),
            "67108864"
        );
        assert_eq!(
            resource_ref(&c, &json!({"resource": "limits.memory"})).unwrap(),
            "67108864"
        );
        assert_eq!(
            resource_ref(&c, &json!({"resource": "limits.cpu", "divisor": "1m"})).unwrap(),
            "250"
        );
        assert_eq!(
            resource_ref(&c, &json!({"resource": "limits.cpu", "divisor": "0"})).unwrap(),
            "1"
        );
    }

    #[test]
    fn field_ref_rejects_broken_paths_like_the_kubelet() {
        let st = MemStore::new(1 << 20, 16);
        let pod = json!({
            "metadata": {
                "name": "p", "namespace": "default", "uid": "u1",
                "labels": {"app": "a"}, "annotations": {"Foo": "v"}
            },
            "spec": {}
        });
        let ctx = Ctx {
            store: &st,
            pod: &pod,
            node: "n1",
            cluster_domain: super::super::DEFAULT_CLUSTER_DOMAIN,
            pod_ip: "10.1.1.1",
            pod_ip6: "",
            host_ips: &["10.0.0.1"],
            subpaths: None,
            allow_host_network: false,
            allow_caps: &[],
            allow_privileged: false,
        };
        let err = |path: &str| {
            let c = json!({"name": "c", "env": [
                {"name": "Z", "valueFrom": {"fieldRef": {"fieldPath": path}}}
            ]});
            build_env(&ctx, &c).unwrap_err()
        };
        assert_eq!(err("status.nosuch"), "unsupported fieldPath: status.nosuch");
        assert_eq!(
            err("metadata.labels[app]"),
            "unsupported fieldPath: metadata.labels[app]"
        );
        assert_eq!(
            err("metadata.name['a']"),
            "fieldPath \"metadata.name['a']\" does not support subscript"
        );
        assert_eq!(
            err("metadata.labels['Bad Key']"),
            "invalid key subscript in metadata.labels['Bad Key']"
        );
        let ok = |path: &str| -> String {
            let c = json!({"name": "c", "env": [
                {"name": "Z", "valueFrom": {"fieldRef": {"fieldPath": path}}}
            ]});
            let env: BTreeMap<String, String> = build_env(&ctx, &c).unwrap().into_iter().collect();
            env["Z"].clone()
        };
        assert_eq!(ok("metadata.labels['nope']"), "");
        assert_eq!(ok("metadata.annotations['Foo']"), "v");
        assert_eq!(ok("metadata.labels"), "app=\"a\"");
    }

    #[test]
    fn field_ref_expands_host_ip_and_host_ips() {
        let st = MemStore::new(1 << 20, 16);
        let pod = json!({
            "metadata": {"name": "p", "namespace": "default", "uid": "u1"},
            "spec": {}
        });
        let ctx = Ctx {
            store: &st,
            pod: &pod,
            node: "n1",
            cluster_domain: super::super::DEFAULT_CLUSTER_DOMAIN,
            pod_ip: "",
            pod_ip6: "",
            host_ips: &["10.0.0.5", "fd00::5"],
            subpaths: None,
            allow_host_network: false,
            allow_caps: &[],
            allow_privileged: false,
        };
        let ok = |path: &str| -> String {
            let c = json!({"name": "c", "env": [
                {"name": "Z", "valueFrom": {"fieldRef": {"fieldPath": path}}}
            ]});
            let env: BTreeMap<String, String> = build_env(&ctx, &c).unwrap().into_iter().collect();
            env["Z"].clone()
        };
        assert_eq!(ok("status.hostIP"), "10.0.0.5");
        assert_eq!(ok("status.hostIPs"), "10.0.0.5,fd00::5");
    }

    #[test]
    fn resource_field_ref_rejects_broken_refs_like_the_kubelet() {
        let st = MemStore::new(1 << 20, 16);
        let pod = json!({
            "metadata": {"name": "p", "namespace": "default", "uid": "u1"},
            "spec": {
                "containers": [{"name": "app", "resources": {"limits": {
                    "memory": "64Mi", "cpu": "500m", "hugepages-2M": "32Mi"
                }}}],
                "initContainers": [{"name": "init", "resources": {"limits": {"memory": "16Mi"}}}]
            }
        });
        let ctx = Ctx {
            store: &st,
            pod: &pod,
            node: "n1",
            cluster_domain: super::super::DEFAULT_CLUSTER_DOMAIN,
            pod_ip: "10.1.1.1",
            pod_ip6: "",
            host_ips: &["10.0.0.1"],
            subpaths: None,
            allow_host_network: false,
            allow_caps: &[],
            allow_privileged: false,
        };
        let val = |rf: Value| -> Result<String, String> {
            let c = json!({"name": "app", "resources": {"limits": {
                "memory": "64Mi", "cpu": "500m", "hugepages-2M": "32Mi"
            }}, "env": [{"name": "Z", "valueFrom": {"resourceFieldRef": rf}}]});
            build_env(&ctx, &c).map(|e| {
                e.into_iter()
                    .find(|(k, _)| k == "Z")
                    .map(|(_, v)| v)
                    .unwrap()
            })
        };
        assert_eq!(
            val(json!({"resource": "limits.memory", "containerName": "init"})).unwrap(),
            "16777216"
        );
        assert_eq!(
            val(json!({"resource": "limits.hugepages-2M", "divisor": "1Mi"})).unwrap(),
            "32"
        );
        assert_eq!(
            val(json!({"resource": "limits.memory", "containerName": "nosuch"})).unwrap_err(),
            "container nosuch not found"
        );
        assert_eq!(
            val(json!({"resource": "limits.gpu"})).unwrap_err(),
            "unsupported container resource : limits.gpu"
        );
        assert_eq!(
            val(json!({"resource": "cpu"})).unwrap_err(),
            "unsupported container resource : cpu"
        );
    }

    #[test]
    fn service_env_uses_cluster_ip_and_master_service() {
        let st = MemStore::new(1 << 20, 16);
        util::create(
            &st,
            "services/default/kubernetes",
            json!({"metadata": {"name": "kubernetes", "namespace": "default", "annotations": {"krab.io/routed-clusterip": "true"}}, "spec": {"clusterIP": "10.43.0.1", "ports": [{"name": "https", "port": 443}]}}),
        );
        util::create(
            &st,
            "services/work/db",
            json!({"metadata": {"name": "db", "namespace": "work"}, "spec": {"clusterIP": "None", "ports": [{"port": 5432}]}}),
        );
        util::create(
            &st,
            "services/work/ext",
            json!({"metadata": {"name": "ext", "namespace": "work"}, "spec": {"type": "ExternalName", "clusterIP": "None", "externalName": "example.com", "ports": [{"port": 443}]}}),
        );
        let env: BTreeMap<String, String> = service_env(&st, "work").into_iter().collect();
        assert_eq!(env["KUBERNETES_SERVICE_HOST"], "10.43.0.1");
        assert_eq!(env["KUBERNETES_SERVICE_PORT"], "443");
        assert_eq!(env["KUBERNETES_SERVICE_PORT_HTTPS"], "443");
        assert!(!env.keys().any(|k| k.starts_with("DB_")));
        assert!(!env.keys().any(|k| k.starts_with("EXT_")));
        util::create(
            &st,
            "services/work/plain",
            json!({"metadata": {"name": "plain", "namespace": "work"}, "spec": {"clusterIP": "10.96.0.9", "ports": [{"port": 80}]}}),
        );
        let env: BTreeMap<String, String> = service_env(&st, "work").into_iter().collect();
        assert_eq!(env["PLAIN_SERVICE_HOST"], "plain.work.svc.cluster.local");
        let default: BTreeMap<String, String> = service_env(&st, "default").into_iter().collect();
        assert_eq!(
            default
                .keys()
                .filter(|k| k.starts_with("KUBERNETES_SERVICE_HOST"))
                .count(),
            1
        );
    }

    #[test]
    fn service_env_prefers_primary_ip_over_dns_when_routed() {
        let st = MemStore::new(1 << 20, 16);
        util::create(
            &st,
            "services/default/kubernetes",
            json!({"metadata": {"name": "kubernetes", "namespace": "default", "annotations": {"krab.io/routed-clusterip": "true"}}, "spec": {"clusterIP": "fd00:96::1", "clusterIPs": ["fd00:96::1", "10.43.0.1"], "ports": [{"name": "https", "port": 443}]}}),
        );
        util::create(
            &st,
            "services/work/db",
            json!({"metadata": {"name": "db", "namespace": "work", "annotations": {"krab.io/routed-clusterip": "true"}}, "spec": {"clusterIP": "fd00:96::9", "ports": [{"port": 5432}]}}),
        );
        let env: BTreeMap<String, String> = service_env(&st, "work").into_iter().collect();
        assert_eq!(env["KUBERNETES_SERVICE_HOST"], "fd00:96::1");
        assert_eq!(env["KUBERNETES_PORT"], "tcp://[fd00:96::1]:443");
        assert_eq!(env["KUBERNETES_PORT_443_TCP_ADDR"], "fd00:96::1");
        assert_eq!(env["DB_SERVICE_HOST"], "fd00:96::9");
        assert_eq!(env["DB_PORT"], "tcp://[fd00:96::9]:5432");
    }

    #[test]
    fn sysctls_allow_only_the_safe_list() {
        let ok = json!({"spec": {"securityContext": {"sysctls": [
            {"name": "kernel.shm_rmid_forced", "value": "1"},
            {"name": "net/ipv4/ip_local_port_range", "value": "32768 61000"}
        ]}}});
        assert_eq!(
            sysctls(&ok, false).unwrap(),
            vec![
                ("kernel.shm_rmid_forced".to_string(), "1".to_string()),
                (
                    "net.ipv4.ip_local_port_range".to_string(),
                    "32768 61000".to_string()
                ),
                (
                    "net.ipv4.ip_unprivileged_port_start".to_string(),
                    "0".to_string()
                ),
                (
                    "net.ipv4.ping_group_range".to_string(),
                    "0 2147483647".to_string()
                ),
            ]
        );
        let bad = json!({"spec": {"securityContext": {"sysctls": [{"name": "kernel.msgmax", "value": "1"}]}}});
        assert!(sysctls(&bad, false).is_err());
    }

    #[test]
    fn cri_default_sysctls_apply_outside_host_network() {
        let bare = json!({"spec": {}});
        assert_eq!(
            sysctls(&bare, false).unwrap(),
            vec![
                (
                    "net.ipv4.ip_unprivileged_port_start".to_string(),
                    "0".to_string()
                ),
                (
                    "net.ipv4.ping_group_range".to_string(),
                    "0 2147483647".to_string()
                ),
            ]
        );
        assert!(sysctls(&bare, true).unwrap().is_empty());
        let overridden = json!({"spec": {"securityContext": {"sysctls": [
            {"name": "net/ipv4/ip_unprivileged_port_start", "value": "1024"}
        ]}}});
        assert_eq!(
            sysctls(&overridden, false).unwrap(),
            vec![
                (
                    "net.ipv4.ip_unprivileged_port_start".to_string(),
                    "1024".to_string()
                ),
                (
                    "net.ipv4.ping_group_range".to_string(),
                    "0 2147483647".to_string()
                ),
            ]
        );
    }

    #[test]
    fn supplemental_groups_include_fs_group_once() {
        let pod = json!({"spec": {"securityContext": {"fsGroup": 2000, "supplementalGroups": [3000, 2000, 1000]}}});
        assert_eq!(extra_gids(&pod), vec![1000, 2000, 3000]);
        assert!(extra_gids(&json!({"spec": {}})).is_empty());
    }

    #[test]
    fn host_network_needs_the_node_opt_in() {
        let st = MemStore::new(1 << 20, 16);
        let pod = json!({"metadata": {"name": "p", "namespace": "default", "uid": "u"},
            "spec": {"hostNetwork": true, "containers": [{"name": "c", "image": "i"}]}});
        let build = |pod: &Value, allow: bool| {
            let ctx = Ctx {
                store: &st,
                pod,
                node: "n1",
                cluster_domain: super::super::DEFAULT_CLUSTER_DOMAIN,
                pod_ip: "10.0.0.5",
                pod_ip6: "",
                host_ips: &["10.0.0.5"],
                subpaths: None,
                allow_host_network: allow,
                allow_caps: &[],
                allow_privileged: false,
            };
            container_spec(
                &ctx,
                &pod["spec"]["containers"][0],
                false,
                &HashMap::new(),
                "krab",
                vec![],
            )
        };
        assert!(
            build(&pod, false)
                .unwrap_err()
                .contains("--allow-host-network")
        );
        let spec = build(&pod, true).unwrap();
        assert_eq!(spec.host_network.as_deref(), Some("10.0.0.5"));
        assert!(spec.network.is_none() && spec.dns_search.is_empty());
        let mut cluster = pod.clone();
        cluster["spec"]["dnsPolicy"] = json!("ClusterFirstWithHostNet");
        assert_eq!(build(&cluster, true).unwrap().dns_search.len(), 3);
    }

    #[test]
    fn dns_policies_map_to_resolv_inputs() {
        let st = MemStore::new(1 << 20, 16);
        let build = |extra: Value, host_net: bool| {
            let mut spec_json = json!({"containers": [{"name": "c", "image": "i"}]});
            for (k, v) in extra.as_object().unwrap() {
                spec_json[k] = v.clone();
            }
            if host_net {
                spec_json["hostNetwork"] = json!(true);
            }
            let pod =
                json!({"metadata": {"name": "p", "namespace": "d", "uid": "u"}, "spec": spec_json});
            let ctx = Ctx {
                store: &st,
                pod: &pod,
                node: "n1",
                cluster_domain: super::super::DEFAULT_CLUSTER_DOMAIN,
                pod_ip: "10.0.0.5",
                pod_ip6: "",
                host_ips: &["10.0.0.5"],
                subpaths: None,
                allow_host_network: true,
                allow_caps: &[],
                allow_privileged: false,
            };
            container_spec(
                &ctx,
                &pod["spec"]["containers"][0],
                false,
                &HashMap::new(),
                "krab",
                vec![],
            )
        };
        let plain = build(json!({}), false).unwrap();
        assert_eq!(plain.dns_mode, DnsMode::Cluster);
        assert_eq!(
            plain.dns_search,
            ["d.svc.cluster.local", "svc.cluster.local", "cluster.local"]
        );
        assert_eq!(plain.dns_options, ["ndots:5"]);
        let cf_host = build(json!({"dnsPolicy": "ClusterFirst"}), true).unwrap();
        assert_eq!(cf_host.dns_mode, DnsMode::Host);
        assert!(cf_host.dns_search.is_empty() && cf_host.dns_options.is_empty());
        let cfwhn = build(json!({"dnsPolicy": "ClusterFirstWithHostNet"}), true).unwrap();
        assert_eq!(cfwhn.dns_mode, DnsMode::Cluster);
        assert_eq!(cfwhn.dns_search.len(), 3);
        for net in [false, true] {
            let def = build(json!({"dnsPolicy": "Default"}), net).unwrap();
            assert_eq!(def.dns_mode, DnsMode::Host);
            assert!(def.dns_search.is_empty() && def.dns_nameservers.is_empty());
        }
        let none = build(
            json!({"dnsPolicy": "None", "dnsConfig": {
                "nameservers": ["1.1.1.1"],
                "searches": ["resolv.conf.local"],
                "options": [{"name": "ndots", "value": "2"}, {"name": "rotate"}]}}),
            false,
        )
        .unwrap();
        assert_eq!(none.dns_mode, DnsMode::Custom);
        assert_eq!(none.dns_nameservers, ["1.1.1.1"]);
        assert_eq!(none.dns_search, ["resolv.conf.local"]);
        assert_eq!(none.dns_options, ["ndots:2", "rotate"]);
        let bare = build(json!({"dnsPolicy": "None"}), false).unwrap();
        assert_eq!(bare.dns_mode, DnsMode::Custom);
        assert!(
            bare.dns_nameservers.is_empty()
                && bare.dns_search.is_empty()
                && bare.dns_options.is_empty()
        );
        assert!(
            build(
                json!({"dnsPolicy": "None", "dnsConfig": {"nameservers": ["not-an-ip"]}}),
                false
            )
            .unwrap_err()
            .contains("not an IP address")
        );
        assert!(
            build(
                json!({"dnsPolicy": "None", "dnsConfig": {"nameservers": ["1.1.1.1", "1.1.1.2", "1.1.1.3", "1.1.1.4"]}}),
                false
            )
            .unwrap_err()
            .contains("three nameservers")
        );
        assert!(
            build(json!({"dnsPolicy": "Whatever"}), false)
                .unwrap_err()
                .contains("unsupported dnsPolicy Whatever")
        );
    }

    #[test]
    fn dns_config_merges_with_every_policy() {
        // Same harness as `dns_policies_map_to_resolv_inputs`.
        let st = MemStore::new(1 << 20, 16);
        let build = |extra: Value, host_net: bool| {
            let mut spec_json = json!({"containers": [{"name": "c", "image": "i"}]});
            for (k, v) in extra.as_object().unwrap() {
                spec_json[k] = v.clone();
            }
            if host_net {
                spec_json["hostNetwork"] = json!(true);
            }
            let pod =
                json!({"metadata": {"name": "p", "namespace": "d", "uid": "u"}, "spec": spec_json});
            let ctx = Ctx {
                store: &st,
                pod: &pod,
                node: "n1",
                cluster_domain: super::super::DEFAULT_CLUSTER_DOMAIN,
                pod_ip: "10.0.0.5",
                pod_ip6: "",
                host_ips: &["10.0.0.5"],
                subpaths: None,
                allow_host_network: true,
                allow_caps: &[],
                allow_privileged: false,
            };
            container_spec(
                &ctx,
                &pod["spec"]["containers"][0],
                false,
                &HashMap::new(),
                "krab",
                vec![],
            )
        };
        let cfg = |policy: &str| {
            json!({"dnsPolicy": policy, "dnsConfig": {
                "nameservers": ["1.1.1.1", "8.8.8.8"],
                "searches": ["example.com", "d.svc.cluster.local"],
                "options": [{"name": "ndots", "value": "2"}, {"name": "use-vc"}]}})
        };
        let cluster = build(cfg("ClusterFirst"), false).unwrap();
        assert_eq!(cluster.dns_mode, DnsMode::Cluster);
        assert_eq!(cluster.dns_nameservers, ["1.1.1.1", "8.8.8.8"]);
        assert_eq!(
            cluster.dns_search,
            [
                "d.svc.cluster.local",
                "svc.cluster.local",
                "cluster.local",
                "example.com"
            ]
        );
        assert_eq!(cluster.dns_options, ["ndots:2", "use-vc"]);
        let cfw = build(cfg("ClusterFirstWithHostNet"), true).unwrap();
        assert_eq!(cfw.dns_mode, DnsMode::Cluster);
        assert_eq!(cfw.dns_nameservers, ["1.1.1.1", "8.8.8.8"]);
        let def = build(cfg("Default"), false).unwrap();
        assert_eq!(def.dns_mode, DnsMode::Host);
        assert_eq!(def.dns_nameservers, ["1.1.1.1", "8.8.8.8"]);
        assert_eq!(def.dns_search, ["example.com", "d.svc.cluster.local"]);
        assert_eq!(def.dns_options, ["ndots:2", "use-vc"]);
        let cf_host = build(cfg("ClusterFirst"), true).unwrap();
        assert_eq!(cf_host.dns_mode, DnsMode::Host);
        assert_eq!(cf_host.dns_search, ["example.com", "d.svc.cluster.local"]);
        assert!(
            build(
                json!({"dnsPolicy": "Default", "dnsConfig": {"nameservers": ["not-an-ip"]}}),
                false
            )
            .is_err()
        );
    }

    #[test]
    fn dns_search_limits_include_separating_spaces() {
        let mut searches: Vec<String> = (0..32).map(|i| format!("edge-{i}.example")).collect();
        assert_eq!(
            dns_config(&json!({"searches": searches})).unwrap().search,
            searches
        );
        searches.push("another.example".into());
        assert!(
            dns_config(&json!({"searches": searches}))
                .err()
                .unwrap()
                .contains("32 search domains")
        );

        let label = "a".repeat(63);
        let long = format!("{label}.{label}.{label}.{}", "b".repeat(61));
        let mut searches = vec![long; 8];
        searches.push("c".repeat(16));
        assert!(dns_config(&json!({"searches": searches})).is_ok());
        searches.last_mut().unwrap().push('c');
        assert!(
            dns_config(&json!({"searches": searches}))
                .err()
                .unwrap()
                .contains("2048 characters")
        );
    }

    #[test]
    fn custom_cluster_domain_reaches_the_container_spec() {
        let store = MemStore::new(1 << 20, 16);
        util::create(
            &store,
            "services/d/service",
            json!({"metadata": {"name": "service", "namespace": "d"}, "spec": {"ports": [{"port": 80}]}}),
        );
        let pod = json!({
            "metadata": {"name": "p", "namespace": "d", "uid": "u"},
            "spec": {"subdomain": "headless"}
        });
        let ctx = Ctx {
            store: &store,
            pod: &pod,
            node: "n1",
            cluster_domain: "cluster.example",
            pod_ip: "10.42.0.5",
            pod_ip6: "",
            host_ips: &["10.0.0.5"],
            subpaths: None,
            allow_host_network: false,
            allow_caps: &[],
            allow_privileged: false,
        };
        let c = json!({"name": "c", "image": "i"});
        let spec = container_spec(&ctx, &c, false, &HashMap::new(), "krab", vec![]).unwrap();
        assert_eq!(
            spec.dns_search,
            [
                "d.svc.cluster.example",
                "svc.cluster.example",
                "cluster.example"
            ]
        );
        assert_eq!(
            spec.hostname_domain.as_deref(),
            Some("headless.d.svc.cluster.example")
        );
        assert!(
            spec.env
                .iter()
                .any(|entry| entry == "SERVICE_SERVICE_HOST=service.d.svc.cluster.example")
        );
    }

    #[test]
    fn subdomain_builds_the_pod_hostname_domain() {
        let st = MemStore::new(1 << 20, 16);
        let build = |extra: Value| {
            let mut spec_json = json!({"containers": [{"name": "c", "image": "i"}]});
            for (k, v) in extra.as_object().unwrap() {
                spec_json[k] = v.clone();
            }
            let pod =
                json!({"metadata": {"name": "p", "namespace": "d", "uid": "u"}, "spec": spec_json});
            let ctx = Ctx {
                store: &st,
                pod: &pod,
                node: "n1",
                cluster_domain: super::super::DEFAULT_CLUSTER_DOMAIN,
                pod_ip: "10.0.0.5",
                pod_ip6: "",
                host_ips: &["10.0.0.5"],
                subpaths: None,
                allow_host_network: true,
                allow_caps: &[],
                allow_privileged: false,
            };
            container_spec(
                &ctx,
                &pod["spec"]["containers"][0],
                false,
                &HashMap::new(),
                "krab",
                vec![],
            )
        };
        assert!(build(json!({})).unwrap().hostname_domain.is_none());
        assert_eq!(
            build(json!({"hostname": "q", "subdomain": "srv"}))
                .unwrap()
                .hostname_domain
                .as_deref(),
            Some("srv.d.svc.cluster.local")
        );
        assert_eq!(
            build(json!({"hostNetwork": true, "subdomain": "srv"}))
                .unwrap()
                .hostname_domain
                .as_deref(),
            Some("srv.d.svc.cluster.local")
        );
    }

    #[test]
    fn hostname_override_wins_and_drops_the_hostname_domain() {
        let st = MemStore::new(1 << 20, 16);
        let build = |extra: Value| {
            let mut spec_json = json!({"containers": [{"name": "c", "image": "i"}]});
            for (k, v) in extra.as_object().unwrap() {
                spec_json[k] = v.clone();
            }
            let pod =
                json!({"metadata": {"name": "p", "namespace": "d", "uid": "u"}, "spec": spec_json});
            let ctx = Ctx {
                store: &st,
                pod: &pod,
                node: "n1",
                cluster_domain: super::super::DEFAULT_CLUSTER_DOMAIN,
                pod_ip: "10.0.0.5",
                pod_ip6: "",
                host_ips: &["10.0.0.5"],
                subpaths: None,
                allow_host_network: true,
                allow_caps: &[],
                allow_privileged: false,
            };
            container_spec(
                &ctx,
                &pod["spec"]["containers"][0],
                false,
                &HashMap::new(),
                "krab",
                vec![],
            )
        };
        assert_eq!(
            build(json!({"hostname": "custom-host", "hostnameOverride": "override-host"}))
                .unwrap()
                .hostname
                .as_deref(),
            Some("override-host")
        );
        assert_eq!(
            build(json!({"hostnameOverride": "override.example.host"}))
                .unwrap()
                .hostname
                .as_deref(),
            Some("override.example.host")
        );
        assert_eq!(
            build(json!({"subdomain": "srv", "hostnameOverride": "override-host"}))
                .unwrap()
                .hostname_domain,
            None
        );
        assert_eq!(
            build(json!({"hostNetwork": true, "hostnameOverride": "override-host"}))
                .unwrap()
                .hostname
                .as_deref(),
            Some("n1")
        );
        let err = build(json!({"hostnameOverride": "Not-RFC1123"})).unwrap_err();
        assert!(err.contains("is not a valid DNS subdomain"), "{err}");
        assert!(build(json!({"hostnameOverride": "under_score"})).is_err());
        assert!(build(json!({"hostnameOverride": "ends-with-dash-"})).is_err());
    }

    #[test]
    fn long_hostnames_are_truncated_without_a_trailing_separator() {
        assert_eq!(
            truncate_hostname("p", &"a".repeat(63)).unwrap(),
            "a".repeat(63)
        );
        assert_eq!(
            truncate_hostname("p", &format!("{}a.bc", "a".repeat(61))).unwrap(),
            "a".repeat(62)
        );
        let truncated = truncate_hostname("p", &format!("{}bcd", "a".repeat(61))).unwrap();
        assert_eq!(truncated.len(), 63);
        assert!(truncated.ends_with('c'));
        assert_eq!(
            truncate_hostname("p", &format!("{}-b", "a".repeat(62))).unwrap(),
            "a".repeat(62)
        );
    }

    #[test]
    fn capabilities_are_honored_and_extra_ones_need_the_node_opt_in() {
        let c = json!({"securityContext": {"capabilities": {"drop": ["all"], "add": ["CAP_NET_BIND_SERVICE"]}}});
        let (add, drop) = capabilities(&c, &[]).unwrap();
        assert_eq!(
            (add.clone(), drop.clone()),
            (vec!["NET_BIND_SERVICE".into()], vec!["ALL".into()])
        );
        assert_eq!(
            krab_runtime::effective_caps(&add, &drop),
            ["NET_BIND_SERVICE"]
        );
        let admin = json!({"securityContext": {"capabilities": {"add": ["NET_ADMIN"]}}});
        assert!(
            capabilities(&admin, &[])
                .unwrap_err()
                .contains("--allow-capability NET_ADMIN")
        );
        let (add, drop) = capabilities(&admin, &["NET_ADMIN".into()]).unwrap();
        assert_eq!(krab_runtime::effective_caps(&add, &drop).len(), 14);
    }

    #[test]
    fn privileged_needs_the_node_opt_in() {
        let st = MemStore::new(1 << 20, 16);
        let pod = json!({"metadata": {"name": "p", "namespace": "default", "uid": "u"},
            "spec": {"containers": [{"name": "c", "image": "i", "securityContext": {"privileged": true}}]}});
        let build = |allow: bool| {
            let ctx = Ctx {
                store: &st,
                pod: &pod,
                node: "n1",
                cluster_domain: super::super::DEFAULT_CLUSTER_DOMAIN,
                pod_ip: "",
                pod_ip6: "",
                host_ips: &[],
                subpaths: None,
                allow_host_network: false,
                allow_caps: &[],
                allow_privileged: allow,
            };
            container_spec(
                &ctx,
                &pod["spec"]["containers"][0],
                false,
                &HashMap::new(),
                "krab",
                vec![],
            )
        };
        assert!(build(false).unwrap_err().contains("--allow-privileged"));
        let spec = build(true).unwrap();
        assert!(spec.privileged && spec.allow_privilege_escalation);
    }

    #[test]
    fn pull_credentials_follow_image_pull_secrets() {
        let cfg = "eyJhdXRocyI6eyJodHRwczovL2luZGV4LmRvY2tlci5pby92MS8iOnsidXNlcm5hbWUiOiJ1MSIsInBhc3N3b3JkIjoicDEifSwiaGFyYm9yLmV4YW1wbGUuY29tOjg0NDMiOnsiYXV0aCI6IlptOXZPbUpoY2c9PSJ9fX0=";
        let st = MemStore::new(1 << 20, 16);
        util::create(
            &st,
            "secrets/app/reg",
            json!({"metadata": {"name": "reg"}, "type": "kubernetes.io/dockerconfigjson",
                    "data": {".dockerconfigjson": cfg}}),
        );
        let pod = |ns_name: &str, secrets: &[&str]| {
            json!({"metadata": {"name": "p", "namespace": ns_name},
                   "spec": {"imagePullSecrets": secrets.iter().map(|n| json!({"name": n})).collect::<Vec<_>>()}})
        };
        let hub = pull_credentials(&st, &pod("app", &["reg"]), "nginx:alpine").unwrap();
        assert_eq!((hub.username.as_str(), hub.secret.as_str()), ("u1", "p1"));
        let harbor = pull_credentials(
            &st,
            &pod("app", &["missing", "reg"]),
            "harbor.example.com:8443/org/app:1",
        )
        .unwrap();
        assert_eq!(
            (harbor.username.as_str(), harbor.secret.as_str()),
            ("foo", "bar")
        );
        assert!(pull_credentials(&st, &pod("app", &["reg"]), "ghcr.io/org/app:1").is_none());
        assert!(pull_credentials(&st, &pod("app", &[]), "nginx:alpine").is_none());
        assert!(pull_credentials(&st, &pod("other", &["reg"]), "nginx:alpine").is_none());
        assert!(
            pull_credentials(&st, &pod("app", &[]), "harbor.example.com:8443/org/app:1").is_none()
        );
    }
}
