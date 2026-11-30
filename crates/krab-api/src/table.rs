use crate::util::{age, now_secs, parse_rfc3339};
use serde_json::{Value, json};

pub struct Col(pub &'static str, pub &'static str, pub u8);

pub fn columns(kind: &str) -> &'static [Col] {
    match kind {
        "Pod" => &[
            Col("Name", "string", 0),
            Col("Ready", "string", 0),
            Col("Status", "string", 0),
            Col("Restarts", "integer", 0),
            Col("Age", "string", 0),
            Col("IP", "string", 1),
            Col("Node", "string", 1),
        ],
        "Node" => &[
            Col("Name", "string", 0),
            Col("Status", "string", 0),
            Col("Roles", "string", 0),
            Col("Age", "string", 0),
            Col("Version", "string", 0),
            Col("Internal-IP", "string", 1),
            Col("OS-Image", "string", 1),
            Col("Kernel-Version", "string", 1),
            Col("Container-Runtime", "string", 1),
        ],
        "Namespace" => &[
            Col("Name", "string", 0),
            Col("Status", "string", 0),
            Col("Age", "string", 0),
        ],
        "Event" => &[
            Col("Last Seen", "string", 0),
            Col("Type", "string", 0),
            Col("Reason", "string", 0),
            Col("Object", "string", 0),
            Col("Message", "string", 0),
        ],
        "Deployment" => &[
            Col("Name", "string", 0),
            Col("Ready", "string", 0),
            Col("Up-to-date", "integer", 0),
            Col("Available", "integer", 0),
            Col("Age", "string", 0),
            Col("Containers", "string", 1),
            Col("Images", "string", 1),
            Col("Selector", "string", 1),
        ],
        "ReplicaSet" => &[
            Col("Name", "string", 0),
            Col("Desired", "integer", 0),
            Col("Current", "integer", 0),
            Col("Ready", "integer", 0),
            Col("Age", "string", 0),
            Col("Containers", "string", 1),
            Col("Images", "string", 1),
            Col("Selector", "string", 1),
        ],
        "Service" => &[
            Col("Name", "string", 0),
            Col("Type", "string", 0),
            Col("Cluster-IP", "string", 0),
            Col("External-IP", "string", 0),
            Col("Port(s)", "string", 0),
            Col("Age", "string", 0),
            Col("Selector", "string", 1),
        ],
        "ConfigMap" => &[
            Col("Name", "string", 0),
            Col("Data", "integer", 0),
            Col("Age", "string", 0),
        ],
        "Secret" => &[
            Col("Name", "string", 0),
            Col("Type", "string", 0),
            Col("Data", "integer", 0),
            Col("Age", "string", 0),
        ],
        "Endpoints" => &[
            Col("Name", "string", 0),
            Col("Endpoints", "string", 0),
            Col("Age", "string", 0),
        ],
        "ServiceAccount" => &[
            Col("Name", "string", 0),
            Col("Secrets", "integer", 0),
            Col("Age", "string", 0),
        ],
        "Lease" => &[
            Col("Name", "string", 0),
            Col("Holder", "string", 0),
            Col("Age", "string", 0),
        ],
        "PersistentVolumeClaim" => &[
            Col("Name", "string", 0),
            Col("Status", "string", 0),
            Col("Volume", "string", 0),
            Col("Capacity", "string", 0),
            Col("Access Modes", "string", 0),
            Col("StorageClass", "string", 0),
            Col("Age", "string", 0),
            Col("VolumeMode", "string", 1),
        ],
        "PersistentVolume" => &[
            Col("Name", "string", 0),
            Col("Capacity", "string", 0),
            Col("Access Modes", "string", 0),
            Col("Reclaim Policy", "string", 0),
            Col("Status", "string", 0),
            Col("Claim", "string", 0),
            Col("StorageClass", "string", 0),
            Col("Reason", "string", 0),
            Col("Age", "string", 0),
            Col("VolumeMode", "string", 1),
        ],
        "StorageClass" => &[
            Col("Name", "string", 0),
            Col("Provisioner", "string", 0),
            Col("ReclaimPolicy", "string", 0),
            Col("VolumeBindingMode", "string", 0),
            Col("AllowVolumeExpansion", "string", 0),
            Col("Age", "string", 0),
        ],
        _ => &[Col("Name", "string", 0), Col("Age", "string", 0)],
    }
}

