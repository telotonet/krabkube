use crate::client::Client;
use krab_controllers::util::{now_micro, now_rfc, s};
use krab_runtime::Runtime;
use krab_runtime::host::{HostInfo, host_info};
use serde_json::{Value, json};
use std::io;
use std::time::Duration;

pub const LEASE_NS: &str = "kube-node-lease";
pub const VERSION: &str = "v1.34.0-krab";
const MERGE: &str = "application/strategic-merge-patch+json";
const HEARTBEAT: Duration = Duration::from_secs(10);
const STATUS_EVERY: u32 = 30;

fn conditions(ready: bool, since: &str) -> Value {
    let now = now_rfc();
    let (st, reason, msg) = if ready {
        ("True", "KubeletReady", "krab agent is posting ready status")
    } else {
        (
            "False",
            "KubeletNotReady",
            "container runtime is unreachable",
        )
    };
    json!([
        {"type": "Ready", "status": st, "lastHeartbeatTime": now, "lastTransitionTime": since, "reason": reason, "message": msg},
        {"type": "MemoryPressure", "status": "False", "lastHeartbeatTime": now, "lastTransitionTime": since, "reason": "KubeletHasSufficientMemory", "message": "kubelet has sufficient memory available"},
        {"type": "DiskPressure", "status": "False", "lastHeartbeatTime": now, "lastTransitionTime": since, "reason": "KubeletHasNoDiskPressure", "message": "kubelet has no disk pressure"},
        {"type": "PIDPressure", "status": "False", "lastHeartbeatTime": now, "lastTransitionTime": since, "reason": "KubeletHasSufficientPID", "message": "kubelet has sufficient PID available"}
    ])
}

fn status(
    host: &HostInfo,
    node: &str,
    (ip, kport): (&str, u16),
    runtime: &str,
    ready: bool,
    since: &str,
) -> Value {
    let mem = format!("{}Ki", host.mem_total_kib);
    json!({
        "capacity": {"cpu": host.cpus.to_string(), "memory": mem, "pods": "110"},
        "allocatable": {"cpu": host.cpus.to_string(), "memory": mem, "pods": "110"},
        "conditions": conditions(ready, since),
        "addresses": [{"type": "InternalIP", "address": ip}, {"type": "Hostname", "address": node}],
        "daemonEndpoints": {"kubeletEndpoint": {"Port": if kport == 0 { 10250 } else { kport }}},
        "nodeInfo": {
            "machineID": host.machine_id,
            "systemUUID": host.machine_id,
            "bootID": host.boot_id,
            "kernelVersion": host.kernel,
            "osImage": host.os_image,
            "containerRuntimeVersion": runtime,
            "kubeletVersion": VERSION,
            "kubeProxyVersion": VERSION,
            "operatingSystem": "linux",
            "architecture": host.arch
        }
    })
}

fn node_path(node: &str) -> String {
    format!("/api/v1/nodes/{node}")
}

fn lease_path(node: &str) -> String {
    format!("/apis/coordination.k8s.io/v1/namespaces/{LEASE_NS}/leases/{node}")
}

fn bad(what: &str, code: u16, body: &Value) -> io::Error {
    io::Error::other(format!("{what}: HTTP {code} {}", s(body, "/message")))
}

pub async fn register<R: Runtime>(
    c: &Client,
    node: &str,
    ip: &str,
    kport: u16,
    rt: &R,
) -> io::Result<Value> {
    let host = host_info();
    let runtime = format!("krab-{}://{}", rt.name(), env!("CARGO_PKG_VERSION"));
    let now = now_rfc();
    let st = status(&host, node, (ip, kport), &runtime, true, &now);
    let (code, existing) = c.get(&node_path(node)).await?;
    if code == 404 {
        let body = json!({
            "apiVersion": "v1",
            "kind": "Node",
            "metadata": {"name": node, "labels": {
                "kubernetes.io/hostname": node,
                "kubernetes.io/os": "linux",
                "kubernetes.io/arch": host.arch,
                "krab.io/agent": "true"
            }},
            "spec": {},
            "status": st
        });
        let (code, created) = c.post("/api/v1/nodes", &body).await?;
        if code != 201 && code != 200 && code != 409 {
            return Err(bad("create node", code, &created));
        }
    } else if code != 200 {
        return Err(bad("get node", code, &existing));
    }
    let (code, out) = c
        .patch(
            &format!("{}/status", node_path(node)),
            MERGE,
            &json!({"status": st}),
        )
        .await?;
    if code != 200 {
        return Err(bad("patch node status", code, &out));
    }
    Ok(out)
}

async fn renew_lease(c: &Client, node: &str, uid: &str) -> io::Result<()> {
    let renew = now_micro();
    let (code, out) = c
        .patch(
            &lease_path(node),
            "application/merge-patch+json",
            &json!({"spec": {"holderIdentity": node, "leaseDurationSeconds": 40, "renewTime": renew}}),
        )
        .await?;
    match code {
        200 => Ok(()),
        404 => {
            let body = json!({
                "apiVersion": "coordination.k8s.io/v1",
                "kind": "Lease",
                "metadata": {"name": node, "namespace": LEASE_NS,
                    "ownerReferences": [{"apiVersion": "v1", "kind": "Node", "name": node, "uid": uid}]},
                "spec": {"holderIdentity": node, "leaseDurationSeconds": 40, "renewTime": renew}
            });
            let (code, out) = c
                .post(
                    &format!("/apis/coordination.k8s.io/v1/namespaces/{LEASE_NS}/leases"),
                    &body,
                )
                .await?;
            if matches!(code, 200 | 201 | 409) {
                Ok(())
            } else {
                Err(bad("create lease", code, &out))
            }
        }
        _ => Err(bad("renew lease", code, &out)),
    }
}

pub async fn run<R: Runtime>(
    c: &Client,
    node: &str,
    ip: &str,
    kport: u16,
    rt: &R,
    mut node_obj: Value,
) {
    let host = host_info();
    let runtime = format!("krab-{}://{}", rt.name(), env!("CARGO_PKG_VERSION"));
    let mut since = now_rfc();
    let mut last_ready = true;
    let mut tick = tokio::time::interval(HEARTBEAT);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut n = 0u32;
    loop {
        tick.tick().await;
        let ready = tokio::time::timeout(Duration::from_secs(8), rt.list())
            .await
            .is_ok_and(|r| r.is_ok());
        let uid = s(&node_obj, "/metadata/uid").to_string();
        if let Err(e) = renew_lease(c, node, &uid).await {
            eprintln!("krab-agent: {e}");
        }
        n += 1;
        if ready != last_ready || n >= STATUS_EVERY {
            if ready != last_ready {
                since = now_rfc();
            }
            let st = status(&host, node, (ip, kport), &runtime, ready, &since);
            match c
                .patch(
                    &format!("{}/status", node_path(node)),
                    MERGE,
                    &json!({"status": st}),
                )
                .await
            {
                Ok((200, out)) => {
                    node_obj = out;
                    last_ready = ready;
                    n = 0;
                }
                Ok((404, _)) => {
                    if let Ok(out) = register(c, node, ip, kport, rt).await {
                        node_obj = out;
                        last_ready = ready;
                        n = 0;
                    }
                }
                Ok((code, out)) => eprintln!("krab-agent: {}", bad("node status", code, &out)),
                Err(e) => eprintln!("krab-agent: node status: {e}"),
            }
        }
    }
}
