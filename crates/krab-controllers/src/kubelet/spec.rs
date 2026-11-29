use crate::util::{self, base64_decode, name, ns, quantity, s, uid};
use krab_runtime::{ContainerSpec, MANAGED_LABEL, Mount, PortSpec, RestartPolicy, container_name};
use krab_store::MemStore;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

pub struct Ctx<'a> {
    pub store: &'a MemStore,
    pub pod: &'a Value,
    pub node: &'a str,
    pub pod_ip: &'a str,
    pub host_ip: &'a str,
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
    let mut out = BTreeMap::new();
    if let Some(m) = v["data"].as_object() {
        for (k, val) in m {
            let raw = val.as_str().unwrap_or("");
            let bytes = if kind == "secrets" {
                base64_decode(raw)?
            } else {
                raw.as_bytes().to_vec()
            };
            out.insert(k.clone(), bytes);
        }
    }
    if let Some(m) = v["stringData"].as_object().filter(|_| kind == "secrets") {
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

fn write_file(path: &Path, data: &[u8], mode: u32) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let _ = fs::remove_file(path);
    let mut f = fs::File::create(path).map_err(|e| e.to_string())?;
    f.write_all(data).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).map_err(|e| e.to_string())?;
    }
    Ok(())
}

pub enum VolSrc {
    Bind(String),
    Named(String),
    Tmpfs,
}

pub fn prepare_volumes(
    store: &MemStore,
    pod: &Value,
    root: &Path,
) -> Result<HashMap<String, VolSrc>, String> {
    let mut out = HashMap::new();
    let namespace = ns(pod);
    let pod_dir = root.join(uid(pod));
    for v in pod["spec"]["volumes"].as_array().into_iter().flatten() {
        let vname = s(v, "/name").to_string();
        let src = if v["emptyDir"].is_object() {
            if s(v, "/emptyDir/medium") == "Memory" {
                VolSrc::Tmpfs
            } else {
                VolSrc::Named(volume_name(uid(pod), &vname))
            }
        } else if v["hostPath"].is_object() {
            VolSrc::Bind(s(v, "/hostPath/path").to_string())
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
                    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
                    let data = found.unwrap_or_default();
                    let mode = if secret {
                        0o400
                    } else {
                        src["defaultMode"].as_u64().unwrap_or(0o644) as u32
                    };
                    let items: Vec<(String, String)> = match src["items"].as_array() {
                        Some(items) => items
                            .iter()
                            .map(|i| (s(i, "/key").to_string(), s(i, "/path").to_string()))
                            .collect(),
                        None => data.keys().map(|k| (k.clone(), k.clone())).collect(),
                    };
                    for (k, rel) in items {
                        if rel.contains("..") {
                            continue;
                        }
                        if let Some(bytes) = data.get(&k) {
                            write_file(&dir.join(rel), bytes, mode)?;
                        }
                    }
                    VolSrc::Bind(dir.to_string_lossy().into_owned())
                }
            }
        } else if v["persistentVolumeClaim"].is_object() {
            return Err(format!(
                "volume {vname}: persistentVolumeClaim is not supported"
            ));
        } else {
            let dir = pod_dir.join(&vname);
            fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
            VolSrc::Bind(dir.to_string_lossy().into_owned())
        };
        out.insert(vname, src);
    }
    Ok(out)
}

pub fn mounts(c: &Value, vols: &HashMap<String, VolSrc>) -> Vec<Mount> {
    c["volumeMounts"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|m| {
            let dst = s(m, "/mountPath").to_string();
            let ro = m["readOnly"].as_bool() == Some(true);
            let sub = s(m, "/subPath");
            Some(match vols.get(s(m, "/name"))? {
                VolSrc::Bind(p) => Mount::Bind {
                    src: if sub.is_empty() || sub.contains("..") {
                        p.clone()
                    } else {
                        PathBuf::from(p).join(sub).to_string_lossy().into_owned()
                    },
                    dst,
                    read_only: ro,
                },
                VolSrc::Named(n) => Mount::Volume {
                    name: n.clone(),
                    dst,
                    read_only: ro,
                },
                VolSrc::Tmpfs => Mount::Tmpfs { dst },
            })
        })
        .collect()
}

fn env_name(svc: &str) -> String {
    svc.to_uppercase().replace(['-', '.'], "_")
}

