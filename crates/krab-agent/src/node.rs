use crate::client::Client;
use krab_controllers::kubelet::ShutdownState;
use krab_controllers::util::{self, now_micro, now_rfc, s};
use krab_runtime::Runtime;
use krab_runtime::host::{HostInfo, disk_free_percent, host_info, meminfo, threads_used_percent};
use krab_store::MemStore;
use serde_json::{Value, json};
use std::io;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;

pub const LEASE_NS: &str = "kube-node-lease";
pub const VERSION: &str = "v1.34.0-krab";
const MERGE: &str = "application/strategic-merge-patch+json";
const HEARTBEAT: Duration = Duration::from_secs(10);
const STATUS_EVERY: u32 = 30;
const TRANSITION_SAMPLES: u32 = 30;
const READY_LOST_SAMPLES: u32 = 3;

#[derive(Default)]
pub struct SignalLatch {
    steady: bool,
    gone: u32,
}

impl SignalLatch {
    pub fn sample(&mut self, raw: bool, threshold: u32) -> bool {
        if raw {
            self.steady = true;
            self.gone = 0;
        } else if self.steady {
            self.gone = self.gone.saturating_add(1);
            if self.gone >= threshold {
                self.steady = false;
            }
        }
        self.steady
    }
}
pub const ADDRESS_EVERY: Duration = Duration::from_secs(10);

pub struct NodeAddress {
    current: String,
    candidate: Option<String>,
    hits: u32,
}

impl NodeAddress {
    pub fn new(current: String) -> Self {
        Self {
            current,
            candidate: None,
            hits: 0,
        }
    }

    /// Records the latest probe. A different address is published only after
    /// two consecutive matching samples so a transient route flap never flips
    /// the node address; a probe failure resets the candidate. Returns true
    /// when this sample changed the published address.
    pub fn sample(&mut self, raw: Option<String>) -> bool {
        let Some(raw) = raw.filter(|r| *r != self.current) else {
            self.candidate = None;
            self.hits = 0;
            return false;
        };
        if self.candidate.as_deref() == Some(raw.as_str()) {
            self.hits += 1;
        } else {
            self.candidate = Some(raw);
            self.hits = 1;
        }
        if self.hits < 2 {
            return false;
        }
        self.current = self.candidate.take().unwrap();
        self.hits = 0;
        true
    }
}

/// Re-probes the node address after boot (DHCP renew, uplink flap) so the
/// agent stops carrying the boot IP forever: a confirmed change is published
/// to the status loop and written into the local node mirror, which feeds
/// status.hostIP. The WireGuard endpoint republishes from the same channel.
pub async fn track_ip<P: Fn() -> Option<String>>(
    store: &MemStore,
    node: &str,
    tx: watch::Sender<String>,
    every: Duration,
    probe: P,
) {
    let mut addr = NodeAddress::new(tx.borrow().clone());
    let mut tick = tokio::time::interval(every);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        if !addr.sample(probe()) {
            continue;
        }
        eprintln!(
            "krab-agent: node address changed to {}, republishing",
            addr.current
        );
        let _ = tx.send(addr.current.clone());
        let key = format!("nodes/{node}");
        if let Some(mut obj) = util::get(store, &key) {
            obj["status"]["addresses"] = json!([
                {"type": "InternalIP", "address": &addr.current},
                {"type": "Hostname", "address": node}
            ]);
            store.put(&key, |_| bytes::Bytes::from(obj.to_string()));
        }
    }
}

pub(crate) const MEM_AVAILABLE_MIN_KIB: u64 = 100 * 1024;
const DISK_FREE_MIN_PERCENT: u64 = 10;
const PID_USED_MAX_PERCENT: u64 = 90;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Pressure {
    memory: bool,
    disk: bool,
    pid: bool,
}

impl Pressure {
    fn published(conditions: &[Value]) -> Self {
        let active = |kind| {
            conditions
                .iter()
                .any(|c| c["type"] == kind && c["status"] == "True")
        };
        Self {
            memory: active("MemoryPressure"),
            disk: active("DiskPressure"),
            pid: active("PIDPressure"),
        }
    }
}

fn pressure_from(mem_avail_kib: u64, disk_free: Option<u64>, pid_used: Option<u64>) -> Pressure {
    Pressure {
        memory: mem_avail_kib < MEM_AVAILABLE_MIN_KIB,
        disk: disk_free.is_some_and(|f| f < DISK_FREE_MIN_PERCENT),
        pid: pid_used.is_some_and(|u| u > PID_USED_MAX_PERCENT),
    }
}

fn pressure() -> Pressure {
    pressure_from(
        meminfo().1,
        ["/var/lib", "/"].iter().find_map(|p| disk_free_percent(p)),
        threads_used_percent(),
    )
}

fn pressure_cond(kind: &str, on: bool, now: &str, good: (&str, &str), bad: (&str, &str)) -> Value {
    let (reason, msg) = if on { bad } else { good };
    json!({"type": kind, "status": if on { "True" } else { "False" }, "lastHeartbeatTime": now, "lastTransitionTime": now, "reason": reason, "message": msg})
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Starting,
    Ready,
    NotReady,
    Shutdown,
}

impl Phase {
    fn of(ready: bool, shutdown: bool) -> Self {
        if shutdown {
            Phase::Shutdown
        } else if ready {
            Phase::Ready
        } else {
            Phase::NotReady
        }
    }
}