fn access_modes(o: &Value, p: &str) -> String {
    o.pointer(p)
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(|m| match m {
                    "ReadWriteOnce" => "RWO",
                    "ReadOnlyMany" => "ROX",
                    "ReadWriteMany" => "RWX",
                    "ReadWriteOncePod" => "RWOP",
                    x => x,
                })
                .collect::<Vec<_>>()
                .join(",")
        })
        .unwrap_or_default()
}

fn n(o: &Value, p: &str) -> i64 {
    o.pointer(p).and_then(Value::as_i64).unwrap_or(0)
}

fn count(o: &Value, keys: &[&str]) -> usize {
    keys.iter()
        .filter_map(|k| o.get(*k).and_then(Value::as_object))
        .map(|m| m.len())
        .sum()
}

fn workload_wide(o: &Value) -> [Value; 3] {
    let cs: Vec<&Value> = o
        .pointer("/spec/template/spec/containers")
        .and_then(Value::as_array)
        .map(|a| a.iter().collect())
        .unwrap_or_default();
    let names: Vec<&str> = cs.iter().filter_map(|c| c["name"].as_str()).collect();
    let images: Vec<&str> = cs.iter().filter_map(|c| c["image"].as_str()).collect();
    let mut sel: Vec<String> = o
        .pointer("/spec/selector/matchLabels")
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .map(|(k, v)| format!("{k}={}", v.as_str().unwrap_or("")))
                .collect()
        })
        .unwrap_or_default();
    sel.sort();
    [
        json!(names.join(",")),
        json!(images.join(",")),
        json!(sel.join(",")),
    ]
}

fn service_ports(o: &Value) -> String {
    let ports: Vec<String> = o
        .pointer("/spec/ports")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .map(|p| {
                    let proto = p["protocol"].as_str().unwrap_or("TCP");
                    match p["nodePort"].as_u64() {
                        Some(np) => format!("{}:{np}/{proto}", p["port"]),
                        None => format!("{}/{proto}", p["port"]),
                    }
                })
                .collect()
        })
        .unwrap_or_default();
    if ports.is_empty() {
        "<none>".into()
    } else {
        ports.join(",")
    }
}

fn external_ip(o: &Value) -> String {
    let ext: Vec<&str> = o
        .pointer("/spec/externalIPs")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let lb: Vec<&str> = o
        .pointer("/status/loadBalancer/ingress")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|i| i["ip"].as_str().or(i["hostname"].as_str()))
                .collect()
        })
        .unwrap_or_default();
    match s(o, "/spec/type") {
        "ExternalName" => s(o, "/spec/externalName").to_string(),
        "LoadBalancer" if lb.is_empty() && ext.is_empty() => "<pending>".into(),
        _ if ext.is_empty() && lb.is_empty() => "<none>".into(),
        _ => lb.into_iter().chain(ext).collect::<Vec<_>>().join(","),
    }
}

fn s<'a>(o: &'a Value, p: &str) -> &'a str {
    o.pointer(p).and_then(Value::as_str).unwrap_or("")
}

fn age_of(o: &Value, p: &str) -> String {
    parse_rfc3339(s(o, p))
        .map(|t| age(now_secs() - t))
        .unwrap_or_else(|| "<unknown>".into())
}

pub fn pod_status(o: &Value) -> String {
    let st = o.pointer("/status/containerStatuses/0/state");
    if let Some(st) = st {
        if st.get("running").is_some() {
            return "Running".into();
        }
        if let Some(t) = st.get("terminated") {
            return t
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("Terminated")
                .into();
        }
        if let Some(w) = st.get("waiting") {
            return w
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("Waiting")
                .into();
        }
    }
    s(o, "/status/phase").into()
}