pub fn service_env(store: &MemStore, namespace: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for (_, svc) in util::list(store, &format!("services/{namespace}/")) {
        let ports = svc["spec"]["ports"].as_array().cloned().unwrap_or_default();
        let Some(first) = ports.first() else { continue };
        let n = env_name(name(&svc));
        let host = format!("{}.{namespace}.svc.cluster.local", name(&svc));
        let port = first["port"].as_i64().unwrap_or(0);
        let proto = first["protocol"].as_str().unwrap_or("TCP").to_lowercase();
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
        out.push((format!("{n}_PORT"), format!("{proto}://{host}:{port}")));
        for p in &ports {
            let pp = p["port"].as_i64().unwrap_or(0);
            let pr = p["protocol"].as_str().unwrap_or("TCP");
            let base = format!("{n}_PORT_{pp}_{}", pr.to_uppercase());
            out.push((base.clone(), format!("{}://{host}:{pp}", pr.to_lowercase())));
            out.push((format!("{base}_PROTO"), pr.to_lowercase()));
            out.push((format!("{base}_PORT"), pp.to_string()));
            out.push((format!("{base}_ADDR"), host.clone()));
        }
    }
    out
}

fn expand(v: &str, env: &[(String, String)]) -> String {
    let mut out = String::with_capacity(v.len());
    let mut rest = v;
    while let Some(i) = rest.find("$(") {
        out.push_str(&rest[..i]);
        let tail = &rest[i + 2..];
        match tail.find(')') {
            Some(j) => {
                let key = &tail[..j];
                match env.iter().rev().find(|(k, _)| k == key) {
                    Some((_, val)) => out.push_str(val),
                    None => {
                        out.push_str("$(");
                        out.push_str(key);
                        out.push(')');
                    }
                }
                rest = &tail[j + 1..];
            }
            None => {
                out.push_str(&rest[i..]);
                rest = "";
            }
        }
    }
    out.push_str(rest);
    out
}

fn field_ref(ctx: &Ctx, path: &str) -> Option<String> {
    let p = ctx.pod;
    let label = |prefix: &str, field: &str| -> Option<String> {
        let k = path.strip_prefix(prefix)?.strip_suffix("']")?;
        p["metadata"][field][k].as_str().map(str::to_string)
    };
    Some(match path {
        "metadata.name" => name(p).to_string(),
        "metadata.namespace" => ns(p).to_string(),
        "metadata.uid" => uid(p).to_string(),
        "spec.nodeName" => ctx.node.to_string(),
        "spec.serviceAccountName" => s(p, "/spec/serviceAccountName").to_string(),
        "status.podIP" | "status.podIPs" => ctx.pod_ip.to_string(),
        "status.hostIP" | "status.hostIPs" => ctx.host_ip.to_string(),
        _ => {
            return label("metadata.labels['", "labels")
                .or_else(|| label("metadata.annotations['", "annotations"));
        }
    })
}

fn resource_ref(c: &Value, r: &Value) -> String {
    let res = s(r, "/resource");
    let (kind, what) = res.split_once('.').unwrap_or(("limits", res));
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
        .unwrap_or(1.0)
        .max(1e-9);
    format!("{}", (val.unwrap_or(0.0) / div).ceil() as i64)
}