fn conditions(phase: Phase, p: Pressure, previous: &[Value]) -> [Value; 4] {
    let now = now_rfc();
    let (st, reason, msg) = match phase {
        Phase::Starting => (
            "Unknown",
            "KubeletNotReady",
            "container runtime has not been checked yet",
        ),
        Phase::Shutdown => (
            "False",
            "NodeShutdownInProgress",
            "Node is shutting down in progress",
        ),
        Phase::Ready => ("True", "KubeletReady", "krab agent is posting ready status"),
        Phase::NotReady => (
            "False",
            "KubeletNotReady",
            "container runtime is unreachable",
        ),
    };
    let mut current = [
        json!({"type": "Ready", "status": st, "lastHeartbeatTime": now, "lastTransitionTime": now, "reason": reason, "message": msg}),
        pressure_cond(
            "MemoryPressure",
            p.memory,
            &now,
            (
                "KubeletHasSufficientMemory",
                "kubelet has sufficient memory available",
            ),
            (
                "KubeletHasInsufficientMemory",
                "kubelet has insufficient memory available",
            ),
        ),
        pressure_cond(
            "DiskPressure",
            p.disk,
            &now,
            ("KubeletHasNoDiskPressure", "kubelet has no disk pressure"),
            ("KubeletHasDiskPressure", "kubelet has disk pressure"),
        ),
        pressure_cond(
            "PIDPressure",
            p.pid,
            &now,
            (
                "KubeletHasSufficientPID",
                "kubelet has sufficient PID available",
            ),
            (
                "KubeletHasInsufficientPID",
                "kubelet has insufficient PID available",
            ),
        ),
    ];
    for condition in &mut current {
        if let Some(since) = previous
            .iter()
            .find(|last| last["type"] == condition["type"] && last["status"] == condition["status"])
            .and_then(|last| last["lastTransitionTime"].as_str())
        {
            condition["lastTransitionTime"] = json!(since);
        }
    }
    current
}