pub fn cells(kind: &str, o: &Value) -> Vec<Value> {
    let name = s(o, "/metadata/name");
    match kind {
        "Pod" => {
            let st: Vec<&Value> = o
                .pointer("/status/containerStatuses")
                .and_then(Value::as_array)
                .map(|a| a.iter().collect())
                .unwrap_or_default();
            let total = o
                .pointer("/spec/containers")
                .and_then(Value::as_array)
                .map(Vec::len)
                .unwrap_or(0)
                .max(st.len());
            let ready = st.iter().filter(|c| c["ready"] == true).count();
            let restarts: u64 = st.iter().filter_map(|c| c["restartCount"].as_u64()).sum();
            vec![
                json!(name),
                json!(format!("{ready}/{total}")),
                json!(pod_status(o)),
                json!(restarts),
                json!(age_of(o, "/metadata/creationTimestamp")),
                json!(s(o, "/status/podIP")),
                json!(s(o, "/spec/nodeName")),
            ]
        }
        "Node" => {
            let ready = o
                .pointer("/status/conditions")
                .and_then(Value::as_array)
                .and_then(|c| c.iter().find(|c| c["type"] == "Ready"))
                .map(|c| c["status"] == "True")
                .unwrap_or(false);
            let roles: Vec<String> = o
                .pointer("/metadata/labels")
                .and_then(Value::as_object)
                .map(|l| {
                    l.keys()
                        .filter_map(|k| k.strip_prefix("node-role.kubernetes.io/"))
                        .map(String::from)
                        .collect()
                })
                .unwrap_or_default();
            let ip = o
                .pointer("/status/addresses")
                .and_then(Value::as_array)
                .and_then(|a| a.iter().find(|a| a["type"] == "InternalIP"))
                .and_then(|a| a["address"].as_str())
                .unwrap_or("");
            vec![
                json!(name),
                json!(if ready { "Ready" } else { "NotReady" }),
                json!(if roles.is_empty() {
                    "<none>".to_string()
                } else {
                    roles.join(",")
                }),
                json!(age_of(o, "/metadata/creationTimestamp")),
                json!(s(o, "/status/nodeInfo/kubeletVersion")),
                json!(ip),
                json!(s(o, "/status/nodeInfo/osImage")),
                json!(s(o, "/status/nodeInfo/kernelVersion")),
                json!(s(o, "/status/nodeInfo/containerRuntimeVersion")),
            ]
        }
        "Namespace" => vec![
            json!(name),
            json!(s(o, "/status/phase")),
            json!(age_of(o, "/metadata/creationTimestamp")),
        ],
        "Event" => vec![
            json!(age_of(o, "/lastTimestamp")),
            json!(s(o, "/type")),
            json!(s(o, "/reason")),
            json!(format!(
                "{}/{}",
                s(o, "/involvedObject/kind").to_lowercase(),
                s(o, "/involvedObject/name")
            )),
            json!(s(o, "/message")),
        ],
        "Deployment" => {
            let [c, i, sel] = workload_wide(o);
            vec![
                json!(name),
                json!(format!(
                    "{}/{}",
                    n(o, "/status/readyReplicas"),
                    n(o, "/spec/replicas")
                )),
                json!(n(o, "/status/updatedReplicas")),
                json!(n(o, "/status/availableReplicas")),
                json!(age_of(o, "/metadata/creationTimestamp")),
                c,
                i,
                sel,
            ]
        }
        "ReplicaSet" => {
            let [c, i, sel] = workload_wide(o);
            vec![
                json!(name),
                json!(n(o, "/spec/replicas")),
                json!(n(o, "/status/replicas")),
                json!(n(o, "/status/readyReplicas")),
                json!(age_of(o, "/metadata/creationTimestamp")),
                c,
                i,
                sel,
            ]
        }
        "Service" => {
            let mut sel: Vec<String> = o
                .pointer("/spec/selector")
                .and_then(Value::as_object)
                .map(|m| {
                    m.iter()
                        .map(|(k, v)| format!("{k}={}", v.as_str().unwrap_or("")))
                        .collect()
                })
                .unwrap_or_default();
            sel.sort();
            let ip = s(o, "/spec/clusterIP");
            vec![
                json!(name),
                json!(s(o, "/spec/type")),
                json!(if ip.is_empty() { "<none>" } else { ip }),
                json!(external_ip(o)),
                json!(service_ports(o)),
                json!(age_of(o, "/metadata/creationTimestamp")),
                json!(if sel.is_empty() {
                    "<none>".to_string()
                } else {
                    sel.join(",")
                }),
            ]
        }
        "ConfigMap" => vec![
            json!(name),
            json!(count(o, &["data", "binaryData"])),
            json!(age_of(o, "/metadata/creationTimestamp")),
        ],
        "Secret" => vec![
            json!(name),
            json!(s(o, "/type")),
            json!(count(o, &["data"])),
            json!(age_of(o, "/metadata/creationTimestamp")),
        ],
        "Endpoints" => {
            let mut eps = Vec::new();
            for sub in o
                .get("subsets")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                for a in sub
                    .get("addresses")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    let ip = a["ip"].as_str().unwrap_or("");
                    match sub
                        .get("ports")
                        .and_then(Value::as_array)
                        .filter(|p| !p.is_empty())
                    {
                        Some(ps) => eps.extend(ps.iter().map(|p| format!("{ip}:{}", p["port"]))),
                        None => eps.push(ip.to_string()),
                    }
                }
            }
            let shown = if eps.is_empty() {
                "<none>".to_string()
            } else if eps.len() > 3 {
                format!("{} + {} more...", eps[..3].join(","), eps.len() - 3)
            } else {
                eps.join(",")
            };
            vec![
                json!(name),
                json!(shown),
                json!(age_of(o, "/metadata/creationTimestamp")),
            ]
        }
        "ServiceAccount" => vec![
            json!(name),
            json!(
                o.get("secrets")
                    .and_then(Value::as_array)
                    .map(Vec::len)
                    .unwrap_or(0)
            ),
            json!(age_of(o, "/metadata/creationTimestamp")),
        ],
        "Lease" => {
            let h = s(o, "/spec/holderIdentity");
            vec![
                json!(name),
                json!(if h.is_empty() { "<none>" } else { h }),
                json!(age_of(o, "/metadata/creationTimestamp")),
            ]
        }
        "PersistentVolumeClaim" => {
            let bound = s(o, "/status/phase") == "Bound";
            let phase = if o
                .pointer("/metadata/deletionTimestamp")
                .is_some_and(Value::is_string)
            {
                "Terminating"
            } else {
                s(o, "/status/phase")
            };
            vec![
                json!(name),
                json!(phase),
                json!(s(o, "/spec/volumeName")),
                json!(if bound {
                    s(o, "/status/capacity/storage")
                } else {
                    ""
                }),
                json!(if bound {
                    access_modes(o, "/status/accessModes")
                } else {
                    String::new()
                }),
                json!(s(o, "/spec/storageClassName")),
                json!(age_of(o, "/metadata/creationTimestamp")),
                json!(s(o, "/spec/volumeMode")),
            ]
        }
        "PersistentVolume" => {
            let claim = match (
                s(o, "/spec/claimRef/namespace"),
                s(o, "/spec/claimRef/name"),
            ) {
                (_, "") => String::new(),
                (n, c) => format!("{n}/{c}"),
            };
            vec![
                json!(name),
                json!(s(o, "/spec/capacity/storage")),
                json!(access_modes(o, "/spec/accessModes")),
                json!(s(o, "/spec/persistentVolumeReclaimPolicy")),
                json!(s(o, "/status/phase")),
                json!(claim),
                json!(s(o, "/spec/storageClassName")),
                json!(s(o, "/status/reason")),
                json!(age_of(o, "/metadata/creationTimestamp")),
                json!(s(o, "/spec/volumeMode")),
            ]
        }
        "StorageClass" => {
            let default = o
                .pointer("/metadata/annotations/storageclass.kubernetes.io~1is-default-class")
                .and_then(Value::as_str)
                == Some("true");
            vec![
                json!(if default {
                    format!("{name} (default)")
                } else {
                    name.to_string()
                }),
                json!(s(o, "/provisioner")),
                json!(match s(o, "/reclaimPolicy") {
                    "" => "Delete",
                    r => r,
                }),
                json!(match s(o, "/volumeBindingMode") {
                    "" => "Immediate",
                    m => m,
                }),
                json!(
                    o.get("allowVolumeExpansion")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
                        .to_string()
                ),
                json!(age_of(o, "/metadata/creationTimestamp")),
            ]
        }
        _ => vec![json!(name), json!(age_of(o, "/metadata/creationTimestamp"))],
    }
}