pub fn build_env(ctx: &Ctx, c: &Value) -> Result<Vec<(String, String)>, String> {
    let namespace = ns(ctx.pod);
    let mut env: Vec<(String, String)> = Vec::new();
    let set = |env: &mut Vec<(String, String)>, k: String, v: String| {
        env.retain(|(x, _)| *x != k);
        env.push((k, v));
    };
    if ctx.pod["spec"]["enableServiceLinks"].as_bool() != Some(false) {
        for (k, v) in service_env(ctx.store, namespace) {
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
                Some(field_ref(ctx, s(vf, "/fieldRef/fieldPath")).unwrap_or_default())
            } else if vf["resourceFieldRef"].is_object() {
                let cname = s(vf, "/resourceFieldRef/containerName");
                let target = if cname.is_empty() {
                    c
                } else {
                    ctx.pod["spec"]["containers"]
                        .as_array()
                        .and_then(|a| a.iter().find(|x| x["name"] == cname))
                        .unwrap_or(c)
                };
                Some(resource_ref(target, &vf["resourceFieldRef"]))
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

pub fn container_spec(
    ctx: &Ctx,
    c: &Value,
    init: bool,
    vols: &HashMap<String, VolSrc>,
    network: &str,
    aliases: Vec<String>,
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
    if init {
        labels.insert("krab.io/init".into(), "true".into());
    }
    let limit = |r: &str| c["resources"]["limits"][r].as_str().and_then(quantity);
    let hostname = match s(pod, "/spec/hostname") {
        "" => name(pod),
        h => h,
    };
    let namespace = ns(pod);
    let ports = c["ports"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| {
            Some(PortSpec {
                container_port: p["containerPort"].as_u64()? as u16,
                protocol: p["protocol"].as_str().unwrap_or("TCP").to_string(),
                host_port: p["hostPort"].as_u64().map(|x| x as u16),
                host_ip: p["hostIP"].as_str().map(str::to_string),
            })
        })
        .collect();
    let user = c["securityContext"]["runAsUser"]
        .as_i64()
        .or_else(|| pod["spec"]["securityContext"]["runAsUser"].as_i64())
        .map(|u| u.to_string());
    Ok(ContainerSpec {
        name: container_name(namespace, name(pod), cname),
        image: s(c, "/image").to_string(),
        command: strs(&c["command"]),
        args: strs(&c["args"]),
        env: env.iter().map(|(k, v)| format!("{k}={v}")).collect(),
        working_dir: c["workingDir"].as_str().map(str::to_string),
        ports,
        labels,
        restart: if init {
            RestartPolicy::Never
        } else {
            RestartPolicy::parse(s(pod, "/spec/restartPolicy"))
        },
        memory_bytes: limit("memory").map(|m| m as i64),
        nano_cpus: limit("cpu").map(|c| (c * 1e9) as i64),
        mounts: mounts(c, vols),
        hostname: Some(hostname.chars().take(63).collect()),
        dns_search: vec![
            format!("{namespace}.svc.cluster.local"),
            "svc.cluster.local".into(),
            "cluster.local".into(),
        ],
        dns_options: vec!["ndots:5".into()],
        network: Some(network.to_string()),
        aliases,
        user,
        tty: c["tty"].as_bool() == Some(true),
        stdin: c["stdin"].as_bool() == Some(true),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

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
        let c = json!({"name": "c", "resources": {"limits": {"memory": "64Mi", "cpu": "500m"}},
        "envFrom": [{"configMapRef": {"name": "cfg"}, "prefix": "CFG_"}],
        "env": [
            {"name": "A", "value": "x"},
            {"name": "B", "value": "$(A)-y"},
            {"name": "MODE", "valueFrom": {"configMapKeyRef": {"name": "cfg", "key": "MODE"}}},
            {"name": "PASS", "valueFrom": {"secretKeyRef": {"name": "sec", "key": "PASS"}}},
            {"name": "POD", "valueFrom": {"fieldRef": {"fieldPath": "metadata.name"}}},
            {"name": "APP", "valueFrom": {"fieldRef": {"fieldPath": "metadata.labels['app']"}}},
            {"name": "IP", "valueFrom": {"fieldRef": {"fieldPath": "status.podIP"}}},
            {"name": "MEM", "valueFrom": {"resourceFieldRef": {"resource": "limits.memory", "divisor": "1Mi"}}},
            {"name": "CPU", "valueFrom": {"resourceFieldRef": {"resource": "limits.cpu", "divisor": "1m"}}}
        ]});
        let ctx = Ctx {
            store: &st,
            pod: &pod,
            node: "n1",
            pod_ip: "10.1.1.1",
            host_ip: "",
        };
        let env: BTreeMap<String, String> = build_env(&ctx, &c).unwrap().into_iter().collect();
        assert_eq!(env["CFG_MODE"], "prod");
        assert_eq!(env["B"], "x-y");
        assert_eq!(env["MODE"], "prod");
        assert_eq!(env["PASS"], "hunter2");
        assert_eq!(env["POD"], "p");
        assert_eq!(env["APP"], "a");
        assert_eq!(env["IP"], "10.1.1.1");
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
        assert_eq!(spec.labels["krab.io/uid"], "u1");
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
            {"name": "c", "configMap": {"name": "cfg", "items": [{"key": "a.conf", "path": "sub/app.conf"}]}},
            {"name": "e", "emptyDir": {}},
            {"name": "m", "emptyDir": {"medium": "Memory"}}
        ]}});
        let vols = prepare_volumes(&st, &pod, &root).unwrap();
        let f = root.join("u2/s/token");
        assert_eq!(fs::read(&f).unwrap(), b"hunter2");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&f).unwrap().permissions().mode() & 0o777,
                0o400
            );
        }
        assert_eq!(
            fs::read_to_string(root.join("u2/c/sub/app.conf")).unwrap(),
            "x=1"
        );
        let c = json!({"volumeMounts": [{"name": "s", "mountPath": "/s"}, {"name": "e", "mountPath": "/e"}, {"name": "m", "mountPath": "/m"}]});
        let m = mounts(&c, &vols);
        assert!(matches!(&m[1], Mount::Volume { name, .. } if name == "krab_u2_e"));
        assert!(matches!(&m[2], Mount::Tmpfs { .. }));
        fs::remove_dir_all(&root).unwrap();
        let missing = json!({"metadata": {"name": "p", "namespace": "default", "uid": "u3"}, "spec": {"volumes": [{"name": "s", "secret": {"secretName": "nope"}}]}});
        assert!(prepare_volumes(&st, &missing, &root).is_err());
    }
}