fn status(
    host: &HostInfo,
    node: &str,
    (ip, kport): (&str, u16),
    runtime: &str,
    phase: Phase,
    p: Pressure,
    previous_conditions: &[Value],
) -> Value {
    let mem = format!("{}Ki", host.mem_total_kib);
    let alloc = format!(
        "{}Ki",
        host.mem_total_kib.saturating_sub(MEM_AVAILABLE_MIN_KIB)
    );
    let mut capacity = json!({"cpu": host.cpus.to_string(), "memory": mem, "pods": "110"});
    let mut allocatable = json!({"cpu": host.cpus.to_string(), "memory": alloc, "pods": "110"});
    if host.nodefs_total_kib > 0 {
        let reserve = host.nodefs_total_kib * DISK_FREE_MIN_PERCENT / 100;
        capacity["ephemeral-storage"] = json!(format!("{}Ki", host.nodefs_total_kib));
        allocatable["ephemeral-storage"] = json!(format!(
            "{}Ki",
            host.nodefs_total_kib.saturating_sub(reserve)
        ));
    }
    json!({
        "capacity": capacity,
        "allocatable": allocatable,
        "conditions": conditions(phase, p, previous_conditions),
        "addresses": [{"type": "InternalIP", "address": ip}, {"type": "Hostname", "address": node}],
        "daemonEndpoints": {"kubeletEndpoint": {"Port": kport}},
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

fn node_conditions(node: &Value) -> &[Value] {
    node["status"]["conditions"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
}

fn lease_path(node: &str) -> String {
    format!("/apis/coordination.k8s.io/v1/namespaces/{LEASE_NS}/leases/{node}")
}

fn bad(what: &str, code: u16, body: &Value) -> io::Error {
    io::Error::other(format!("{what}: HTTP {code} {}", s(body, "/message")))
}

pub fn runtime_version(name: &str) -> String {
    format!("krab-{name}://{}", env!("CARGO_PKG_VERSION"))
}

pub fn kubelet_api_disabled_event(node: &str, uid: &str) -> Value {
    let now = now_rfc();
    let mut involved = json!({"apiVersion": "v1", "kind": "Node", "name": node});
    if !uid.is_empty() {
        involved["uid"] = json!(uid);
    }
    json!({
        "apiVersion": "v1",
        "kind": "Event",
        "metadata": {"name": format!("{node}.kubelet-api-disabled"), "namespace": "default"},
        "involvedObject": involved,
        "reason": "KubeletAPIDisabled",
        "message": "kubelet API is off (--kubelet-listen off): kubectl top, logs and exec cannot reach this node",
        "type": "Normal",
        "source": {"component": "krab", "host": node},
        "firstTimestamp": now,
        "lastTimestamp": now,
        "count": 1,
        "reportingComponent": "krab",
        "reportingInstance": "krab"
    })
}

pub async fn announce_kubelet_api_disabled(c: &Client, node_obj: &Value) {
    let (node, uid) = (s(node_obj, "/metadata/name"), s(node_obj, "/metadata/uid"));
    let body = kubelet_api_disabled_event(node, uid);
    let (code, out) = match c.post("/api/v1/namespaces/default/events", &body).await {
        Ok(r) => r,
        Err(e) => {
            eprintln!("krab-agent: announce kubelet api off: {e}");
            return;
        }
    };
    if !matches!(code, 200 | 201 | 409) {
        eprintln!(
            "krab-agent: announce kubelet api off: HTTP {code} {}",
            s(&out, "/message")
        );
    }
}

pub async fn register(
    c: &Client,
    node: &str,
    ip: &str,
    kport: u16,
    runtime: &str,
) -> io::Result<Value> {
    let host = host_info();
    register_with(
        c,
        node,
        &host,
        RegistrationStatus::Starting {
            endpoint: (ip, kport),
            runtime,
        },
    )
    .await
}

enum RegistrationStatus<'a> {
    Starting {
        endpoint: (&'a str, u16),
        runtime: &'a str,
    },
    Heartbeat(Value),
}

async fn register_with(
    c: &Client,
    node: &str,
    host: &HostInfo,
    registration: RegistrationStatus<'_>,
) -> io::Result<Value> {
    let (code, existing) = c.get(&node_path(node)).await?;
    let previous = match code {
        200 => node_conditions(&existing),
        404 => &[],
        _ => return Err(bad("get node", code, &existing)),
    };
    let st = match registration {
        RegistrationStatus::Starting { endpoint, runtime } => {
            let raw = pressure();
            let published = Pressure::published(previous);
            status(
                host,
                node,
                endpoint,
                runtime,
                Phase::Starting,
                Pressure {
                    memory: raw.memory || published.memory,
                    disk: raw.disk || published.disk,
                    pid: raw.pid || published.pid,
                },
                previous,
            )
        }
        RegistrationStatus::Heartbeat(st) => st,
    };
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
            "status": &st
        });
        let (code, created) = c.post("/api/v1/nodes", &body).await?;
        if code != 201 && code != 200 && code != 409 {
            return Err(bad("create node", code, &created));
        }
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

#[derive(Clone, Copy)]
pub struct Cadence {
    pub heartbeat: Duration,
    pub status_every: u32,
}

impl Default for Cadence {
    fn default() -> Self {
        Self {
            heartbeat: HEARTBEAT,
            status_every: STATUS_EVERY,
        }
    }
}

/// The local copy of the node object keeps the UID that static mirror owners
/// are bound to. A re-registration after the API deleted the node replaces it.
fn adopt_node(store: &MemStore, node: &str, obj: &Value) {
    let key = format!("nodes/{node}");
    util::update(store, &key, |cur| {
        if s(cur, "/metadata/uid") == s(obj, "/metadata/uid") {
            return false;
        }
        *cur = obj.clone();
        true
    });
}

#[allow(clippy::too_many_arguments)]
pub async fn run<R: Runtime>(
    c: &Client,
    store: &MemStore,
    node: &str,
    mut addr: watch::Receiver<String>,
    kport: u16,
    rt: &R,
    mut node_obj: Value,
    shutdown: Option<Arc<ShutdownState>>,
    cadence: Cadence,
) {
    let host = host_info();
    let runtime = runtime_version(rt.name());
    let mut last_phase = Phase::Starting;
    let mut last_pressure = Pressure::published(node_conditions(&node_obj));
    let mut last_addr = addr.borrow_and_update().clone();
    let mut tick = tokio::time::interval(cadence.heartbeat);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let wake = shutdown.as_ref().map(|s| s.wake());
    let mut latches = [last_pressure.memory, last_pressure.disk, last_pressure.pid]
        .map(|steady| SignalLatch { steady, gone: 0 });
    let mut ready_latch = SignalLatch::default();
    let mut n = 0u32;
    loop {
        let raw_ready = tokio::time::timeout(Duration::from_secs(8), rt.list())
            .await
            .is_ok_and(|r| r.is_ok());
        let ready = ready_latch.sample(raw_ready, READY_LOST_SAMPLES);
        let shutting_down = shutdown.as_ref().is_some_and(|s| s.is_pending());
        let uid = s(&node_obj, "/metadata/uid").to_string();
        if let Err(e) = renew_lease(c, node, &uid).await {
            eprintln!("krab-agent: {e}");
        }
        n += 1;
        let raw = pressure();
        let pr = Pressure {
            memory: latches[0].sample(raw.memory, TRANSITION_SAMPLES),
            disk: latches[1].sample(raw.disk, TRANSITION_SAMPLES),
            pid: latches[2].sample(raw.pid, TRANSITION_SAMPLES),
        };
        let phase = Phase::of(ready, shutting_down);
        let ip = addr.borrow_and_update().clone();
        if phase != last_phase
            || pr != last_pressure
            || ip != last_addr
            || n >= cadence.status_every
        {
            let st = status(
                &host,
                node,
                (&ip, kport),
                &runtime,
                phase,
                pr,
                node_conditions(&node_obj),
            );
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
                    adopt_node(store, node, &node_obj);
                    last_phase = phase;
                    last_pressure = pr;
                    last_addr = ip;
                    n = 0;
                }
                Ok((404, _)) => {
                    if let Ok(out) =
                        register_with(c, node, &host, RegistrationStatus::Heartbeat(st)).await
                    {
                        node_obj = out;
                        adopt_node(store, node, &node_obj);
                        last_phase = phase;
                        last_pressure = pr;
                        last_addr = ip;
                        n = 0;
                    }
                }
                Ok((code, out)) => eprintln!("krab-agent: {}", bad("node status", code, &out)),
                Err(e) => eprintln!("krab-agent: node status: {e}"),
            }
        }
        match &wake {
            Some(w) => tokio::select! {
                _ = tick.tick() => {}
                _ = w.notified() => {}
            },
            None => {
                tick.tick().await;
            }
        }
    }
}

#[cfg(test)]
mod pressure_tests {
    use super::*;

    #[test]
    fn the_pressure_condition_asserts_at_once_and_releases_after_the_window() {
        let mut l = SignalLatch::default();
        assert!(l.sample(true, 30));
        for _ in 0..29 {
            assert!(l.sample(false, 30));
        }
        assert!(!l.sample(false, 30));
        assert!(l.sample(true, 30));
        for _ in 0..29 {
            assert!(l.sample(false, 30));
        }
        assert!(!l.sample(false, 30));
    }

    #[test]
    fn a_fresh_observation_renews_the_release_window() {
        let mut l = SignalLatch::default();
        assert!(l.sample(true, 30));
        for _ in 0..20 {
            assert!(l.sample(false, 30));
        }
        assert!(l.sample(true, 30));
        for _ in 0..29 {
            assert!(l.sample(false, 30));
        }
        assert!(!l.sample(false, 30));
    }

    #[test]
    fn thresholds_flip_exactly_at_the_limits() {
        let ok = pressure_from(
            MEM_AVAILABLE_MIN_KIB,
            Some(DISK_FREE_MIN_PERCENT),
            Some(PID_USED_MAX_PERCENT),
        );
        assert!(ok == Pressure::default());
        let p = pressure_from(
            MEM_AVAILABLE_MIN_KIB - 1,
            Some(DISK_FREE_MIN_PERCENT - 1),
            Some(PID_USED_MAX_PERCENT + 1),
        );
        assert!(p.memory && p.disk && p.pid);
        assert!(
            pressure_from(0, None, None)
                == Pressure {
                    memory: true,
                    disk: false,
                    pid: false
                }
        );
    }

    #[test]
    fn conditions_report_pressure_with_reasons() {
        let c = conditions(
            Phase::Ready,
            Pressure {
                memory: true,
                disk: false,
                pid: false,
            },
            &[],
        );
        let mem = c.iter().find(|x| x["type"] == "MemoryPressure").unwrap();
        assert_eq!(mem["status"], "True");
        assert_eq!(mem["reason"], "KubeletHasInsufficientMemory");
        let disk = c.iter().find(|x| x["type"] == "DiskPressure").unwrap();
        assert_eq!(disk["status"], "False");
    }

    #[test]
    fn transition_times_follow_each_published_condition_status() {
        let previous = [
            json!({"type": "DiskPressure", "status": "True", "lastTransitionTime": "td"}),
            json!({"type": "Ready", "status": "Unknown", "lastTransitionTime": "tr"}),
            json!({"type": "MemoryPressure", "status": "False", "lastTransitionTime": "tm"}),
            json!({"type": "PIDPressure", "status": "True", "lastTransitionTime": "tp"}),
        ];
        let pressure = Pressure {
            memory: false,
            disk: false,
            pid: true,
        };
        let current = conditions(Phase::NotReady, pressure, &previous);
        let ready = &current[0];
        let disk = &current[2];
        assert_eq!(ready["status"], "False");
        assert_eq!(ready["lastTransitionTime"], ready["lastHeartbeatTime"]);
        assert_ne!(ready["lastTransitionTime"], "tr");
        assert_eq!(disk["status"], "False");
        assert_eq!(disk["lastTransitionTime"], disk["lastHeartbeatTime"]);
        assert_ne!(disk["lastTransitionTime"], "td");
        assert_eq!(current[1]["lastTransitionTime"], "tm");
        assert_eq!(current[3]["lastTransitionTime"], "tp");

        let shutdown = conditions(Phase::Shutdown, pressure, &current);
        assert_eq!(shutdown[0]["reason"], "NodeShutdownInProgress");
        assert_eq!(
            shutdown[0]["lastTransitionTime"],
            ready["lastTransitionTime"]
        );
    }

    #[test]
    fn status_publishes_ephemeral_storage_like_the_kubelet() {
        let host = HostInfo {
            mem_total_kib: 2_000_000,
            nodefs_total_kib: 100_000_000,
            ..Default::default()
        };
        let st = status(
            &host,
            "n1",
            ("10.0.0.1", 10250),
            "krab-test://0",
            Phase::Ready,
            Pressure::default(),
            &[],
        );
        assert_eq!(st["capacity"]["ephemeral-storage"], "100000000Ki");
        assert_eq!(st["allocatable"]["ephemeral-storage"], "90000000Ki");
        let unknown = status(
            &HostInfo::default(),
            "n1",
            ("10.0.0.1", 10250),
            "krab-test://0",
            Phase::Ready,
            Pressure::default(),
            &[],
        );
        assert!(unknown["capacity"].get("ephemeral-storage").is_none());
        assert!(unknown["allocatable"].get("ephemeral-storage").is_none());
    }

    #[test]
    fn daemon_endpoints_publish_the_real_kubelet_port() {
        let st = |kport: u16| {
            status(
                &HostInfo::default(),
                "n1",
                ("10.0.0.1", kport),
                "krab-test://0",
                Phase::Ready,
                Pressure::default(),
                &[],
            )
        };
        assert_eq!(
            st(10250)["daemonEndpoints"]["kubeletEndpoint"]["Port"],
            10250
        );
        assert_eq!(
            st(11443)["daemonEndpoints"]["kubeletEndpoint"]["Port"],
            11443
        );
        assert_eq!(st(0)["daemonEndpoints"]["kubeletEndpoint"]["Port"], 0);
    }

    #[test]
    fn the_disabled_kubelet_api_event_points_at_the_node() {
        let ev = kubelet_api_disabled_event("w1", "u7");
        assert_eq!(ev["metadata"]["namespace"], "default");
        assert_eq!(ev["metadata"]["name"], "w1.kubelet-api-disabled");
        assert_eq!(ev["involvedObject"]["kind"], "Node");
        assert_eq!(ev["involvedObject"]["name"], "w1");
        assert_eq!(ev["involvedObject"]["uid"], "u7");
        assert_eq!(ev["reason"], "KubeletAPIDisabled");
        assert_eq!(ev["type"], "Normal");
        assert!(
            ev["message"]
                .as_str()
                .unwrap()
                .contains("--kubelet-listen off")
        );
        assert_eq!(
            kubelet_api_disabled_event("w1", "")["involvedObject"].get("uid"),
            None
        );
    }
}

#[cfg(test)]
mod shutdown_tests {
    use super::*;

    #[test]
    fn shutdown_marks_ready_false_with_reason() {
        let c = conditions(Phase::Shutdown, Pressure::default(), &[]);
        let ready = c.iter().find(|x| x["type"] == "Ready").unwrap();
        assert_eq!(ready["status"], "False");
        assert_eq!(ready["reason"], "NodeShutdownInProgress");
    }

    #[test]
    fn ready_recovers_after_shutdown_flag_clears() {
        let c = conditions(Phase::Ready, Pressure::default(), &[]);
        let ready = c.iter().find(|x| x["type"] == "Ready").unwrap();
        assert_eq!(ready["status"], "True");
        assert_eq!(ready["reason"], "KubeletReady");
    }
}

#[cfg(test)]
mod registration_tests {
    use super::*;
    use http_body_util::BodyExt;
    use krab_runtime::{ContainerInfo, LogOpts, Runtime};
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use tokio::sync::mpsc;

    struct Rt {
        down: AtomicBool,
    }

    impl Runtime for Rt {
        fn name(&self) -> &str {
            "fake"
        }
        async fn list(&self) -> io::Result<Vec<ContainerInfo>> {
            if self.down.load(Ordering::SeqCst) {
                return Err(io::Error::other("runtime down"));
            }
            Ok(Vec::new())
        }
        async fn inspect(&self, _info: &mut ContainerInfo) -> io::Result<()> {
            Ok(())
        }
        async fn logs(
            &self,
            _info: &ContainerInfo,
            _opts: &LogOpts,
        ) -> io::Result<mpsc::Receiver<bytes::Bytes>> {
            Err(io::Error::other("unsupported"))
        }
    }

    #[derive(Clone)]
    struct Api {
        node: Arc<Mutex<Option<Value>>>,
        calls: Arc<Mutex<Vec<(String, String, Value)>>>,
        reject_not_ready: Arc<AtomicBool>,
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

    async fn handle(
        api: Api,
        req: hyper::Request<hyper::body::Incoming>,
    ) -> std::io::Result<hyper::Response<http_body_util::Full<bytes::Bytes>>> {
        let method = req.method().to_string();
        let path = req.uri().path().to_string();
        let mut body = Vec::new();
        if let Ok(collected) = req.into_body().collect().await {
            use bytes::Buf;
            let mut buf = collected.aggregate();
            body.resize(buf.remaining(), 0);
            buf.copy_to_slice(&mut body);
        }
        let body: Value = if body.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&body).unwrap_or(Value::Null)
        };
        match (method.as_str(), path.as_str()) {
            ("GET", "/api/v1/nodes/n1") => match &*api.node.lock().unwrap() {
                Some(n) => Ok(json_response(200, n)),
                None => Ok(json_response(404, &json!({"kind": "Status", "code": 404}))),
            },
            ("POST", "/api/v1/nodes") => {
                api.calls.lock().unwrap().push((method, path, body.clone()));
                let mut created = body.clone();
                created["metadata"]["uid"] = json!("u2");
                *api.node.lock().unwrap() = Some(created.clone());
                Ok(json_response(201, &created))
            }
            ("PATCH", "/api/v1/nodes/n1/status") => {
                api.calls.lock().unwrap().push((method, path, body.clone()));
                if api.reject_not_ready.load(Ordering::SeqCst)
                    && ready_of(&body["status"])["status"] == "False"
                {
                    return Ok(json_response(503, &json!({"kind": "Status", "code": 503})));
                }
                let mut guard = api.node.lock().unwrap();
                match guard.as_mut() {
                    Some(n) => {
                        n["status"] = body["status"].clone();
                        Ok(json_response(200, n))
                    }
                    None => Ok(json_response(404, &json!({"kind": "Status", "code": 404}))),
                }
            }
            ("PATCH", p) if p.starts_with("/apis/coordination.k8s.io/") => {
                Ok(json_response(200, &json!({})))
            }
            ("POST", "/api/v1/namespaces/default/events") => {
                let dup = api.calls.lock().unwrap().iter().any(|(_, p, b)| {
                    p == "/api/v1/namespaces/default/events"
                        && b["metadata"]["name"] == body["metadata"]["name"]
                });
                if dup {
                    return Ok(json_response(409, &json!({"kind": "Status", "code": 409})));
                }
                api.calls.lock().unwrap().push((method, path, body.clone()));
                Ok(json_response(201, &body))
            }
            _ => Ok(json_response(404, &json!({"kind": "Status", "code": 404}))),
        }
    }

    async fn serve_api(
        listener: tokio::net::TcpListener,
        acceptor: tokio_rustls::TlsAcceptor,
        api: Api,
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

    async fn fixture() -> (tempfile::TempDir, Arc<Client>, Api) {
        let dir = tempfile::tempdir().unwrap();
        let pki = krab_tls::pki::ensure(dir.path(), "agent", &[]).unwrap();
        let acceptor = krab_tls::tls::acceptor(&pki).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let api = Api {
            node: Arc::new(Mutex::new(None)),
            calls: Arc::new(Mutex::new(Vec::new())),
            reject_not_ready: Arc::new(AtomicBool::new(false)),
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

    fn ready_of(status: &Value) -> Value {
        status["conditions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["type"] == "Ready")
            .cloned()
            .unwrap()
    }

    async fn poll_until<T>(
        api: &Api,
        pick: impl Fn(&Vec<(String, String, Value)>) -> Option<T>,
    ) -> Option<T> {
        for _ in 0..1500 {
            {
                let calls = api.calls.lock().unwrap();
                if let Some(v) = pick(&calls) {
                    return Some(v);
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let calls = api.calls.lock().unwrap();
        pick(&calls)
    }

    #[tokio::test]
    async fn register_creates_the_node_starting_and_patches_status() {
        let (_dir, client, api) = fixture().await;
        let out = register(&client, "n1", "10.0.0.1", 0, "krab-fake://t")
            .await
            .unwrap();
        assert_eq!(out["metadata"]["uid"], "u2");
        let calls = api.calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].0, "POST");
        assert_eq!(ready_of(&calls[0].2["status"])["status"], "Unknown");
        assert_eq!(calls[1].0, "PATCH");
        assert_eq!(ready_of(&calls[1].2["status"])["status"], "Unknown");
        assert_eq!(
            calls[1].2["status"]["daemonEndpoints"]["kubeletEndpoint"]["Port"],
            0
        );
    }

    #[tokio::test]
    async fn starting_and_first_heartbeat_preserve_published_pressure() {
        let (_dir, client, api) = fixture().await;
        let since = "2026-01-01T00:00:00Z";
        let kinds = ["MemoryPressure", "DiskPressure", "PIDPressure"];
        *api.node.lock().unwrap() = Some(json!({
            "kind": "Node",
            "metadata": {"name": "n1", "uid": "u1"},
            "status": {"conditions": kinds.map(|kind| json!({
                "type": kind, "status": "True", "lastTransitionTime": since
            }))}
        }));
        let node_obj = register(&client, "n1", "10.0.0.1", 0, "krab-fake://t")
            .await
            .unwrap();
        let assert_pressure = |status: &Value| {
            let conditions = status["conditions"].as_array().unwrap();
            for kind in kinds {
                let condition = conditions.iter().find(|c| c["type"] == kind).unwrap();
                assert_eq!(condition["status"], "True", "{kind}");
                assert_eq!(condition["lastTransitionTime"], since, "{kind}");
            }
        };
        assert_pressure(&node_obj["status"]);

        let (_tx, rx) = watch::channel("10.0.0.1".to_string());
        let task = tokio::spawn(async move {
            let rt = Rt {
                down: AtomicBool::new(false),
            };
            let store = MemStore::new(1 << 20, 16);
            run(
                &client,
                &store,
                "n1",
                rx,
                0,
                &rt,
                node_obj,
                None,
                Cadence::default(),
            )
            .await;
        });
        let first = poll_until(&api, |calls| {
            calls.iter().find_map(|(_, path, body)| {
                (path == "/api/v1/nodes/n1/status" && ready_of(&body["status"])["status"] == "True")
                    .then(|| body["status"].clone())
            })
        })
        .await
        .expect("the first Ready status patch");
        task.abort();
        assert_pressure(&first);
    }

    #[tokio::test]
    async fn a_disabled_kubelet_api_is_announced_once_with_a_deduping_api() {
        let (_dir, client, api) = fixture().await;
        let node =
            json!({"apiVersion": "v1", "kind": "Node", "metadata": {"name": "n1", "uid": "u2"}});
        announce_kubelet_api_disabled(&client, &node).await;
        announce_kubelet_api_disabled(&client, &node).await;
        let calls = api.calls.lock().unwrap();
        let posted: Vec<&Value> = calls
            .iter()
            .filter(|(_, p, _)| p == "/api/v1/namespaces/default/events")
            .map(|(_, _, b)| b)
            .collect();
        assert_eq!(
            posted.len(),
            1,
            "the deterministic event name lets only one create through"
        );
        assert_eq!(posted[0]["involvedObject"]["uid"], "u2");
        assert_eq!(posted[0]["reason"], "KubeletAPIDisabled");
    }

    #[test]
    fn starting_publishes_an_unknown_ready_that_a_scheduler_will_not_bind_to() {
        let c = conditions(Phase::Starting, Pressure::default(), &[]);
        let ready = c.iter().find(|x| x["type"] == "Ready").unwrap();
        assert_eq!(ready["status"], "Unknown");
        assert_eq!(ready["reason"], "KubeletNotReady");
    }

    #[tokio::test]
    async fn the_cidr_wait_returns_the_assignment_while_the_node_is_starting() {
        let (_dir, client, api) = fixture().await;
        *api.node.lock().unwrap() = Some(json!({
            "kind": "Node",
            "metadata": {"name": "n1", "uid": "u1"},
            "spec": {"podCIDR": "10.244.1.0/24", "podCIDRs": ["10.244.1.0/24"]},
            "status": {}
        }));
        let got = crate::wait_pod_cidr_with(&client, "n1", "10.0.0.1", "native", 1)
            .await
            .unwrap();
        assert_eq!(got.0, "10.244.1.0/24");
        assert_eq!(got.1, None);
        let calls = api.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(ready_of(&calls[0].2["status"])["status"], "Unknown");
    }

    #[tokio::test]
    async fn the_cidr_wait_gives_up_without_publishing_ready() {
        let (_dir, client, api) = fixture().await;
        let err = crate::wait_pod_cidr_with(&client, "n1", "10.0.0.1", "native", 2)
            .await
            .unwrap_err();
        assert!(err.contains("allocate-node-cidrs"), "got {err}");
        let calls = api.calls.lock().unwrap();
        assert_eq!(calls.len(), 3);
        for call in calls.iter() {
            assert_eq!(
                ready_of(&call.2["status"])["status"],
                "Unknown",
                "an abandoned node must never have advertised Ready: {call:?}"
            );
        }
    }

    #[tokio::test]
    async fn re_registration_after_node_deletion_publishes_the_current_state() {
        let (_dir, client, api) = fixture().await;
        *api.node.lock().unwrap() =
            Some(json!({"kind": "Node", "metadata": {"name": "n1", "uid": "u1"}, "status": {}}));
        let rt = Arc::new(Rt {
            down: AtomicBool::new(true),
        });
        let node_obj = json!({"metadata": {"name": "n1", "uid": "u1"}});
        let store = MemStore::new(1 << 20, 16);
        util::create(&store, "nodes/n1", node_obj.clone());
        let (_tx, rx) = watch::channel("10.0.0.1".to_string());
        let cadence = Cadence {
            heartbeat: Duration::from_millis(50),
            status_every: 3,
        };
        let task = tokio::spawn({
            let client = client.clone();
            let rt = rt.clone();
            let store = store.clone();
            async move {
                run(
                    &client,
                    &store,
                    "n1",
                    rx,
                    0,
                    rt.as_ref(),
                    node_obj,
                    None,
                    cadence,
                )
                .await
            }
        });
        let first = poll_until(&api, |calls| calls.iter().find(|c| c.0 == "PATCH").cloned())
            .await
            .expect("the first status patch");
        let first_ready = ready_of(&first.2["status"]);
        assert_eq!(first_ready["status"], "False");
        assert_eq!(first_ready["reason"], "KubeletNotReady");

        *api.node.lock().unwrap() = None;
        let re = poll_until(&api, |calls| calls.iter().find(|c| c.0 == "POST").cloned())
            .await
            .expect("re-registration created the node");
        let re_ready = ready_of(&re.2["status"]);
        assert_eq!(re_ready["status"], "False");
        assert_eq!(re_ready["reason"], "KubeletNotReady");
        assert_eq!(
            re_ready["lastTransitionTime"],
            first_ready["lastTransitionTime"]
        );
        for _ in 0..150 {
            if s(&util::get(&store, "nodes/n1").unwrap(), "/metadata/uid") == "u2" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(
            s(&util::get(&store, "nodes/n1").unwrap(), "/metadata/uid"),
            "u2",
            "static mirror owners bind to the local node uid, so the store copy must follow re-registration"
        );

        let post_at = api
            .calls
            .lock()
            .unwrap()
            .iter()
            .position(|c| c.0 == "POST")
            .unwrap();
        let next = poll_until(&api, |calls| {
            calls
                .iter()
                .skip(post_at + 1)
                .find(|c| c.0 == "PATCH")
                .cloned()
        })
        .await
        .expect("the periodic status patch after re-registration");
        let next_ready = ready_of(&next.2["status"]);
        assert_eq!(next_ready["status"], "False");
        assert_eq!(
            next_ready["lastTransitionTime"],
            first_ready["lastTransitionTime"]
        );
        task.abort();
    }

    #[tokio::test]
    async fn a_rejected_not_ready_patch_preserves_the_published_ready_transition() {
        let (_dir, client, api) = fixture().await;
        let node_obj = register(&client, "n1", "10.0.0.1", 0, "krab-fake://t")
            .await
            .unwrap();
        let rt = Arc::new(Rt {
            down: AtomicBool::new(false),
        });
        let (_tx, rx) = watch::channel("10.0.0.1".to_string());
        let cadence = Cadence {
            heartbeat: Duration::from_millis(50),
            status_every: 3,
        };
        let task = tokio::spawn({
            let rt = rt.clone();
            async move {
                run(
                    &client,
                    &MemStore::new(1 << 20, 16),
                    "n1",
                    rx,
                    0,
                    rt.as_ref(),
                    node_obj,
                    None,
                    cadence,
                )
                .await
            }
        });
        let first = poll_until(&api, |calls| {
            calls
                .iter()
                .map(|c| ready_of(&c.2["status"]))
                .find(|ready| ready["status"] == "True")
        })
        .await
        .expect("first Ready patch");
        tokio::time::sleep(Duration::from_secs(1)).await;

        api.reject_not_ready.store(true, Ordering::SeqCst);
        rt.down.store(true, Ordering::SeqCst);
        let (rejected_at, rejected) = poll_until(&api, |calls| {
            calls
                .iter()
                .map(|c| ready_of(&c.2["status"]))
                .enumerate()
                .find(|(_, ready)| ready["status"] == "False")
        })
        .await
        .expect("rejected NotReady patch");
        assert_ne!(rejected["lastTransitionTime"], first["lastTransitionTime"]);

        rt.down.store(false, Ordering::SeqCst);
        let next = poll_until(&api, |calls| {
            calls
                .iter()
                .skip(rejected_at + 1)
                .map(|c| ready_of(&c.2["status"]))
                .find(|ready| ready["status"] == "True")
        })
        .await
        .expect("Ready heartbeat after recovery");
        task.abort();
        assert_eq!(next["lastTransitionTime"], first["lastTransitionTime"]);
    }

    struct Flaky {
        warm: usize,
        recover_at: usize,
        tries: AtomicUsize,
    }

    impl Runtime for Flaky {
        fn name(&self) -> &str {
            "fake"
        }
        async fn list(&self) -> io::Result<Vec<ContainerInfo>> {
            let t = self.tries.fetch_add(1, Ordering::SeqCst) + 1;
            if t > self.warm && t < self.recover_at {
                return Err(io::Error::other("runtime is not answering"));
            }
            Ok(Vec::new())
        }
        async fn inspect(&self, _info: &mut ContainerInfo) -> io::Result<()> {
            Ok(())
        }
        async fn logs(
            &self,
            _info: &ContainerInfo,
            _opts: &LogOpts,
        ) -> io::Result<mpsc::Receiver<bytes::Bytes>> {
            Err(io::Error::other("unsupported"))
        }
    }

    async fn spawn_run(
        client: Arc<Client>,
        rt: Arc<Flaky>,
        api: &Api,
    ) -> tokio::task::JoinHandle<()> {
        *api.node.lock().unwrap() =
            Some(json!({"kind": "Node", "metadata": {"name": "n1", "uid": "u1"}, "status": {}}));
        let node_obj = json!({"metadata": {"name": "n1", "uid": "u1"}});
        let (_tx, rx) = watch::channel("10.0.0.1".to_string());
        let cadence = Cadence {
            heartbeat: Duration::from_millis(50),
            status_every: 3,
        };
        tokio::spawn(async move {
            run(
                &client,
                &MemStore::new(1 << 20, 16),
                "n1",
                rx,
                0,
                rt.as_ref(),
                node_obj,
                None,
                cadence,
            )
            .await
        })
    }

    #[tokio::test]
    async fn a_lagging_sample_keeps_the_node_ready() {
        let (_dir, client, api) = fixture().await;
        let rt = Arc::new(Flaky {
            warm: 1,
            recover_at: 3,
            tries: AtomicUsize::new(0),
        });
        let task = spawn_run(client.clone(), rt.clone(), &api).await;
        poll_until(&api, |calls| {
            (calls.iter().filter(|c| c.0 == "PATCH").count() >= 2).then_some(())
        })
        .await
        .expect("the periodic status patches keep flowing");
        assert!(rt.tries.load(Ordering::SeqCst) >= 3);
        let statuses: Vec<String> = api
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c.0 == "PATCH")
            .map(|c| {
                ready_of(&c.2["status"])["status"]
                    .as_str()
                    .unwrap_or("")
                    .to_string()
            })
            .collect();
        assert!(
            statuses.iter().all(|s| s == "True"),
            "a lagging sample must not not-ready the node: {statuses:?}"
        );
        task.abort();
    }

    #[tokio::test]
    async fn a_dead_runtime_not_readies_the_node_after_the_debounce_window() {
        let (_dir, client, api) = fixture().await;
        let rt = Arc::new(Flaky {
            warm: 1,
            recover_at: 6,
            tries: AtomicUsize::new(0),
        });
        let task = spawn_run(client.clone(), rt.clone(), &api).await;
        let lost = poll_until(&api, |calls| {
            calls
                .iter()
                .enumerate()
                .find(|(_, c)| c.0 == "PATCH" && ready_of(&c.2["status"])["status"] == "False")
                .map(|(i, c)| (i, c.clone()))
        })
        .await
        .expect("the debounced NotReady patch");
        let ready_before: Vec<String> = api
            .calls
            .lock()
            .unwrap()
            .iter()
            .take(lost.0)
            .filter(|c| c.0 == "PATCH")
            .map(|c| {
                ready_of(&c.2["status"])["status"]
                    .as_str()
                    .unwrap_or("")
                    .to_string()
            })
            .collect();
        assert!(
            ready_before.iter().all(|s| s == "True"),
            "no NotReady status may be published before the debounce window: {ready_before:?}"
        );
        assert!(rt.tries.load(Ordering::SeqCst) > READY_LOST_SAMPLES as usize);
        assert_eq!(ready_of(&lost.1.2["status"])["reason"], "KubeletNotReady");
        poll_until(&api, |calls| {
            calls
                .iter()
                .skip(lost.0 + 1)
                .find(|c| c.0 == "PATCH" && ready_of(&c.2["status"])["status"] == "True")
                .cloned()
        })
        .await
        .expect("recovery publishes Ready on the first good sample");
        task.abort();
    }

    #[test]
    fn a_flapping_address_probe_never_flips_the_published_address() {
        let mut a = NodeAddress::new("10.0.0.1".into());
        assert!(!a.sample(Some("10.0.0.9".into())));
        assert!(!a.sample(Some("10.0.0.1".into())));
        assert!(!a.sample(Some("10.0.0.9".into())));
        assert!(!a.sample(None));
        assert!(!a.sample(Some("10.0.0.9".into())));
        assert!(a.sample(Some("10.0.0.9".into())));
        assert_eq!(a.current, "10.0.0.9");
    }

    #[tokio::test]
    async fn a_confirmed_address_change_reaches_the_channel_and_the_local_mirror() {
        let store = MemStore::new(1 << 20, 16);
        util::create(
            &store,
            "nodes/n1",
            json!({
                "kind": "Node",
                "metadata": {"name": "n1", "uid": "u1"},
                "status": {"addresses": [
                    {"type": "InternalIP", "address": "10.0.0.1"},
                    {"type": "Hostname", "address": "n1"}
                ]}
            }),
        );
        let (tx, mut rx) = watch::channel("10.0.0.1".to_string());
        let tracked = store.clone();
        let task = tokio::spawn(async move {
            track_ip(&tracked, "n1", tx, Duration::from_millis(20), || {
                Some("10.0.0.9".to_string())
            })
            .await;
        });
        for _ in 0..250 {
            if rx.borrow_and_update().as_str() == "10.0.0.9" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(rx.borrow().as_str(), "10.0.0.9");
        let obj = util::get(&store, "nodes/n1").unwrap();
        assert_eq!(obj["status"]["addresses"][0]["address"], "10.0.0.9");
        assert_eq!(obj["status"]["addresses"][1]["type"], "Hostname");
        assert_eq!(obj["metadata"]["uid"], "u1");
        task.abort();
    }

    #[tokio::test]
    async fn a_confirmed_address_change_flips_the_addresses_of_the_next_status_patch() {
        let (_dir, client, api) = fixture().await;
        *api.node.lock().unwrap() =
            Some(json!({"kind": "Node", "metadata": {"name": "n1", "uid": "u1"}, "status": {}}));
        let rt = Arc::new(Rt {
            down: AtomicBool::new(false),
        });
        let node_obj = json!({"metadata": {"name": "n1", "uid": "u1"}});
        let (tx, rx) = watch::channel("10.0.0.1".to_string());
        let cadence = Cadence {
            heartbeat: Duration::from_millis(50),
            status_every: 10_000,
        };
        let task = tokio::spawn(async move {
            run(
                &client,
                &MemStore::new(1 << 20, 16),
                "n1",
                rx,
                0,
                rt.as_ref(),
                node_obj,
                None,
                cadence,
            )
            .await
        });
        let boot = poll_until(&api, |calls| {
            calls
                .iter()
                .find(|c| c.0 == "PATCH" && c.2["status"]["addresses"][0]["address"] == "10.0.0.1")
                .cloned()
        })
        .await
        .expect("the first patch carries the boot address");
        assert_eq!(ready_of(&boot.2["status"])["status"], "True");
        tx.send("10.0.0.9".to_string()).unwrap();
        let moved = poll_until(&api, |calls| {
            calls
                .iter()
                .find(|c| c.0 == "PATCH" && c.2["status"]["addresses"][0]["address"] == "10.0.0.9")
                .cloned()
        })
        .await
        .expect("a confirmed address change must reach the next status patch");
        assert_eq!(ready_of(&moved.2["status"])["status"], "True");
        task.abort();
    }
}