pub fn column_defs(kind: &str) -> Value {
    Value::Array(columns(kind).iter().map(|c| json!({"name": c.0, "type": c.1, "format": if c.0 == "Name" {"name"} else {""}, "description": c.0, "priority": c.2})).collect())
}

pub fn row(kind: &str, o: &Value) -> Value {
    json!({
        "cells": cells(kind, o),
        "object": {"kind": "PartialObjectMetadata", "apiVersion": "meta.k8s.io/v1", "metadata": o.get("metadata").cloned().unwrap_or(Value::Null)}
    })
}

pub fn table(kind: &str, rv: &str, objs: &[Value], with_columns: bool) -> Value {
    let mut t = json!({
        "kind": "Table",
        "apiVersion": "meta.k8s.io/v1",
        "metadata": {"resourceVersion": rv},
        "rows": objs.iter().map(|o| row(kind, o)).collect::<Vec<_>>()
    });
    if with_columns {
        t["columnDefinitions"] = column_defs(kind);
    }
    t
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pod_row() {
        let o = json!({"metadata":{"name":"a","creationTimestamp":"2026-01-01T00:00:00Z"},"status":{"containerStatuses":[{"ready":true,"restartCount":2,"state":{"running":{}}}]}});
        let c = cells("Pod", &o);
        assert_eq!(c[1], "1/1");
        assert_eq!(c[2], "Running");
        assert_eq!(c[3], 2);
        assert_eq!(c.len(), columns("Pod").len());
    }

    #[test]
    fn storage_rows() {
        let pvc = json!({"metadata": {"name": "data"}, "spec": {"volumeName": "pvc-1", "storageClassName": "local-path", "volumeMode": "Filesystem"}, "status": {"phase": "Bound", "capacity": {"storage": "1Gi"}, "accessModes": ["ReadWriteOnce", "ReadOnlyMany"]}});
        let c = cells("PersistentVolumeClaim", &pvc);
        assert_eq!(
            &c[1..6],
            &[
                json!("Bound"),
                json!("pvc-1"),
                json!("1Gi"),
                json!("RWO,ROX"),
                json!("local-path")
            ]
        );
        let pv = json!({"metadata": {"name": "pvc-1"}, "spec": {"capacity": {"storage": "1Gi"}, "accessModes": ["ReadWriteOnce"], "persistentVolumeReclaimPolicy": "Delete", "claimRef": {"namespace": "default", "name": "data"}}, "status": {"phase": "Bound"}});
        assert_eq!(cells("PersistentVolume", &pv)[5], "default/data");
        let mut gone = pvc.clone();
        gone["metadata"]["deletionTimestamp"] = json!("2026-11-30T00:00:00Z");
        assert_eq!(cells("PersistentVolumeClaim", &gone)[1], "Terminating");
        let sc = json!({"metadata": {"name": "local-path", "annotations": {"storageclass.kubernetes.io/is-default-class": "true"}}, "provisioner": "krab.io/local-path"});
        assert_eq!(cells("StorageClass", &sc)[0], "local-path (default)");
    }

    #[test]
    fn cells_match_columns() {
        for k in [
            "Node",
            "Namespace",
            "Event",
            "Other",
            "Deployment",
            "ReplicaSet",
            "Service",
            "ConfigMap",
            "Secret",
            "Endpoints",
            "ServiceAccount",
            "Lease",
            "PersistentVolumeClaim",
            "PersistentVolume",
            "StorageClass",
        ] {
            assert_eq!(
                cells(k, &json!({"metadata": {"name": "x"}})).len(),
                columns(k).len()
            );
        }
    }
}
