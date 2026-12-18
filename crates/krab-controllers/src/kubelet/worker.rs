use super::probe::{self, Kind};
use super::spec::{
    Ctx, PUBLISHED_PROJECTION, SPEC_HASH, VolSrc, container_oom_score_adj,
    container_spec_with_volume_paths, cpu_shares, default_pull_policy, forbidden_sysctl,
    has_pod_certificate, memory_limit, nano_cpu_limit, prepare_volume_sources, pull_credentials,
    real_dir, spec_hash, uid_ok,
};
use super::{PodGateRequest, RunningRegular, Shared, critical_pod};
use crate::util::{self, name, ns, quantity, s, set_condition, terminating, uid};
use krab_runtime::policy::dns_label;
use krab_runtime::subpath::MEMORY_EMPTY_DIR;
use krab_runtime::{
    ContainerInfo, ContainerResourceUpdate, ContainerSpec, ImageVolumePull, LogOpts, MemoryLimit,
    RestartPolicy, Runtime, STARTUP_RESOURCES_LABEL as STARTUP_RESOURCES, is_managed,
    native_container_name,
};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Notify;
use tokio::time::Instant;

const MAX_BACKOFF: u64 = 300;
const BACKOFF_DECAY: u64 = 600;
const HOOK_TIMEOUT: u64 = 30;
const GATE_TIMEOUT: Duration = Duration::from_secs(15);
const VOLUME_SYNC: u64 = 15;
const SERVICE_ENV_WAIT: u64 = 60;
const RESIZABLE_LIMITS: [&str; 2] = ["cpu", "memory"];
const RESIZE_RETRY_AFTER: Duration = Duration::from_secs(10);

fn startup_resources(container: &Value, spec: &ContainerSpec) -> Value {
    let request = &container["resources"]["requests"];
    let cpu_request = request["cpu"]
        .as_str()
        .and_then(quantity)
        .or_else(|| request["cpu"].as_f64())
        .is_some_and(|cpu| cpu.is_finite() && cpu >= 0.0);
    let memory_request = request["memory"]
        .as_str()
        .and_then(quantity)
        .or_else(|| request["memory"].as_f64())
        .is_some_and(|bytes| bytes.is_finite() && bytes >= 0.0);
    let limit = &container["resources"]["limits"];
    // Upstream publishes the spec's resources verbatim and actuates only cpu
    // and memory, so the snapshot carries every requested resource and gates
    // just the cgroup-actuated cpu and memory entries on their parsed values.
    let mut requests: Map<_, _> = request
        .as_object()
        .map(|requests| {
            requests
                .iter()
                .filter(|(name, _)| !RESIZABLE_LIMITS.contains(&name.as_str()))
                .map(|(name, value)| (name.clone(), value.clone()))
                .collect()
        })
        .unwrap_or_default();
    for (key, value, applies) in [
        ("cpu", &request["cpu"], cpu_request),
        ("memory", &request["memory"], memory_request),
    ] {
        if applies {
            requests.insert(key.to_string(), value.clone());
        }
    }
    let mut limits: Map<_, _> = limit
        .as_object()
        .map(|limits| {
            limits
                .iter()
                .filter(|(name, _)| !RESIZABLE_LIMITS.contains(&name.as_str()))
                .map(|(name, value)| (name.clone(), value.clone()))
                .collect()
        })
        .unwrap_or_default();
    for (key, applies) in [
        ("cpu", spec.nano_cpus.is_some_and(|v| v >= 0)),
        ("memory", spec.memory_bytes.is_some_and(|v| v >= 0)),
    ] {
        if applies {
            limits.insert(key.to_string(), limit[key].clone());
        }
    }
    let mut resources = Map::new();
    if !requests.is_empty() {
        resources.insert("requests".into(), Value::Object(requests));
    }
    if !limits.is_empty() {
        resources.insert("limits".into(), Value::Object(limits));
    }
    Value::Object(resources)
}

fn with_requests(container: &Value, requests: &Value) -> Value {
    let mut container = container.clone();
    if requests.is_null() {
        if let Some(resources) = container["resources"].as_object_mut() {
            resources.remove("requests");
            if resources.is_empty() {
                container
                    .as_object_mut()
                    .expect("container object")
                    .remove("resources");
            }
        } else if let Some(container) = container.as_object_mut() {
            container.remove("resources");
        }
    } else {
        container["resources"]["requests"] = requests.clone();
    }
    container
}

fn configured_cpu_quota(container: &Value) -> Option<i64> {
    nano_cpu_limit(container)
        .filter(|&nanos| nanos > 0)
        .map(krab_runtime::cgroup::cpu_quota)
}

fn configured_memory_limit(container: &Value) -> Option<u64> {
    memory_limit(container)
        .filter(|&bytes| bytes > 0)
        .map(|bytes| bytes as u64)
}

fn set_limit(resources: &mut Map<String, Value>, name: &str, limit: &Value) -> Option<()> {
    if !limit.is_null() {
        let limits = resources.entry("limits").or_insert_with(|| json!({}));
        if limits.is_null() {
            *limits = json!({});
        }
        limits.as_object_mut()?.insert(name.into(), limit.clone());
    } else if let Some(limits) = resources.get_mut("limits").and_then(Value::as_object_mut) {
        limits.remove(name);
        if limits.is_empty() {
            resources.remove("limits");
        }
    }
    Some(())
}

fn with_resize_values(container: &Value, requests: &Value, limits: &Value) -> Option<Value> {
    let mut container = with_requests(container, requests);
    for name in RESIZABLE_LIMITS {
        if container["resources"]["limits"][name] != limits[name] {
            let definition = container.as_object_mut()?;
            let resources = definition.entry("resources").or_insert_with(|| json!({}));
            let resources = resources.as_object_mut()?;
            set_limit(resources, name, &limits[name])?;
            if resources.is_empty() {
                definition.remove("resources");
            }
        }
    }
    Some(container)
}

fn non_compute_requests(requests: &Value) -> Map<String, Value> {
    requests
        .as_object()
        .map(|requests| {
            requests
                .iter()
                .filter(|(name, _)| !RESIZABLE_LIMITS.contains(&name.as_str()))
                .map(|(name, value)| (name.clone(), value.clone()))
                .collect()
        })
        .unwrap_or_default()
}

fn can_resize_in_place(current: &Value, desired: &Value) -> bool {
    let old = &current["resources"]["requests"];
    let new = &desired["resources"]["requests"];
    let old_limits = &current["resources"]["limits"];
    let new_limits = &desired["resources"]["limits"];
    let supported = |requests: &Value| {
        requests.is_null()
            || requests.as_object().is_some_and(|requests| {
                requests.iter().all(|(name, value)| {
                    !matches!(name.as_str(), "cpu" | "memory")
                        || value
                            .as_str()
                            .and_then(quantity)
                            .or_else(|| value.as_f64())
                            .is_some_and(|n| n.is_finite() && n >= 0.0)
                })
            })
    };
    (old != new || old_limits != new_limits)
        && [current, desired]
            .iter()
            .all(|c| c["resources"].is_null() || c["resources"].is_object())
        && supported(old)
        && supported(new)
        && non_compute_requests(old) == non_compute_requests(new)
        && (old_limits["cpu"] == new_limits["cpu"]
            || (old_limits["cpu"].is_null() || configured_cpu_quota(current).is_some())
                && configured_cpu_quota(desired).is_some())
        && (old_limits["memory"] == new_limits["memory"]
            || (new_limits["memory"].is_null() && configured_memory_limit(current).is_some())
            || (configured_memory_limit(desired).is_some()
                && (old_limits["memory"].is_null() || configured_memory_limit(current).is_some())))
        && with_resize_values(current, &Value::Null, new_limits)
            .is_some_and(|definition| definition == with_requests(desired, &Value::Null))
        && !desired["resizePolicy"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|policy| {
                let resource = s(policy, "/resourceName");
                s(policy, "/restartPolicy") == "RestartContainer"
                    && (old[resource] != new[resource]
                        || old_limits[resource] != new_limits[resource])
            })
}

fn applied_before_resize(info: &ContainerInfo, desired: &Value) -> Option<Value> {
    let hash = info.labels.get(SPEC_HASH)?;
    let snapshot: Value = serde_json::from_str(info.labels.get(STARTUP_RESOURCES)?).ok()?;
    let mut previous = with_resize_values(desired, &snapshot["requests"], &snapshot["limits"])?;
    if !can_resize_in_place(&previous, desired) {
        return None;
    }
    if spec_hash(&previous) != *hash && previous.get("resources").is_none() {
        previous["resources"] = json!({});
    }
    (spec_hash(&previous) == *hash).then_some(previous)
}

fn pod_ips(primary: &str, ipv6: &str) -> Vec<Value> {
    let mut ips = vec![json!({"ip": primary})];
    if !ipv6.is_empty() {
        ips.push(json!({"ip": ipv6}));
    }
    ips
}

fn canonical_ip(text: &str) -> Option<std::net::IpAddr> {
    let ip = text.parse::<std::net::IpAddr>().ok()?;
    Some(match ip {
        std::net::IpAddr::V6(v6) => v6
            .to_ipv4_mapped()
            .map_or(std::net::IpAddr::V6(v6), std::net::IpAddr::V4),
        ip => ip,
    })
}

fn service_env_wait(
    first: &mut Option<Instant>,
    links_enabled: bool,
    kubernetes_service_seen: bool,
    now: Instant,
) -> bool {
    if !links_enabled || kubernetes_service_seen {
        *first = None;
        return false;
    }
    let start = *first.get_or_insert(now);
    now.duration_since(start) < Duration::from_secs(SERVICE_ENV_WAIT)
}

#[derive(Clone, Copy, PartialEq)]
enum Role {
    Init,
    Main,
    Ephemeral,
}

enum ResizeFailure {
    Verification(String),
    Update(String),
    Realign(String),
}

struct ResizeRetry {
    target: Option<String>,
    attempted_at: Instant,
    failure: ResizeFailure,
}

struct CState {
    spec: Value,
    id: Option<String>,
    info: Option<ContainerInfo>,
    startup_resources_verified: bool,
    docker_restarts: u64,
    restarts: u64,
    started_at: Instant,
    started: bool,
    ready: bool,
    ok: u32,
    fails: [u32; 3],
    next_probe: [Option<Instant>; 3],
    backoff: u32,
    last_backoff: Option<Instant>,
    next_start: Option<Instant>,
    waiting: Option<(String, String)>,
    resize_retry: Option<Box<ResizeRetry>>,
    done: bool,
    sidecar: bool,
    gate_passed: bool,
    last_term: Option<Value>,
    term_file: Option<PathBuf>,
    log_message: Option<String>,
}

impl CState {
    fn new(spec: &Value) -> Self {
        Self {
            spec: spec.clone(),
            id: None,
            info: None,
            startup_resources_verified: false,
            docker_restarts: 0,
            restarts: 0,
            started_at: Instant::now(),
            started: false,
            ready: false,
            ok: 0,
            fails: [0; 3],
            next_probe: [None; 3],
            backoff: 0,
            last_backoff: None,
            next_start: None,
            waiting: None,
            resize_retry: None,
            done: false,
            sidecar: s(spec, "/restartPolicy") == "Always",
            gate_passed: false,
            last_term: None,
            term_file: None,
            log_message: None,
        }
    }

    fn name(&self) -> &str {
        s(&self.spec, "/name")
    }

    fn state(&self) -> &str {
        self.info.as_ref().map(|i| i.state.as_str()).unwrap_or("")
    }

    fn has_started(&self) -> bool {
        self.state() == "running" && (self.started || !self.spec[Kind::Startup.field()].is_object())
    }

    fn has_ever_started(&self) -> bool {
        self.restarts + self.docker_restarts > 0
            || matches!(self.state(), "running" | "exited" | "dead")
    }

    fn is_ready(&self) -> bool {
        self.has_started() && (self.ready || !self.spec[Kind::Readiness.field()].is_object())
    }

    fn reset_probes(&mut self) {
        self.started_at = Instant::now();
        self.started = false;
        self.ready = false;
        self.ok = 0;
        self.fails = [0; 3];
        self.next_probe = [None; 3];
    }

    fn schedule_backoff(&mut self) -> Duration {
        let now = Instant::now();
        if self
            .last_backoff
            .is_some_and(|t| now.duration_since(t) > Duration::from_secs(BACKOFF_DECAY))
        {
            self.backoff = 0;
        }
        let d = Duration::from_secs((10u64 << self.backoff.min(5)).min(MAX_BACKOFF));
        self.last_backoff = Some(now);
        self.next_start = Some(now + d);
        self.backoff += 1;
        d
    }

    fn gate_open(&self) -> bool {
        self.next_start.is_none_or(|t| Instant::now() >= t)
    }

    fn terminated(&self, scheme: &str) -> Option<Value> {
        let i = self.info.as_ref()?;
        let mut t = json!({
            "exitCode": i.exit_code,
            "reason": if i.oom_killed { "OOMKilled" } else if i.exit_code == 0 { "Completed" } else { "Error" },
            "startedAt": real_time(&i.started_at),
            "finishedAt": real_time(&i.finished_at),
            "containerID": format!("{scheme}://{}", i.id)
        });
        if let Some(m) = self
            .term_file
            .as_deref()
            .and_then(read_term_message)
            .or_else(|| self.log_message.clone())
        {
            t["message"] = json!(m);
        }
        Some(json!({"terminated": t}))
    }
}

const TERM_MESSAGE_MAX: u64 = 4096;
const LOG_MESSAGE_MAX: usize = 2048;

async fn tail_logs<R: Runtime>(rt: &R, info: &ContainerInfo) -> Option<String> {
    let opts = LogOpts {
        tail: Some(80),
        ..Default::default()
    };
    let mut rx = rt.logs(info, &opts).await.ok()?;
    let mut buf = Vec::new();
    while let Some(b) = rx.recv().await {
        buf.extend_from_slice(&b);
    }
    let from = buf.len().saturating_sub(LOG_MESSAGE_MAX);
    let m = String::from_utf8_lossy(&buf[from..]).into_owned();
    (!m.is_empty()).then_some(m)
}

fn read_term_message(p: &Path) -> Option<String> {
    use std::io::Read;
    let mut buf = Vec::new();
    std::fs::File::open(p)
        .ok()?
        .take(TERM_MESSAGE_MAX)
        .read_to_end(&mut buf)
        .ok()?;
    let m = String::from_utf8_lossy(&buf).into_owned();
    (!m.is_empty()).then_some(m)
}

fn prepare_term_file(f: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    if let Some(d) = f.parent() {
        std::fs::create_dir_all(d)?;
    }
    std::fs::write(f, b"")?;
    std::fs::set_permissions(f, std::fs::Permissions::from_mode(0o666))
}

fn term_path(root: &Path, uid: &str, cname: &str) -> Option<PathBuf> {
    if !dns_label(cname) {
        return None;
    }
    Some(root.join(uid).join("termlog").join(cname))
}

fn seed_ephemeral(pod: &Value, c: &mut CState) {
    let Some(prev) = pod["status"]["ephemeralContainerStatuses"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|x| x["name"] == c.name())
    else {
        return;
    };
    if prev["state"]["terminated"].is_object() {
        c.last_term = Some(prev["state"].clone());
        c.done = true;
        c.started = true;
    } else if prev["state"]["running"].is_object() {
        c.started = true;
    }
}

fn real_time(s: &str) -> Value {
    if s.is_empty() || s.starts_with("0001-") {
        Value::Null
    } else {
        json!(
            s.split('.')
                .next()
                .map(|x| format!("{}Z", x.trim_end_matches('Z')))
                .unwrap_or_default()
        )
    }
}

pub struct Worker<R> {
    sh: Arc<Shared<R>>,
    key: String,
    uid: String,
    pod: Value,
    init: Vec<CState>,
    main: Vec<CState>,
    ephemeral: Vec<CState>,
    vols: Option<HashMap<String, VolSrc>>,
    pod_certificates: Option<Box<dyn super::PodCertificateMounter>>,
    shared_tmpfs: bool,
    aliases: Option<Vec<String>>,
    adopted: bool,
    terminal: bool,
    init_failed: bool,
    vols_synced: Instant,
    svc_hold: Option<Instant>,
    running_guard: Option<RunningRegular>,
    cid_scheme: String,
}

impl<R: Runtime> Worker<R> {
    fn slot_list(pod: &Value, field: &str, volume_root: &Path, uid: &str) -> Vec<CState> {
        let mut v: Vec<CState> = pod["spec"][field]
            .as_array()
            .into_iter()
            .flatten()
            .map(CState::new)
            .collect();
        for c in &mut v {
            c.term_file = term_path(volume_root, uid, c.name());
        }
        v
    }

    pub fn new(sh: Arc<Shared<R>>, key: String, pod: Value) -> Self {
        let uid = uid(&pod).to_string();
        let init = Self::slot_list(&pod, "initContainers", &sh.cfg.volume_root, &uid);
        let main = Self::slot_list(&pod, "containers", &sh.cfg.volume_root, &uid);
        let mut ephemeral = Self::slot_list(&pod, "ephemeralContainers", &sh.cfg.volume_root, &uid);
        for c in &mut ephemeral {
            seed_ephemeral(&pod, c);
        }
        let terminal = matches!(s(&pod, "/status/phase"), "Succeeded" | "Failed");
        let cid_scheme = sh.rt.name().to_string();
        Self {
            init,
            main,
            ephemeral,
            uid,
            shared_tmpfs: cid_scheme == "native",
            sh,
            key,
            pod,
            vols: None,
            pod_certificates: None,
            aliases: None,
            adopted: false,
            terminal,
            init_failed: false,
            vols_synced: Instant::now(),
            svc_hold: None,
            running_guard: None,
            cid_scheme,
        }
    }

    pub async fn run(mut self, notify: Arc<Notify>) {
        loop {
            match util::get(&self.sh.store, &self.key).filter(|p| uid(p) == self.uid) {
                None => {
                    self.teardown(false).await;
                    self.net_forget().await;
                    return;
                }
                Some(p) if terminating(&p) => {
                    self.pod = p;
                    self.teardown(true).await;
                    self.net_forget().await;
                    return;
                }
                Some(p) => {
                    if self.terminal && s(&p, "/status/phase").is_empty() {
                        self = Self::new(self.sh.clone(), self.key.clone(), p);
                    } else {
                        self.pod = p;
                    }
                    self.track_running();
                    if !self.terminal && !self.sh.cfg.accepts_pods() {
                        let started = self
                            .main
                            .iter()
                            .chain(self.init.iter())
                            .any(|c| c.id.is_some());
                        if started
                            && (!critical_pod(&self.pod)
                                || self
                                    .sh
                                    .cfg
                                    .shutdown
                                    .as_ref()
                                    .is_none_or(|s| s.regular_phase_over()))
                        {
                            self.shutdown_stop().await;
                            self.net_forget().await;
                            return;
                        }
                    } else {
                        self.sync().await;
                    }
                }
            }
            let wake = self.sh.cfg.shutdown.as_ref().map(|s| s.wake.clone());
            tokio::select! {
                _ = notify.notified() => {}
                _ = async {
                    match &wake {
                        Some(w) => w.notified().await,
                        None => std::future::pending::<()>().await,
                    }
                } => {}
                _ = tokio::time::sleep(self.sh.cfg.sync_period) => {}
            }
        }
    }

    async fn net_forget(&self) {
        self.sh
            .rt
            .net_forget(self.key.trim_start_matches("pods/"), &self.uid)
            .await;
    }

    fn event(&self, reason: &str, msg: &str, warn: bool) {
        self.sh
            .rec
            .event(&self.sh.store, &self.pod, reason, msg, warn);
    }

    fn policy(&self) -> &str {
        match s(&self.pod, "/spec/restartPolicy") {
            "" => "Always",
            p => p,
        }
    }

    fn pod_ip(&self) -> String {
        self.main
            .first()
            .and_then(|c| c.info.as_ref())
            .map(|i| i.ip.clone())
            .unwrap_or_default()
    }

    fn pod_ip6(&self) -> String {
        self.main
            .first()
            .and_then(|c| c.info.as_ref())
            .map(|i| i.ip6.clone())
            .unwrap_or_default()
    }

    fn host_ips(&self) -> Vec<String> {
        let Some(addrs) = util::get(&self.sh.store, &format!("nodes/{}", self.sh.cfg.node_name))
            .and_then(|n| n["status"]["addresses"].as_array().cloned())
        else {
            return Vec::new();
        };
        let mut all = Vec::new();
        for want in ["InternalIP", "ExternalIP"] {
            for a in &addrs {
                if a["type"] != want {
                    continue;
                }
                let Some(ip) = canonical_ip(a["address"].as_str().unwrap_or_default()) else {
                    continue;
                };
                all.push(ip);
            }
        }
        let Some(primary) = all.first().copied() else {
            return Vec::new();
        };
        let mut out = vec![primary.to_string()];
        if let Some(ip) = all[1..]
            .iter()
            .find(|ip| ip.is_ipv6() != primary.is_ipv6())
            .copied()
        {
            out.push(ip.to_string());
        }
        out
    }

    fn host_ip(&self) -> String {
        self.host_ips().into_iter().next().unwrap_or_default()
    }

    fn desired_aliases(&self) -> Vec<String> {
        if !self.sh.cfg.service_aliases {
            return Vec::new();
        }
        let namespace = ns(&self.pod);
        let mut out = Vec::new();
        for (_, ep) in util::list(&self.sh.store, &format!("endpoints/{namespace}/")) {
            let hit = ep["subsets"].as_array().into_iter().flatten().any(|sub| {
                sub["addresses"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|a| s(a, "/targetRef/uid") == self.uid)
            });
            if hit {
                out.push(name(&ep).to_string());
                out.push(format!(
                    "{}.{namespace}.svc.{}",
                    name(&ep),
                    self.sh.cfg.cluster_domain
                ));
            }
        }
        out.sort();
        out
    }

    fn slot(&mut self, role: Role, i: usize) -> &mut CState {
        match role {
            Role::Init => &mut self.init[i],
            Role::Main => &mut self.main[i],
            Role::Ephemeral => &mut self.ephemeral[i],
        }
    }

    fn prev_restarts(&self, role: Role, cname: &str) -> u64 {
        let f = match role {
            Role::Init => "initContainerStatuses",
            Role::Main => "containerStatuses",
            Role::Ephemeral => "ephemeralContainerStatuses",
        };
        self.pod["status"][f]
            .as_array()
            .into_iter()
            .flatten()
            .find(|x| x["name"] == cname)
            .and_then(|x| x["restartCount"].as_u64())
            .unwrap_or(0)
    }

    async fn adopt(&mut self) -> bool {
        let Ok(list) = self.sh.rt.list().await else {
            return false;
        };
        if self.shared_tmpfs
            && list
                .iter()
                .any(|c| is_managed(c) && c.labels.get("krab.io/uid") == Some(&self.uid))
            && !self
                .sh
                .cfg
                .volume_root
                .join(&self.uid)
                .join(MEMORY_EMPTY_DIR)
                .is_dir()
        {
            self.shared_tmpfs = false;
        }
        let mut ok = true;
        for mut c in list.into_iter().filter(is_managed) {
            if c.labels.get("krab.io/uid") != Some(&self.uid) {
                continue;
            }
            let cname = c
                .labels
                .get("krab.io/container")
                .cloned()
                .unwrap_or_default();
            let role = if c.labels.contains_key("krab.io/ephemeral") {
                Role::Ephemeral
            } else if c.labels.contains_key("krab.io/init") {
                Role::Init
            } else {
                Role::Main
            };
            let prev = self.prev_restarts(role, &cname);
            let slots: &[CState] = match role {
                Role::Init => &self.init,
                Role::Main => &self.main,
                Role::Ephemeral => &self.ephemeral,
            };
            let Some(i) = slots.iter().position(|x| x.name() == cname) else {
                if role == Role::Ephemeral {
                    continue;
                }
                let id = c.id.clone();
                self.event(
                    "Killing",
                    &format!("Container {cname} is no longer part of the Pod, will be removed"),
                    false,
                );
                let rt = self.sh.rt.clone();
                let _ = rt.stop(&id, 10).await;
                if let Err(e) = rt.remove(&id, true).await {
                    self.event(
                        "FailedKillPod",
                        &format!("error killing container {cname}: {e}"),
                        true,
                    );
                    ok = false;
                }
                continue;
            };
            let previous =
                if role == Role::Main && self.cid_scheme == "native" && c.state == "running" {
                    applied_before_resize(&c, &slots[i].spec)
                } else {
                    None
                };
            if role != Role::Ephemeral
                && previous.is_none()
                && c.labels
                    .get(SPEC_HASH)
                    .is_some_and(|h| *h != spec_hash(&slots[i].spec))
            {
                let id = c.id.clone();
                self.event(
                    "Killing",
                    &format!("Container {cname} definition changed, will be restarted"),
                    false,
                );
                let rt = self.sh.rt.clone();
                let _ = rt.stop(&id, 10).await;
                if let Err(e) = rt.remove(&id, true).await {
                    self.event(
                        "FailedKillPod",
                        &format!("error killing container {cname}: {e}"),
                        true,
                    );
                    ok = false;
                    continue;
                }
                if matches!(
                    c.state.as_str(),
                    "running" | "exited" | "dead" | "restarting"
                ) {
                    self.slot(role, i).restarts = prev + 1;
                } else {
                    self.slot(role, i).restarts = prev;
                }
                continue;
            }
            if let Err(e) = self.sh.rt.disable_auto_restart(&mut c).await {
                self.event(
                    "FailedAdoptContainer",
                    &format!("cannot take restart ownership of container {cname}: {e}"),
                    true,
                );
                ok = false;
                continue;
            }
            let verified = role != Role::Ephemeral
                && c.labels.contains_key(STARTUP_RESOURCES)
                && self.sh.rt.startup_resources_verified(&c);
            let slot = self.slot(role, i);
            if let Some(previous) = previous {
                slot.spec = previous;
            }
            slot.startup_resources_verified = verified;
            slot.restarts = prev.saturating_sub(c.restart_count);
            slot.docker_restarts = c.restart_count;
            slot.id = Some(c.id.clone());
            if role == Role::Ephemeral && matches!(c.state.as_str(), "running" | "exited" | "dead")
            {
                slot.started = true;
            }
            if role == Role::Init && slot.sidecar && matches!(c.state.as_str(), "running") {
                slot.done = true;
                if slot.spec[Kind::Startup.field()].is_object() {
                    // After an agent restart the startup probe must succeed again
                    // before the sidecar counts as started and gates the app
                    // containers, like the kubelet waiting for a fresh result.
                    slot.started = false;
                    slot.gate_passed = false;
                } else {
                    slot.started = true;
                    slot.gate_passed = true;
                }
            }
            if c.state == "running"
                && let Some(secs) = util::parse_rfc3339(&c.started_at)
                && secs > 0
            {
                // initialDelay runs from the container's own start, not from
                // this agent's restart: an adopted container has already sat
                // through the delay it spent running.
                let elapsed = util::now_secs().saturating_sub(secs).max(0);
                slot.started_at = Instant::now()
                    .checked_sub(Duration::from_secs(elapsed as u64))
                    .unwrap_or_else(Instant::now);
            }
            slot.info = Some(c);
        }
        ok
    }

    async fn deadline_exceeded(&mut self) -> bool {
        let Some(limit) = self.pod["spec"]["activeDeadlineSeconds"].as_i64() else {
            return false;
        };
        let started = util::parse_rfc3339(s(&self.pod, "/status/startTime"));
        if started.is_none_or(|t| util::now_secs() - t <= limit) {
            return false;
        }
        let msg = "Pod was active on the node longer than the specified deadline";
        self.fail_pod("DeadlineExceeded", msg).await;
        true
    }

    async fn forbidden(&mut self) -> bool {
        let Some(name) = forbidden_sysctl(&self.pod) else {
            return false;
        };
        let msg = format!("forbidden sysctl: {name:?} is not in the safe list of this node");
        self.fail_pod("SysctlForbidden", &msg).await;
        true
    }

    async fn rejected_host_port(&mut self, err: String) {
        let msg = format!("Pod was rejected: {err}");
        self.fail_pod("UnexpectedAdmissionError", &msg).await;
    }

    fn slot_of(&self, cname: &str) -> Option<(Role, usize)> {
        self.main
            .iter()
            .position(|c| c.name() == cname)
            .map(|i| (Role::Main, i))
            .or_else(|| {
                self.init
                    .iter()
                    .position(|c| c.name() == cname)
                    .map(|i| (Role::Init, i))
            })
            .or_else(|| {
                self.ephemeral
                    .iter()
                    .position(|c| c.name() == cname)
                    .map(|i| (Role::Ephemeral, i))
            })
    }

    fn prestop_hook(&mut self, cname: &str) -> Option<(Role, usize)> {
        let (role, idx) = self.slot_of(cname)?;
        let c = self.slot(role, idx);
        (c.state() == "running" && c.spec["lifecycle"]["preStop"].is_object())
            .then_some((role, idx))
    }

    fn terminations(&self) -> Vec<(String, Value)> {
        self.main
            .iter()
            .chain(self.init.iter())
            .chain(self.ephemeral.iter())
            .filter_map(|c| Some((c.name().to_string(), c.last_term.clone()?)))
            .collect()
    }

    fn patch_terminated(p: &mut Value, terms: &[(String, Value)]) {
        for field in [
            "containerStatuses",
            "initContainerStatuses",
            "ephemeralContainerStatuses",
        ] {
            let Some(list) = p["status"][field].as_array_mut() else {
                continue;
            };
            for cs in list.iter_mut() {
                let name = cs["name"].as_str().unwrap_or_default();
                let Some((_, term)) = terms.iter().find(|(n, _)| n == name) else {
                    continue;
                };
                cs["state"] = term.clone();
                cs["ready"] = json!(false);
                cs["started"] = json!(false);
            }
        }
    }

    async fn kill_recorded(&mut self, grace: u64) {
        let rt = self.sh.rt.clone();
        let scheme = self.cid_scheme.clone();
        let mut ids: Vec<(String, String)> = self
            .main
            .iter()
            .chain(self.init.iter().rev())
            .chain(self.ephemeral.iter())
            .filter_map(|c| Some((c.id.clone()?, c.name().to_string())))
            .collect();
        if let Ok(list) = rt.list().await {
            for c in list.into_iter().filter(is_managed) {
                if c.labels.get("krab.io/uid") == Some(&self.uid)
                    && !ids.iter().any(|(id, _)| *id == c.id)
                {
                    let n = c
                        .labels
                        .get("krab.io/container")
                        .cloned()
                        .unwrap_or_default();
                    ids.push((c.id, n));
                }
            }
        }
        for (id, cname) in ids {
            self.event("Killing", &format!("Stopping container {cname}"), false);
            let _ = rt.stop(&id, grace).await;
            if let Some((role, i)) = self.slot_of(&cname) {
                self.refresh(role, i).await;
                let c = self.slot(role, i);
                c.last_term = c.terminated(&scheme);
            }
            let _ = rt.remove(&id, true).await;
        }
    }

    async fn remove_volumes(&mut self) {
        let rt = self.sh.rt.clone();
        for v in self.vols.take().unwrap_or_default().into_values() {
            if let VolSrc::Named(n) = v {
                let _ = rt.remove_volume(&n).await;
            }
        }
        self.pod_certificates = None;
        super::remove_volume_dir(self.sh.cfg.volume_root.join(&self.uid)).await;
    }

    // A pod this node rejects or kills must not keep the status it had while
    // it was Ready: kubelet regenerates conditions and container states for
    // every container it stops, so a Ready=True with running containers never
    // outlives the containers themselves.
    async fn fail_pod(&mut self, reason: &str, msg: &str) {
        self.event(reason, msg, true);
        let grace = self.pod["spec"]["terminationGracePeriodSeconds"]
            .as_u64()
            .unwrap_or(30);
        self.kill_recorded(grace).await;
        self.remove_volumes().await;
        let uid = self.uid.clone();
        let hash = super::static_pods::static_hash(&self.pod).to_string();
        let terms = self.terminations();
        util::update(&self.sh.store, &self.key, |p| {
            if util::uid(p) != uid {
                return false;
            }
            if super::static_pods::static_hash(p) != hash {
                p.as_object_mut().unwrap().remove("status");
                return true;
            }
            p["status"]["phase"] = json!("Failed");
            p["status"]["reason"] = json!(reason);
            p["status"]["message"] = json!(msg);
            set_condition(p, "Ready", false, reason, msg);
            set_condition(p, "ContainersReady", false, reason, msg);
            Self::patch_terminated(p, &terms);
            true
        });
        self.terminal = true;
    }

    async fn evicted(&mut self) -> bool {
        let msg = s(&self.pod, "/metadata/annotations/krab.io~1evict").to_string();
        if msg.is_empty() {
            return false;
        }
        self.fail_pod("Evicted", &msg).await;
        true
    }

    async fn claim_mounts(&self) -> Result<HashMap<String, VolSrc>, String> {
        let sh = &self.sh;
        #[cfg(all(feature = "csi", target_os = "linux"))]
        if let Some(csi) = &sh.cfg.csi {
            let mut out = HashMap::new();
            for volume in self.pod["spec"]["volumes"].as_array().into_iter().flatten() {
                let source = &volume["persistentVolumeClaim"];
                if !source.is_object() {
                    continue;
                }
                let name = s(volume, "/name");
                let mount = csi
                    .mount(&self.pod, source)
                    .await
                    .map_err(|error| format!("volume {name}: {error}"))?;
                out.insert(name.to_string(), mount);
            }
            return Ok(out);
        }
        if !sh.cfg.local_persistent_volumes
            && let Some(volume) = self.pod["spec"]["volumes"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|v| v["persistentVolumeClaim"].is_object())
        {
            return Err(format!(
                "volume {}: persistentVolumeClaim volumes are not supported by krab agent",
                s(volume, "/name")
            ));
        }
        Ok(HashMap::new())
    }

    async fn mount_certificates(
        &mut self,
        refreshing: bool,
    ) -> Result<HashMap<String, VolSrc>, String> {
        let mut mounted = HashMap::new();
        let Some(factory) = self.sh.cfg.pod_certificates.as_ref() else {
            return Ok(mounted);
        };
        for volume in self.pod["spec"]["volumes"].as_array().into_iter().flatten() {
            if !has_pod_certificate(volume) {
                continue;
            }
            let name = s(volume, "/name");
            let result = self
                .pod_certificates
                .get_or_insert_with(|| factory())
                .mount(&self.pod, volume)
                .await;
            match result {
                Ok(mount) => {
                    mounted.insert(name.to_string(), mount);
                }
                Err(error) if refreshing => {
                    if let Some(VolSrc::ReadOnly(path)) =
                        self.vols.as_ref().and_then(|v| v.get(name))
                    {
                        mounted.insert(name.to_string(), VolSrc::ReadOnly(path.clone()));
                    }
                    self.event(
                        "FailedMount",
                        &format!("MountVolume.SetUp failed: volume {name}: {error}"),
                        true,
                    );
                }
                Err(error) => return Err(format!("volume {name}: {error}")),
            }
        }
        Ok(mounted)
    }

    async fn prepare_volumes(
        &mut self,
        refreshing: bool,
    ) -> Result<HashMap<String, VolSrc>, String> {
        let mut mounted = if refreshing {
            self.mount_certificates(true).await?
        } else {
            HashMap::new()
        };
        mounted.extend(self.claim_mounts().await?);
        if !refreshing {
            mounted.extend(self.mount_certificates(false).await?);
        }
        let sh = &self.sh;
        if self.shared_tmpfs
            && krab_runtime::subpath::systemd_empty_dir()
            && self.pod["spec"]["volumes"]
                .as_array()
                .is_some_and(|volumes| volumes.iter().any(|v| s(v, "/emptyDir/medium") == "Memory"))
        {
            let sh = sh.clone();
            let pod = self.pod.clone();
            return tokio::task::spawn_blocking(move || {
                prepare_volume_sources(
                    &sh.store,
                    &pod,
                    &sh.cfg.volume_root,
                    &sh.cfg.allow_host_paths,
                    true,
                    mounted,
                )
            })
            .await
            .map_err(|e| e.to_string())?;
        }
        prepare_volume_sources(
            &sh.store,
            &self.pod,
            &sh.cfg.volume_root,
            &sh.cfg.allow_host_paths,
            self.shared_tmpfs,
            mounted,
        )
    }

    async fn mount_container_images(&mut self, container: &Value) -> Result<(), String> {
        let Some(vols) = self.vols.as_ref() else {
            return Ok(());
        };
        let mut mounted = HashMap::new();
        for mount in container["volumeMounts"].as_array().into_iter().flatten() {
            let name = s(mount, "/name");
            if !matches!(
                vols.get(name),
                Some(VolSrc::Image(_) | VolSrc::ImagePending)
            ) || mounted.contains_key(name)
            {
                continue;
            }
            let volume = self.pod["spec"]["volumes"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|volume| s(volume, "/name") == name && volume["image"].is_object())
                .ok_or_else(|| format!("volume {name}: image source is missing"))?;
            let image = self
                .image_volume(volume)
                .await
                .map_err(|error| format!("volume {name}: {error}"))?;
            mounted.insert(name.to_string(), image);
        }
        if let Some(volumes) = self.vols.as_mut() {
            volumes.extend(mounted);
        }
        Ok(())
    }

    async fn image_volume(&self, volume: &Value) -> Result<VolSrc, String> {
        if self.cid_scheme != "native" || !cfg!(target_os = "linux") {
            return Err("image volumes require the native Linux runtime".into());
        }
        let volume_name = s(volume, "/name");
        if !uid_ok(&self.uid) || !dns_label(volume_name) {
            return Err("invalid pod UID or image volume name".into());
        }
        let image = s(volume, "/image/reference");
        if image.is_empty() {
            return Err("image volume reference is empty".into());
        }
        let policy = match s(volume, "/image/pullPolicy") {
            "" => default_pull_policy(image),
            policy => policy,
        };
        let policy = match policy {
            "Always" => ImageVolumePull::Always,
            "IfNotPresent" => ImageVolumePull::IfNotPresent,
            "Never" => ImageVolumePull::Never,
            _ => return Err(format!("invalid image volume pull policy {policy:?}")),
        };
        let pod = self.sh.cfg.volume_root.join(&self.uid);
        real_dir(&pod)?;
        let images = pod.join(".image-volumes");
        real_dir(&images)?;
        let target = images.join(volume_name);
        real_dir(&target)?;
        let target = std::fs::canonicalize(target).map_err(|error| error.to_string())?;
        let credentials = pull_credentials(&self.sh.store, &self.pod, image);
        self.sh
            .rt
            .mount_image_volume(image, policy, credentials, &target)
            .await
            .map_err(|error| error.to_string())?;
        Ok(VolSrc::Image(target.to_string_lossy().into_owned()))
    }

    async fn refresh_volumes(&mut self) {
        if self.vols.is_none() || self.vols_synced.elapsed() < Duration::from_secs(VOLUME_SYNC) {
            return;
        }
        self.vols_synced = Instant::now();
        let has = self.pod["spec"]["volumes"].as_array().is_some_and(|v| {
            v.iter().any(|x| {
                x["configMap"].is_object()
                    || x["secret"].is_object()
                    || x[PUBLISHED_PROJECTION].is_object()
            })
        });
        let mem_lost = self.shared_tmpfs
            && krab_runtime::subpath::systemd_empty_dir()
            && memory_tmpfs_missing(&self.pod, &self.sh.cfg.volume_root).await;
        let rotates_certificates = self.pod_certificates.is_some();
        if has || mem_lost || rotates_certificates {
            match self.prepare_volumes(true).await {
                Err(e) if mem_lost || rotates_certificates => {
                    self.event(
                        "FailedMount",
                        &format!("MountVolume.SetUp failed: {e}"),
                        true,
                    );
                }
                _ => {}
            }
        }
    }

    fn adopted_running(&self) -> bool {
        self.adopted
            && self
                .main
                .iter()
                .chain(self.init.iter())
                .any(|c| c.id.is_some() && c.info.as_ref().is_some_and(|i| i.state == "running"))
    }

    fn hold_for_service_env(&mut self) -> bool {
        let links = self.pod["spec"]["enableServiceLinks"].as_bool() != Some(false);
        let seen = util::get(&self.sh.store, "services/default/kubernetes").is_some();
        service_env_wait(&mut self.svc_hold, links, seen, Instant::now())
    }

    async fn sync(&mut self) {
        if self.terminal || !self.sh.cfg.accepts_pods() {
            return;
        }
        if self.forbidden().await {
            return;
        }
        self.refresh_volumes().await;
        if self.evicted().await {
            return;
        }
        if self.deadline_exceeded().await {
            return;
        }
        if !self.adopted {
            if !self.adopt().await {
                return;
            }
            self.adopted = true;
        }
        if self.spec_shape_changed() {
            self.restart_pod().await;
            return;
        }
        let sh = self.sh.clone();
        {
            let mut net = sh.net.lock().await;
            if !*net {
                match sh.rt.ensure_network(&sh.cfg.network).await {
                    Ok(()) => *net = true,
                    Err(e) => {
                        drop(net);
                        self.event(
                            "NetworkNotReady",
                            &format!("network {}: {e}", sh.cfg.network),
                            true,
                        );
                        self.write_status();
                        return;
                    }
                }
            }
        }
        if self.vols.is_none() {
            match self.prepare_volumes(false).await {
                Ok(v) => self.vols = Some(v),
                Err(e) => {
                    self.event(
                        "FailedMount",
                        &format!("MountVolume.SetUp failed: {e}"),
                        true,
                    );
                    self.write_status();
                    if !self.adopted_running() {
                        return;
                    }
                }
            }
        }
        if self.hold_for_service_env() {
            return;
        }
        self.sync_ephemeral();
        for i in 0..self.ephemeral.len() {
            self.step_ephemeral(i).await;
        }
        for i in 0..self.init.len() {
            if self.init[i].sidecar {
                self.step_init(i).await;
                if !self.init[i].gate_passed {
                    self.write_status();
                    return;
                }
                continue;
            }
            if self.init[i].done {
                continue;
            }
            self.step_init(i).await;
            if !self.init[i].done {
                self.write_status();
                return;
            }
        }
        for i in 0..self.main.len() {
            self.step_main(i).await;
        }
        self.sync_aliases().await;
        self.write_status();
    }

    async fn refresh(&mut self, role: Role, i: usize) {
        let rt = self.sh.rt.clone();
        let c = self.slot(role, i);
        let Some(id) = c.id.clone() else { return };
        let mut info = ContainerInfo {
            id: id.clone(),
            ..Default::default()
        };
        match rt.inspect(&mut info).await {
            Ok(()) => {
                info.id = id;
                let same_start = c.info.as_ref().is_some_and(|previous| {
                    previous.id == info.id
                        && previous.started_at == info.started_at
                        && (info.state != "running" || previous.pid == info.pid)
                });
                if !same_start
                    && c.resize_retry
                        .as_ref()
                        .is_some_and(|retry| retry.target.is_none())
                {
                    c.resize_retry = None;
                }
                c.startup_resources_verified = role != Role::Ephemeral
                    && info.labels.contains_key(STARTUP_RESOURCES)
                    && (same_start && c.startup_resources_verified
                        || rt.startup_resources_verified(&info));
                if info.restart_count > c.docker_restarts {
                    c.docker_restarts = info.restart_count;
                    if role != Role::Ephemeral {
                        c.reset_probes();
                    }
                }
                let failed =
                    matches!(info.state.as_str(), "exited" | "dead") && info.exit_code != 0;
                let fallback = failed
                    && c.log_message.is_none()
                    && s(&c.spec, "/terminationMessagePolicy") == "FallbackToLogsOnError"
                    && c.term_file.as_deref().and_then(read_term_message).is_none();
                if !failed {
                    c.log_message = None;
                }
                let snapshot = info.clone();
                c.info = Some(info);
                if fallback {
                    c.log_message = tail_logs(&*rt, &snapshot).await;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                c.id = None;
                c.info = None;
                c.startup_resources_verified = false;
                if c.resize_retry
                    .as_ref()
                    .is_some_and(|retry| retry.target.is_none())
                {
                    c.resize_retry = None;
                }
                if role != Role::Ephemeral {
                    c.restarts += 1;
                }
            }
            Err(_) => {}
        }
    }

    async fn pull(&mut self, role: Role, i: usize, image: &str) -> bool {
        self.event("Pulling", &format!("Pulling image \"{image}\""), false);
        let credentials = pull_credentials(&self.sh.store, &self.pod, image);
        match self.sh.rt.pull_image(image, credentials).await {
            Ok(()) => {
                self.event(
                    "Pulled",
                    &format!("Successfully pulled image \"{image}\""),
                    false,
                );
                true
            }
            Err(e) => {
                self.event(
                    "Failed",
                    &format!("Failed to pull image \"{image}\": {e}"),
                    true,
                );
                self.event("Failed", "Error: ErrImagePull", true);
                let c = self.slot(role, i);
                c.waiting = Some(("ErrImagePull".into(), e.to_string()));
                c.schedule_backoff();
                false
            }
        }
    }

    fn fail_create(&mut self, role: Role, i: usize, reason: &str, msg: String) {
        self.event("Failed", &format!("Error: {msg}"), true);
        let c = self.slot(role, i);
        c.waiting = Some((reason.into(), msg));
        c.schedule_backoff();
    }

    async fn create(&mut self, role: Role, i: usize) {
        let sh = self.sh.clone();
        let rt = &sh.rt;
        let cjson = self.slot(role, i).spec.clone();
        if let Err(error) = self.mount_container_images(&cjson).await {
            self.event(
                "FailedMount",
                &format!("MountVolume.SetUp failed: {error}"),
                true,
            );
            return self.fail_create(role, i, "CreateContainerConfigError", error);
        }
        if let Some((reason, _)) = self.slot(role, i).waiting.clone()
            && reason == "ErrImagePull"
        {
            let image = s(&cjson, "/image").to_string();
            self.event(
                "BackOff",
                &format!("Back-off pulling image \"{image}\""),
                false,
            );
        }
        let aliases = if role != Role::Main || i > 0 {
            Vec::new()
        } else {
            self.desired_aliases()
        };
        let host_ips = self.host_ips();
        let host_ip_refs: Vec<&str> = host_ips.iter().map(String::as_str).collect();
        let host_ip = host_ip_refs
            .first()
            .copied()
            .unwrap_or_default()
            .to_string();
        let host_network = self.pod["spec"]["hostNetwork"].as_bool() == Some(true);
        let pod_ip = if host_network {
            host_ip.clone()
        } else {
            self.pod_ip()
        };
        let pod_ip6 = if host_network {
            String::new()
        } else {
            self.pod_ip6()
        };
        let pins = sh
            .cfg
            .volume_root
            .join(&self.uid)
            .join("subpaths")
            .join(s(&cjson, "/name"));
        let ctx = Ctx {
            store: &sh.store,
            pod: &self.pod,
            node: &sh.cfg.node_name,
            cluster_domain: &sh.cfg.cluster_domain,
            pod_ip: &pod_ip,
            pod_ip6: &pod_ip6,
            host_ips: &host_ip_refs,
            subpaths: Some(&pins),
            allow_host_network: sh.cfg.allow_host_network,
            allow_caps: &sh.cfg.allow_caps,
            allow_privileged: sh.cfg.allow_privileged,
        };
        let Some(vols) = self.vols.as_ref() else {
            return;
        };
        let mut spec = match container_spec_with_volume_paths(
            &ctx,
            &cjson,
            role == Role::Init,
            vols,
            &sh.cfg.network,
            aliases.clone(),
            &|name| sh.rt.local_volume_path(name),
        ) {
            Ok(s) => s,
            Err(e) => return self.fail_create(role, i, "CreateContainerConfigError", e),
        };
        if self.cid_scheme == "native" {
            spec.name = native_container_name(
                ns(&self.pod),
                name(&self.pod),
                &self.uid,
                s(&cjson, "/name"),
            );
        }
        spec.oom_score_adj =
            container_oom_score_adj(&self.pod, &cjson, krab_runtime::host::mem_capacity_bytes());
        if role == Role::Ephemeral {
            spec.restart = RestartPolicy::Never;
            spec.labels
                .insert("krab.io/ephemeral".into(), "true".into());
        } else if self.cid_scheme == "native" {
            let allocation = startup_resources(&cjson, &spec);
            spec.labels
                .insert(STARTUP_RESOURCES.into(), allocation.to_string());
        }
        let tpath = match s(&cjson, "/terminationMessagePath") {
            "" => "/dev/termination-log",
            p => p,
        };
        if tpath.starts_with('/')
            && !tpath.contains(':')
            && let Some(f) = self.slot(role, i).term_file.clone()
            && prepare_term_file(&f).is_ok()
        {
            spec.mounts.push(krab_runtime::Mount::Bind {
                src: f.to_string_lossy().into_owned(),
                dst: tpath.to_string(),
                read_only: false,
            });
        }
        let image = spec.image.clone();
        let policy = cjson["imagePullPolicy"]
            .as_str()
            .unwrap_or_else(|| default_pull_policy(&image))
            .to_string();
        if policy == "Always" && !self.pull(role, i, &image).await {
            return;
        }
        let mut res = rt.create_container(&spec).await;
        if let Err(e) = &res
            && e.kind() == io::ErrorKind::AlreadyExists
        {
            let mut info = ContainerInfo {
                id: spec.name.clone(),
                ..Default::default()
            };
            if rt.inspect(&mut info).await.is_ok() && is_managed(&info) {
                if info.labels.get("krab.io/uid") == Some(&self.uid) {
                    if role == Role::Ephemeral && !info.labels.contains_key("krab.io/ephemeral") {
                        return self.fail_create(
                            role,
                            i,
                            "CreateContainerError",
                            "conflicting container role".to_string(),
                        );
                    }
                    let c = self.slot(role, i);
                    c.id = Some(info.id.clone());
                    c.startup_resources_verified = false;
                    if role == Role::Ephemeral
                        && matches!(info.state.as_str(), "running" | "exited" | "dead")
                    {
                        c.started = true;
                    }
                    c.info = Some(info);
                    return;
                }
                let owner = info.labels.get("krab.io/uid").cloned().unwrap_or_default();
                return self.fail_create(
                    role,
                    i,
                    "CreateContainerError",
                    format!(
                        "container name is still held by pod uid {owner}; \
                         waiting for that pod's container to terminate"
                    ),
                );
            }
            res = rt.create_container(&spec).await;
        }
        match &res {
            Err(e) if e.kind() == io::ErrorKind::NotFound && policy == "Never" => {
                let msg =
                    format!("Container image \"{image}\" is not present with pull policy of Never");
                return self.fail_create(role, i, "ErrImageNeverPull", msg);
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound && policy == "IfNotPresent" => {
                if !self.pull(role, i, &image).await {
                    return;
                }
                res = rt.create_container(&spec).await;
            }
            Ok(_) if policy == "IfNotPresent" => {
                self.event(
                    "Pulled",
                    &format!("Container image \"{image}\" already present on machine"),
                    false,
                );
            }
            _ => {}
        }
        if role != Role::Ephemeral
            && let Err(e) = &res
            && e.kind() == io::ErrorKind::AddrInUse
        {
            return self.rejected_host_port(e.to_string()).await;
        }
        let id = match res {
            Ok(id) => id,
            Err(e) => return self.fail_create(role, i, "CreateContainerError", e.to_string()),
        };
        let cname = s(&cjson, "/name").to_string();
        self.event("Created", &format!("Created container: {cname}"), false);
        if !self.admit_start(role, i, &id).await {
            let _ = rt.remove(&id, true).await;
            return;
        }
        {
            let c = self.slot(role, i);
            c.id = Some(id.clone());
            c.startup_resources_verified = false;
            c.waiting = None;
            c.reset_probes();
        }
        let mut started = false;
        match rt.start(&id).await {
            Ok(()) => {
                started = true;
                self.event("Started", &format!("Started container {cname}"), false);
                let c = self.slot(role, i);
                c.next_start = None;
                if role == Role::Ephemeral {
                    c.started = true;
                }
                if role == Role::Main && i == 0 {
                    self.aliases = Some(aliases);
                }
            }
            Err(e) => {
                self.event(
                    "Failed",
                    &format!("Error: failed to start container {cname}: {e}"),
                    true,
                );
                let c = self.slot(role, i);
                c.waiting = Some(("RunContainerError".into(), e.to_string()));
                c.schedule_backoff();
            }
        }
        self.refresh(role, i).await;
        if started
            && role != Role::Ephemeral
            && let Err(e) = self
                .run_hook(role, i, "postStart", Duration::from_secs(HOOK_TIMEOUT))
                .await
        {
            eprintln!("krab: postStart hook failed for container {cname}: {e}");
            self.event("FailedPostStartHook", "PostStartHook failed", true);
            let _ = rt.stop(&id, 2).await;
            self.refresh(role, i).await;
        }
    }

    async fn admit(&self, id: &str) -> Result<(), String> {
        let Some(gate) = &self.sh.cfg.gate else {
            return Ok(());
        };
        if self.pod["spec"]["hostNetwork"] == true {
            return Ok(());
        }
        let mut info = ContainerInfo {
            id: id.to_string(),
            ..Default::default()
        };
        self.sh
            .rt
            .inspect(&mut info)
            .await
            .map_err(|e| e.to_string())?;
        if info.ip.parse::<std::net::Ipv4Addr>().is_err() {
            return Err("network policy requires a valid pod IP before start".into());
        }
        if !info.ip6.is_empty() && info.ip6.parse::<std::net::Ipv6Addr>().is_err() {
            return Err("network policy requires a valid pod IPv6 address before start".into());
        }
        let mut pod = self.pod.clone();
        pod["status"] =
            json!({"phase": "Pending", "podIP": info.ip, "podIPs": pod_ips(&info.ip, &info.ip6)});
        let (done, applied) = tokio::sync::oneshot::channel();
        let wait = async {
            gate.send(PodGateRequest::Start { pod, done }).await.ok()?;
            applied.await.ok()
        };
        match tokio::time::timeout(GATE_TIMEOUT, wait).await {
            Ok(Some(())) => Ok(()),
            _ => Err("network policy is not applied to the pod yet".to_string()),
        }
    }

    async fn admit_start(&mut self, role: Role, i: usize, id: &str) -> bool {
        if !self.sh.cfg.accepts_pods() {
            return false;
        }
        #[cfg(all(feature = "csi", target_os = "linux"))]
        if self.sh.cfg.csi.is_some() {
            let error = match self.claim_mounts().await {
                Err(error) => Some(error),
                Ok(mounts)
                    if mounts.iter().any(|(name, mount)| {
                        self.vols.as_ref().and_then(|vols| vols.get(name)) != Some(mount)
                    }) =>
                {
                    Some("CSI volume source changed".into())
                }
                Ok(_) => None,
            };
            if let Some(error) = error {
                self.event("FailedMount", &error, true);
                self.fail_create(role, i, "FailedMount", error);
                return false;
            }
        }
        match self.admit(id).await {
            Ok(()) => self.sh.cfg.accepts_pods(),
            Err(e) => {
                self.fail_create(role, i, "NetworkPolicyNotReady", e);
                false
            }
        }
    }

    async fn probe_target(&self, p: &Value, own_ip: &str) -> Result<String, String> {
        let own_ip = match own_ip {
            ip if !ip.is_empty() => ip.to_string(),
            _ if self.pod["spec"]["hostNetwork"] == true => self.host_ip(),
            _ => self.pod_ip(),
        };
        let target = probe::target(p, &own_ip, self.sh.cfg.probe_hosts)?;
        if target == own_ip {
            return Ok(target);
        }
        let target_ip = target.parse().map_err(|_| "invalid probe host")?;
        if self.pod["spec"]["hostNetwork"] == true || target == self.host_ip() {
            return Err("probe host overrides require two pod network addresses".into());
        }
        let containers = self.sh.rt.list().await.map_err(|e| e.to_string())?;
        let target_uid = containers
            .iter()
            .filter(|c| is_managed(c) && c.ip == target && c.state == "running")
            .find_map(|c| c.labels.get("krab.io/uid"))
            .ok_or("probe host is not a running pod on this node")?;
        if let Some(gate) = &self.sh.cfg.gate {
            let (done, applied) = tokio::sync::oneshot::channel();
            let request = PodGateRequest::ProbeOverride {
                source_uid: self.uid.clone(),
                target_uid: target_uid.clone(),
                target_ip,
                done,
            };
            let wait = async {
                gate.send(request).await.ok()?;
                applied.await.ok()
            };
            if !matches!(tokio::time::timeout(GATE_TIMEOUT, wait).await, Ok(Some(()))) {
                return Err(
                    "probe host override is unavailable for pods isolated by network policy".into(),
                );
            }
        }
        Ok(target)
    }

    async fn run_hook(
        &mut self,
        role: Role,
        i: usize,
        which: &str,
        timeout: Duration,
    ) -> Result<(), String> {
        let c = self.slot(role, i);
        let mut hook = c.spec["lifecycle"][which].clone();
        if !hook.is_object() {
            return Ok(());
        }
        hook["timeoutSeconds"] = json!(timeout.as_secs().max(1));
        let (id, spec, own_ip) = (
            c.id.clone().unwrap_or_default(),
            c.spec.clone(),
            c.info.as_ref().map(|i| i.ip.clone()).unwrap_or_default(),
        );
        let ip = self.probe_target(&hook, &own_ip).await?;
        probe::run(&*self.sh.rt, &id, &spec, &hook, &ip).await
    }

    async fn restart_exited(&mut self, role: Role, i: usize) {
        let rt = self.sh.rt.clone();
        let cname = self.slot(role, i).name().to_string();
        let pod_ref = format!("{}_{}", name(&self.pod), ns(&self.pod));
        let c = self.slot(role, i);
        if c.next_start.is_none() {
            c.last_term = c.terminated(rt.name());
            let d = c.schedule_backoff();
            let msg = format!(
                "Back-off {}s restarting failed container={cname} pod={pod_ref}",
                d.as_secs()
            );
            self.event("BackOff", &msg, true);
            return;
        }
        if !c.gate_open() {
            return;
        }
        let Some(id) = c.id.clone() else { return };
        if !self.admit_start(role, i, &id).await {
            return;
        }
        let c = self.slot(role, i);
        c.next_start = None;
        c.waiting = None;
        c.restarts += 1;
        c.reset_probes();
        if rt.start(&id).await.is_ok() {
            self.event("Started", &format!("Started container {cname}"), false);
        }
        self.refresh(role, i).await;
    }

    async fn step_init(&mut self, i: usize) {
        if !self.reconcile_spec(Role::Init, i).await {
            return;
        }
        if self.init[i].id.is_none() {
            if self.init[i].gate_open() {
                self.create(Role::Init, i).await;
            }
            return;
        }
        self.refresh(Role::Init, i).await;
        if self.init[i].state() == "created"
            && self.init[i].gate_open()
            && let Some(id) = self.init[i].id.clone()
            && self.admit_start(Role::Init, i, &id).await
        {
            let _ = self.sh.rt.start(&id).await;
            self.refresh(Role::Init, i).await;
        }
        if self.init[i].sidecar {
            if self.init[i].state() == "running" {
                let c = &mut self.init[i];
                c.done = true;
                c.backoff = 0;
                c.waiting = None;
                self.probe_all(Role::Init, i).await;
                if self.init[i].started {
                    self.init[i].gate_passed = true;
                }
                return;
            }
            if matches!(self.init[i].state(), "exited" | "dead") {
                self.init[i].done = false;
                self.init[i].ready = false;
                self.restart_exited(Role::Init, i).await;
            }
            return;
        }
        let c = &mut self.init[i];
        if !matches!(c.state(), "exited" | "dead") {
            return;
        }
        let code = c.info.as_ref().map(|x| x.exit_code).unwrap_or(-1);
        if code == 0 {
            c.done = true;
            c.backoff = 0;
            c.resize_retry = None;
            return;
        }
        if self.policy() == "Never" {
            self.init_failed = true;
            return;
        }
        self.restart_exited(Role::Init, i).await;
    }

    fn names(pod: &Value, field: &str) -> Vec<String> {
        pod["spec"][field]
            .as_array()
            .into_iter()
            .flatten()
            .map(|c| s(c, "/name").to_string())
            .collect()
    }

    fn spec_shape_changed(&self) -> bool {
        Self::names(&self.pod, "initContainers")
            != self
                .init
                .iter()
                .map(|c| c.name().to_string())
                .collect::<Vec<_>>()
            || Self::names(&self.pod, "containers")
                != self
                    .main
                    .iter()
                    .map(|c| c.name().to_string())
                    .collect::<Vec<_>>()
    }

    async fn restart_pod(&mut self) {
        let rt = self.sh.rt.clone();
        let grace = self.pod["spec"]["terminationGracePeriodSeconds"]
            .as_u64()
            .unwrap_or(30);
        let mut ids: Vec<(String, String)> = self
            .main
            .iter()
            .chain(self.init.iter().rev())
            .filter_map(|c| Some((c.id.clone()?, c.name().to_string())))
            .collect();
        let keep: Vec<String> = self.ephemeral.iter().filter_map(|c| c.id.clone()).collect();
        if let Ok(list) = rt.list().await {
            for c in list.into_iter().filter(is_managed) {
                if c.labels.get("krab.io/uid") == Some(&self.uid)
                    && !keep.contains(&c.id)
                    && !ids.iter().any(|(id, _)| *id == c.id)
                {
                    let n = c
                        .labels
                        .get("krab.io/container")
                        .cloned()
                        .unwrap_or_default();
                    ids.push((c.id, n));
                }
            }
        }
        for (id, cname) in ids {
            self.event(
                "Killing",
                &format!("Pod spec changed, container {cname} will be restarted"),
                false,
            );
            let _ = rt.stop(&id, grace).await;
            let _ = rt.remove(&id, true).await;
        }
        self.init = Self::slot_list(
            &self.pod,
            "initContainers",
            &self.sh.cfg.volume_root,
            &self.uid,
        );
        self.main = Self::slot_list(&self.pod, "containers", &self.sh.cfg.volume_root, &self.uid);
        self.init_failed = false;
        self.write_status();
    }

    async fn reconcile_spec(&mut self, role: Role, i: usize) -> bool {
        let desired = self.pod["spec"][match role {
            Role::Init => "initContainers",
            Role::Main => "containers",
            Role::Ephemeral => return true,
        }][i]
            .clone();
        let name = match role {
            Role::Init => self.init[i].name().to_string(),
            Role::Main => self.main[i].name().to_string(),
            Role::Ephemeral => return true,
        };
        let same_name = desired["name"].as_str() == Some(name.as_str());
        let changed = match role {
            Role::Init => self.init[i].spec != desired,
            Role::Main => self.main[i].spec != desired,
            Role::Ephemeral => false,
        };
        if !same_name || !changed {
            if !same_name || role != Role::Main || self.cid_scheme != "native" {
                self.slot(role, i).resize_retry = None;
                return true;
            }
            let rt = self.sh.rt.clone();
            let c = self.slot(role, i);
            let retry = c.resize_retry.take().filter(|retry| retry.target.is_none());
            if c.state() == "running"
                && !c.startup_resources_verified
                && let Some(info) = c.info.as_mut()
            {
                if retry
                    .as_ref()
                    .is_some_and(|retry| retry.attempted_at.elapsed() < RESIZE_RETRY_AFTER)
                {
                    c.resize_retry = retry;
                    return true;
                }
                match rt.realign_cpu_shares(info, cpu_shares(&desired)) {
                    Ok(()) => {
                        c.startup_resources_verified = rt.startup_resources_verified(info);
                    }
                    Err(error) => {
                        let message = match retry.map(|retry| retry.failure) {
                            Some(ResizeFailure::Realign(message)) => message,
                            _ => format!(
                                "cannot realign startup resources for container {name}: {error}"
                            ),
                        };
                        self.event("FailedResize", &message, true);
                        self.slot(role, i).resize_retry = Some(Box::new(ResizeRetry {
                            target: None,
                            attempted_at: Instant::now(),
                            failure: ResizeFailure::Realign(message),
                        }));
                    }
                }
            }
            return true;
        }
        if matches!(role, Role::Main | Role::Init) && self.cid_scheme == "native" {
            let rt = self.sh.rt.clone();
            let c = self.slot(role, i);
            let in_place = c.state() == "running" && can_resize_in_place(&c.spec, &desired);
            let target = desired["resources"].to_string();
            let retry = c
                .resize_retry
                .as_deref()
                .filter(|retry| retry.target.as_ref() == Some(&target));
            if in_place
                && retry.is_some_and(|retry| retry.attempted_at.elapsed() < RESIZE_RETRY_AFTER)
            {
                return true;
            }
            if in_place
                && let Some(info) = c.info.as_mut()
                && let Some(snapshot) = info.labels.get(STARTUP_RESOURCES)
                && let Ok(Value::Object(mut resources)) = serde_json::from_str::<Value>(snapshot)
            {
                let old_limits = &c.spec["resources"]["limits"];
                let new_limits = &desired["resources"]["limits"];
                for resource in RESIZABLE_LIMITS {
                    if old_limits[resource] == new_limits[resource] {
                        continue;
                    }
                    let applied = resources
                        .get("limits")
                        .and_then(|limits| limits.get(resource))
                        .unwrap_or(&Value::Null);
                    if *applied != old_limits[resource]
                        || set_limit(&mut resources, resource, &new_limits[resource]).is_none()
                    {
                        let message = format!(
                            "cannot verify the previous {resource} limit for container {name}"
                        );
                        self.event("FailedResize", &message, true);
                        self.slot(role, i).resize_retry = Some(Box::new(ResizeRetry {
                            target: Some(target),
                            attempted_at: Instant::now(),
                            failure: ResizeFailure::Verification(message),
                        }));
                        return true;
                    }
                }
                if let Some(requests) = desired
                    .pointer("/resources/requests")
                    .filter(|r| !r.is_null())
                {
                    resources.insert("requests".into(), requests.clone());
                } else {
                    resources.remove("requests");
                }
                let update = ContainerResourceUpdate {
                    shares: cpu_shares(&desired),
                    cpu_quota: (old_limits["cpu"] != new_limits["cpu"])
                        .then(|| configured_cpu_quota(&desired))
                        .flatten(),
                    memory_limit: (old_limits["memory"] != new_limits["memory"])
                        .then(|| {
                            configured_memory_limit(&desired)
                                .map(MemoryLimit::Bytes)
                                .or(new_limits["memory"]
                                    .is_null()
                                    .then_some(MemoryLimit::Unlimited))
                        })
                        .flatten(),
                    resources: Value::Object(resources).to_string(),
                    spec_hash: spec_hash(&desired),
                };
                match rt.update_container_resources(info, update) {
                    Ok(()) => {
                        c.startup_resources_verified = true;
                        c.spec = desired;
                        c.resize_retry = None;
                    }
                    Err(error) => {
                        c.startup_resources_verified = rt.startup_resources_verified(info);
                        let message = match retry.map(|retry| &retry.failure) {
                            Some(ResizeFailure::Update(message)) => message.clone(),
                            _ => format!("cannot resize container {name}: {error}"),
                        };
                        self.event("FailedResize", &message, true);
                        self.slot(role, i).resize_retry = Some(Box::new(ResizeRetry {
                            target: Some(target),
                            attempted_at: Instant::now(),
                            failure: ResizeFailure::Update(message),
                        }));
                    }
                }
                return true;
            }
        }
        self.slot(role, i).resize_retry = None;
        if let Some(id) = self.slot(role, i).id.clone() {
            self.event(
                "Killing",
                &format!("Container {name} definition changed, will be restarted"),
                false,
            );
            let rt = self.sh.rt.clone();
            if !matches!(self.slot(role, i).state(), "exited" | "dead") {
                let grace = self.pod["spec"]["terminationGracePeriodSeconds"]
                    .as_u64()
                    .unwrap_or(30);
                let _ = rt.stop(&id, grace).await;
                self.refresh(role, i).await;
            }
            if let Err(e) = rt.remove(&id, true).await
                && e.kind() != io::ErrorKind::NotFound
            {
                self.event(
                    "FailedKillPod",
                    &format!("cannot replace container {id}: {e}"),
                    true,
                );
                return false;
            }
            let scheme = self.cid_scheme.clone();
            let c = self.slot(role, i);
            if matches!(c.state(), "exited" | "dead") {
                c.last_term = c.terminated(&scheme);
            }
            if c.id.take().is_some() {
                c.restarts += 1;
            }
        }
        let c = self.slot(role, i);
        c.spec = desired;
        c.info = None;
        c.startup_resources_verified = false;
        c.restarts += c.docker_restarts;
        c.docker_restarts = 0;
        c.backoff = 0;
        c.next_start = None;
        c.waiting = None;
        c.log_message = None;
        c.reset_probes();
        true
    }

    async fn step_main(&mut self, i: usize) {
        if !self.reconcile_spec(Role::Main, i).await {
            return;
        }
        if self.main[i].id.is_none() {
            if self.main[i].gate_open() {
                self.create(Role::Main, i).await;
            }
            return;
        }
        self.refresh(Role::Main, i).await;
        let state = self.main[i].state().to_string();
        match state.as_str() {
            "running" => self.probe_all(Role::Main, i).await,
            "created" if self.main[i].gate_open() => {
                if let Some(id) = self.main[i].id.clone()
                    && self.admit_start(Role::Main, i, &id).await
                {
                    let _ = self.sh.rt.start(&id).await;
                }
            }
            "exited" | "dead" => {
                let c = &mut self.main[i];
                c.ready = false;
                let code = c.info.as_ref().map(|x| x.exit_code).unwrap_or(-1);
                let restart = match self.policy() {
                    "Never" => false,
                    "OnFailure" => code != 0,
                    _ => true,
                };
                if restart {
                    self.restart_exited(Role::Main, i).await;
                }
            }
            _ => self.main[i].ready = false,
        }
    }

    fn sync_ephemeral(&mut self) {
        for spec in self.pod["spec"]["ephemeralContainers"]
            .as_array()
            .into_iter()
            .flatten()
        {
            let cname = s(spec, "/name");
            if self.ephemeral.iter().any(|e| e.name() == cname) {
                continue;
            }
            let mut c = CState::new(spec);
            c.term_file = term_path(&self.sh.cfg.volume_root, &self.uid, cname);
            seed_ephemeral(&self.pod, &mut c);
            self.ephemeral.push(c);
        }
    }

    fn ephemeral_reject(&self, i: usize) -> Option<String> {
        let c = &self.ephemeral[i];
        let cname = c.name();
        if !dns_label(cname) {
            return Some("container name must be a lowercase RFC 1123 label".to_string());
        }
        if self.ephemeral.iter().filter(|x| x.name() == cname).count() > 1
            || self
                .main
                .iter()
                .chain(self.init.iter())
                .any(|x| x.name() == cname)
        {
            return Some(format!(
                "container name \"{cname}\" is not unique in the pod"
            ));
        }
        if !s(&c.spec, "/targetContainerName").is_empty() {
            return Some("targetContainerName is not supported".to_string());
        }
        let security = &c.spec["securityContext"];
        if security["privileged"].as_bool() == Some(true)
            || security["allowPrivilegeEscalation"].as_bool() == Some(true)
        {
            return Some("ephemeral container requests unsupported privileges".to_string());
        }
        None
    }

    async fn step_ephemeral(&mut self, i: usize) {
        if self.ephemeral[i].done {
            return;
        }
        if let Some(msg) = self.ephemeral_reject(i) {
            if !self.ephemeral[i]
                .waiting
                .as_ref()
                .is_some_and(|(r, m)| r == "CreateContainerConfigError" && *m == msg)
            {
                self.event("Failed", &format!("Error: {msg}"), true);
                self.ephemeral[i].waiting = Some(("CreateContainerConfigError".into(), msg));
            }
            return;
        }
        if self.ephemeral[i].id.is_none() {
            if self.ephemeral[i].started {
                let c = &mut self.ephemeral[i];
                if c.last_term.is_none() {
                    c.last_term = Some(json!({"terminated": {
                        "exitCode": 255,
                        "reason": "ContainerStatusUnknown",
                        "message": "container metadata not found"
                    }}));
                }
                c.done = true;
                return;
            }
            if self.ephemeral[i].gate_open() {
                self.create(Role::Ephemeral, i).await;
            }
            return;
        }
        self.refresh(Role::Ephemeral, i).await;
        let state = self.ephemeral[i].state().to_string();
        match state.as_str() {
            "created" if self.ephemeral[i].gate_open() && !self.ephemeral[i].started => {
                let id = self.ephemeral[i].id.clone().unwrap_or_default();
                if !self.admit_start(Role::Ephemeral, i, &id).await {
                    return;
                }
                match self.sh.rt.start(&id).await {
                    Ok(()) => {
                        let c = &mut self.ephemeral[i];
                        c.started = true;
                        c.next_start = None;
                        c.waiting = None;
                        self.refresh(Role::Ephemeral, i).await;
                    }
                    Err(e) => {
                        self.fail_create(Role::Ephemeral, i, "RunContainerError", e.to_string())
                    }
                }
            }
            "exited" | "dead" => {
                let scheme = self.cid_scheme.clone();
                let c = &mut self.ephemeral[i];
                c.next_start = None;
                c.last_term = c.terminated(&scheme);
                c.done = true;
            }
            _ => {}
        }
    }

    async fn probe_once(&mut self, role: Role, i: usize, kind: Kind) -> Option<Result<(), String>> {
        let c = self.slot(role, i);
        let p = c.spec[kind.field()].clone();
        if !p.is_object() {
            return None;
        }
        let own_ip = c.info.as_ref().map(|i| i.ip.clone()).unwrap_or_default();
        let prm = probe::params(&p);
        let now = Instant::now();
        let due = match c.next_probe[kind as usize] {
            None => c.started_at + Duration::from_secs(prm.initial_delay),
            Some(t) => t,
        };
        if now < due {
            return None;
        }
        let id = c.id.clone().unwrap_or_default();
        let spec = c.spec.clone();
        let res = match self.probe_target(&p, &own_ip).await {
            Ok(ip) => probe::run(&*self.sh.rt, &id, &spec, &p, &ip).await,
            Err(e) => Err(e),
        };
        self.slot(role, i).next_probe[kind as usize] =
            Some(Instant::now() + Duration::from_secs(prm.period));
        Some(res)
    }

    async fn kill_and_restart(&mut self, role: Role, i: usize, kind: Kind, why: &str) {
        let name = self.slot(role, i).name().to_string();
        self.event(
            "Killing",
            &format!("Container {name} {why}, will be restarted"),
            false,
        );
        let grace = self.slot(role, i).spec[kind.field()]["terminationGracePeriodSeconds"]
            .as_u64()
            .or_else(|| self.pod["spec"]["terminationGracePeriodSeconds"].as_u64())
            .unwrap_or(30);
        let id = self.slot(role, i).id.clone().unwrap_or_default();
        let rt = self.sh.rt.clone();
        let _ = rt.stop(&id, grace).await;
        self.refresh(role, i).await;
        let c = self.slot(role, i);
        c.last_term = c.terminated(rt.name());
        if !self.admit_start(role, i, &id).await {
            return;
        }
        let c = self.slot(role, i);
        c.restarts += 1;
        c.reset_probes();
        if rt.start(&id).await.is_ok() {
            self.event("Started", &format!("Started container {name}"), false);
        }
        self.refresh(role, i).await;
    }

    async fn probe_all(&mut self, role: Role, i: usize) {
        let spec = self.slot(role, i).spec.clone();
        let has = |k: Kind| spec[k.field()].is_object();
        if has(Kind::Startup) && !self.slot(role, i).started {
            self.slot(role, i).ready = false;
            match self.probe_once(role, i, Kind::Startup).await {
                Some(Ok(())) => self.slot(role, i).started = true,
                Some(Err(e)) => {
                    self.event("Unhealthy", &format!("Startup probe failed: {e}"), true);
                    let thr =
                        probe::params(&self.slot(role, i).spec[Kind::Startup.field()]).failure;
                    self.slot(role, i).fails[0] += 1;
                    if self.slot(role, i).fails[0] >= thr {
                        self.kill_and_restart(role, i, Kind::Startup, "failed startup probe")
                            .await;
                    }
                    return;
                }
                None => return,
            }
        }
        self.slot(role, i).started = true;
        if let Some(r) = self.probe_once(role, i, Kind::Liveness).await {
            match r {
                Ok(()) => self.slot(role, i).fails[1] = 0,
                Err(e) => {
                    self.event("Unhealthy", &format!("Liveness probe failed: {e}"), true);
                    let thr =
                        probe::params(&self.slot(role, i).spec[Kind::Liveness.field()]).failure;
                    self.slot(role, i).fails[1] += 1;
                    if self.slot(role, i).fails[1] >= thr {
                        return self
                            .kill_and_restart(role, i, Kind::Liveness, "failed liveness probe")
                            .await;
                    }
                }
            }
        }
        if !has(Kind::Readiness) {
            self.slot(role, i).ready = true;
            return;
        }
        if let Some(r) = self.probe_once(role, i, Kind::Readiness).await {
            let prm = probe::params(&self.slot(role, i).spec[Kind::Readiness.field()]);
            match r {
                Ok(()) => {
                    let c = self.slot(role, i);
                    c.fails[2] = 0;
                    c.ok += 1;
                    if c.ok >= prm.success {
                        c.ready = true;
                    }
                }
                Err(e) => {
                    self.event("Unhealthy", &format!("Readiness probe failed: {e}"), true);
                    let c = self.slot(role, i);
                    c.ok = 0;
                    c.fails[2] += 1;
                    if c.fails[2] >= prm.failure {
                        c.ready = false;
                    }
                }
            }
        }
    }

    async fn sync_aliases(&mut self) {
        if self.pod["spec"]["hostNetwork"].as_bool() == Some(true) {
            return;
        }
        let Some(c) = self.main.first() else { return };
        let Some(id) = c.id.clone().filter(|_| c.state() == "running") else {
            return;
        };
        let want = self.desired_aliases();
        if self.aliases.as_ref() == Some(&want) {
            return;
        }
        let rt = self.sh.rt.clone();
        if self.aliases.is_none() {
            // After an agent restart the endpoint state is unknown: kubelet
            // leaves Pod networking alone, so only reconnect when the live
            // endpoint really differs from what the Pod needs now.
            let mut info = ContainerInfo {
                id: id.clone(),
                ..Default::default()
            };
            if rt.inspect(&mut info).await.is_ok() && info.aliases.as_ref() == Some(&want) {
                self.aliases = Some(want);
                return;
            }
        }
        let net = self.sh.cfg.network.clone();
        let _ = rt.disconnect_network(&id, &net).await;
        if rt.connect_network(&id, &net, &want).await.is_ok() {
            self.aliases = Some(want);
        }
        self.refresh(Role::Main, 0).await;
    }

    fn container_status(c: &CState, scheme: &str, role: Role) -> Value {
        let running = c.state() == "running";
        let (ready, started) = if role == Role::Main || (role == Role::Init && c.sidecar) {
            (c.is_ready(), c.has_started())
        } else {
            (c.ready && running, c.started && running)
        };
        let state = match (c.id.as_ref(), c.state()) {
            (None, _) => {
                let (r, m) = c
                    .waiting
                    .clone()
                    .unwrap_or(("ContainerCreating".into(), String::new()));
                let mut w = json!({"reason": r});
                if !m.is_empty() {
                    w["message"] = json!(m);
                }
                json!({"waiting": w})
            }
            (_, "running") => {
                json!({"running": {"startedAt": real_time(c.info.as_ref().map(|i| i.started_at.as_str()).unwrap_or(""))}})
            }
            (_, "restarting") => json!({"waiting": {"reason": "CrashLoopBackOff"}}),
            (_, "exited" | "dead") if c.next_start.is_some() => {
                json!({"waiting": {"reason": "CrashLoopBackOff"}})
            }
            (_, "exited" | "dead") => c.terminated(scheme).unwrap_or(json!({"waiting": {}})),
            _ => json!({"waiting": {"reason": "ContainerCreating"}}),
        };
        let info = c.info.as_ref();
        let mut st = json!({
            "name": c.name(),
            "image": s(&c.spec, "/image"),
            "imageID": info.map(|i| i.image_id.as_str()).unwrap_or(""),
            "ready": ready,
            "started": started,
            "restartCount": c.restarts + c.docker_restarts,
            "state": state,
            "lastState": c.last_term.clone().unwrap_or(json!({}))
        });
        if let Some(id) = &c.id {
            st["containerID"] = json!(format!("{scheme}://{id}"));
        }
        if c.startup_resources_verified
            && let Some(encoded) = info.and_then(|c| c.labels.get(STARTUP_RESOURCES))
            && let Ok(Value::Object(resources)) = serde_json::from_str::<Value>(encoded)
        {
            if let Some(requests) = resources.get("requests") {
                st["allocatedResources"] = requests.clone();
            }
            st["resources"] = Value::Object(resources);
        }
        st
    }

    fn ephemeral_status(c: &CState, scheme: &str) -> Value {
        let mut st = Self::container_status(c, scheme, Role::Ephemeral);
        st.as_object_mut().unwrap().remove("lastState");
        if c.done
            && c.info.is_none()
            && let Some(t) = c.last_term.as_ref()
        {
            st["state"] = t.clone();
            if let Some(id) = t.pointer("/terminated/containerID").and_then(Value::as_str) {
                st["containerID"] = json!(id);
            }
        }
        st
    }

    fn write_status(&mut self) {
        if self.terminal {
            return;
        }
        let regular_done = self.init.iter().all(|c| c.sidecar || c.done);
        let init_done = self.init.iter().all(|c| {
            if c.sidecar {
                c.done && c.has_started()
            } else {
                c.done
            }
        });
        let all_started = self.main.iter().all(|c| c.has_ever_started());
        let main_started = self.main.iter().any(|c| c.has_ever_started());
        let term: Vec<i64> = self
            .main
            .iter()
            .filter(|c| matches!(c.state(), "exited" | "dead") && c.next_start.is_none())
            .map(|c| c.info.as_ref().map(|i| i.exit_code).unwrap_or(-1))
            .collect();
        let all_term = all_started && !self.main.is_empty() && term.len() == self.main.len();
        let all_ok = term.iter().all(|c| *c == 0);
        let phase = if self.init_failed {
            "Failed"
        } else if !regular_done || !all_started {
            "Pending"
        } else if all_term && self.policy() == "Never" {
            if all_ok { "Succeeded" } else { "Failed" }
        } else if all_term && self.policy() == "OnFailure" && all_ok {
            "Succeeded"
        } else {
            "Running"
        };
        let mut unready: Vec<&str> = self
            .main
            .iter()
            .filter(|c| !c.is_ready())
            .map(|c| c.name())
            .collect();
        unready.extend(
            self.init
                .iter()
                .filter(|c| c.sidecar && !c.is_ready())
                .map(|c| c.name()),
        );
        let ready = unready.is_empty() && phase == "Running";
        let msg = if ready {
            String::new()
        } else {
            format!("containers with unready status: [{}]", unready.join(" "))
        };
        let statuses: Vec<Value> = self
            .main
            .iter()
            .map(|c| {
                let mut v = Self::container_status(c, &self.cid_scheme, Role::Main);
                if !init_done
                    && c.id.is_none()
                    && v["state"]["waiting"]["reason"] == "ContainerCreating"
                {
                    v["state"]["waiting"]["reason"] = json!("PodInitializing");
                }
                v
            })
            .collect();
        let init_statuses: Vec<Value> = self
            .init
            .iter()
            .enumerate()
            .map(|(i, c)| {
                let mut v = Self::container_status(c, &self.cid_scheme, Role::Init);
                if !c.sidecar {
                    v["ready"] = json!(c.done);
                }
                if c.id.is_none()
                    && v["state"]["waiting"]["reason"] == "ContainerCreating"
                    && self.init[..i].iter().any(|p| !p.done)
                {
                    v["state"]["waiting"]["reason"] = json!("PodInitializing");
                }
                v
            })
            .collect();
        let eph_statuses: Vec<Value> = self
            .ephemeral
            .iter()
            .map(|c| Self::ephemeral_status(c, &self.cid_scheme))
            .collect();
        let incomplete = self
            .init
            .iter()
            .filter(|c| {
                if c.sidecar {
                    !(c.done && c.has_started())
                } else {
                    !c.done
                }
            })
            .map(|c| c.name())
            .collect::<Vec<_>>()
            .join(" ");
        let incomplete_msg = format!("containers with incomplete status: [{incomplete}]");
        let (pod_ip, pod_ip6) = match self.pod_ip() {
            ip if !ip.is_empty() => (ip, self.pod_ip6()),
            _ if self.cid_scheme == "native" => self
                .init
                .iter()
                .chain(self.main.iter())
                .chain(self.ephemeral.iter())
                .find_map(|c| {
                    c.info
                        .as_ref()
                        .filter(|i| !i.ip.is_empty())
                        .map(|i| (i.ip.clone(), i.ip6.clone()))
                })
                .unwrap_or_default(),
            _ => (String::new(), String::new()),
        };
        let host_ips = self.host_ips();
        let uid = self.uid.clone();
        let resize_error = self.main.iter().chain(&self.init).find_map(|c| {
            match &c.resize_retry.as_deref()?.failure {
                ResizeFailure::Verification(message) | ResizeFailure::Update(message) => {
                    Some(message.as_str())
                }
                ResizeFailure::Realign(_) => None,
            }
        });
        let observed_generation = self.pod["metadata"]["generation"]
            .as_i64()
            .unwrap_or_default();
        let updated = util::update(&self.sh.store, &self.key, |p| {
            if util::uid(p) != uid {
                return false;
            }
            let before = p["status"].clone();
            if !p["status"].is_object() {
                p["status"] = json!({});
            }
            let st = &mut p["status"];
            st["phase"] = json!(phase);
            st["observedGeneration"] = json!(observed_generation);
            if !host_ips.is_empty() {
                st["hostIP"] = json!(host_ips[0]);
                if host_ips.len() == 2 {
                    st["hostIPs"] = json!([{"ip": host_ips[0]}, {"ip": host_ips[1]}]);
                } else {
                    st["hostIPs"] = json!([{"ip": host_ips[0]}]);
                }
            }
            if pod_ip.is_empty() {
                if let Some(o) = st.as_object_mut() {
                    o.remove("podIP");
                    o.remove("podIPs");
                }
            } else {
                st["podIP"] = json!(pod_ip);
                st["podIPs"] = json!(pod_ips(&pod_ip, &pod_ip6));
            }
            if st["startTime"].is_null() {
                st["startTime"] = json!(util::now_rfc());
            }
            st["containerStatuses"] = json!(statuses);
            if !init_statuses.is_empty() {
                st["initContainerStatuses"] = json!(init_statuses);
            } else if st["initContainerStatuses"].is_array() {
                st["initContainerStatuses"] = json!([]);
            }
            if !eph_statuses.is_empty() {
                st["ephemeralContainerStatuses"] = json!(eph_statuses);
            } else if st["ephemeralContainerStatuses"].is_array() {
                st["ephemeralContainerStatuses"] = json!([]);
            }
            set_condition(p, "PodScheduled", true, "", "");
            if init_done || main_started {
                set_condition(p, "Initialized", true, "", "");
            } else {
                set_condition(
                    p,
                    "Initialized",
                    false,
                    "ContainersNotInitialized",
                    &incomplete_msg,
                );
            }
            let reason = if ready { "" } else { "ContainersNotReady" };
            set_condition(p, "ContainersReady", ready, reason, &msg);
            let unready_gates = p["spec"]["readinessGates"]
                .as_array()
                .filter(|_| ready)
                .into_iter()
                .flatten()
                .filter_map(|gate| gate["conditionType"].as_str())
                .filter(|ty| !util::condition(p, ty).is_some_and(|c| c["status"] == "True"))
                .collect::<Vec<_>>();
            if unready_gates.is_empty() {
                set_condition(p, "Ready", ready, reason, &msg);
            } else {
                let message = format!(
                    "pod readiness gates not ready: [{}]",
                    unready_gates.join(" ")
                );
                set_condition(p, "Ready", false, "ReadinessGatesNotReady", &message);
            }
            match resize_error {
                Some(message) => {
                    set_condition(p, "PodResizeInProgress", true, "Error", message);
                }
                None => util::clear_condition(p, "PodResizeInProgress"),
            }
            p["status"] != before
        });
        if updated.is_some() || matches!(phase, "Succeeded" | "Failed") {
            self.terminal = matches!(phase, "Succeeded" | "Failed");
        }
    }

    fn track_running(&mut self) {
        let started = !self.terminal
            && self
                .main
                .iter()
                .chain(self.init.iter())
                .chain(self.ephemeral.iter())
                .any(|c| c.id.is_some());
        if started && !critical_pod(&self.pod) && self.running_guard.is_none() {
            self.running_guard = self
                .sh
                .cfg
                .shutdown
                .as_ref()
                .map(|s| s.begin_running_regular());
        } else if !started && self.running_guard.is_some() {
            self.running_guard = None;
        }
    }

    async fn shutdown_stop(&mut self) {
        let critical = critical_pod(&self.pod);
        let grace = self.pod["spec"]["terminationGracePeriodSeconds"]
            .as_u64()
            .unwrap_or(30)
            .min(30);
        let shared_left = self
            .sh
            .cfg
            .shutdown
            .as_ref()
            .and_then(|s| s.phase_remaining(critical))
            .unwrap_or_default();
        let mut left = shared_left.min(Duration::from_secs(grace));
        let rt = self.sh.rt.clone();
        let mut ids: Vec<(String, String)> = self
            .main
            .iter()
            .chain(self.init.iter().rev())
            .chain(self.ephemeral.iter())
            .filter_map(|c| Some((c.id.clone()?, c.name().to_string())))
            .collect();
        if let Ok(list) = rt.list().await {
            for c in list.into_iter().filter(is_managed) {
                if c.labels.get("krab.io/uid") == Some(&self.uid)
                    && !ids.iter().any(|(id, _)| *id == c.id)
                {
                    let n = c
                        .labels
                        .get("krab.io/container")
                        .cloned()
                        .unwrap_or_default();
                    ids.push((c.id, n));
                }
            }
        }
        for (id, cname) in ids {
            let hook = self.prestop_hook(&cname);
            if !left.is_zero()
                && let Some((role, idx)) = hook
                && let Ok(Err(e)) =
                    tokio::time::timeout(left, self.run_hook(role, idx, "preStop", left)).await
            {
                eprintln!("krab: preStop hook failed for container {cname}: {e}");
                self.event("FailedPreStopHook", "PreStopHook failed", true);
            }
            self.event("Killing", &format!("Stopping container {cname}"), false);
            let _ = rt.stop(&id, left.as_secs()).await;
            if let Some((role, idx)) = self.slot_of(&cname) {
                self.refresh(role, idx).await;
                let name = rt.name().to_string();
                self.slot(role, idx).last_term = self.slot(role, idx).terminated(&name);
            }
            let _ = rt.remove(&id, true).await;
            left = self
                .sh
                .cfg
                .shutdown
                .as_ref()
                .and_then(|s| s.phase_remaining(critical))
                .unwrap_or_default()
                .min(Duration::from_secs(grace));
        }
        let message = "node is shutting down";
        let terms = self.terminations();
        util::update(&self.sh.store, &self.key, |p| {
            if uid(p) != self.uid || s(p, "/status/phase") == "Failed" {
                return false;
            }
            p["status"]["phase"] = json!("Failed");
            set_condition(p, "Ready", false, "NodeShutdown", message);
            set_condition(p, "ContainersReady", false, "NodeShutdown", message);
            Self::patch_terminated(p, &terms);
            true
        });
    }

    async fn teardown(&mut self, finalize: bool) {
        let rt = self.sh.rt.clone();
        let grace = self.pod["metadata"]["deletionGracePeriodSeconds"]
            .as_u64()
            .or_else(|| self.pod["spec"]["terminationGracePeriodSeconds"].as_u64())
            .unwrap_or(30);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(grace);
        let mut ids: Vec<(String, String)> = self
            .main
            .iter()
            .chain(self.init.iter().rev())
            .chain(self.ephemeral.iter())
            .filter_map(|c| Some((c.id.clone()?, c.name().to_string())))
            .collect();
        if let Ok(list) = rt.list().await {
            for c in list.into_iter().filter(is_managed) {
                if c.labels.get("krab.io/uid") == Some(&self.uid)
                    && !ids.iter().any(|(id, _)| *id == c.id)
                {
                    let n = c
                        .labels
                        .get("krab.io/container")
                        .cloned()
                        .unwrap_or_default();
                    ids.push((c.id, n));
                }
            }
        }
        for (id, cname) in ids {
            if finalize && let Some((role, idx)) = self.prestop_hook(&cname) {
                let left = deadline.saturating_duration_since(tokio::time::Instant::now());
                if !left.is_zero()
                    && let Ok(Err(e)) =
                        tokio::time::timeout(left, self.run_hook(role, idx, "preStop", left)).await
                {
                    eprintln!("krab: preStop hook failed for container {cname}: {e}");
                    self.event("FailedPreStopHook", "PreStopHook failed", true);
                }
            }
            self.event("Killing", &format!("Stopping container {cname}"), false);
            let left = deadline
                .saturating_duration_since(tokio::time::Instant::now())
                .as_secs()
                .max(2);
            let _ = rt.stop(&id, left).await;
            let _ = rt.remove(&id, true).await;
        }
        self.remove_volumes().await;
        if finalize
            && util::get(&self.sh.store, &self.key)
                .is_some_and(|p| uid(&p) == self.uid && terminating(&p))
        {
            util::delete(&self.sh.store, &self.key);
        }
    }
}

async fn memory_tmpfs_missing(pod: &Value, volume_root: &Path) -> bool {
    let Some(volumes) = pod["spec"]["volumes"].as_array() else {
        return false;
    };
    if !volumes.iter().any(|v| s(v, "/emptyDir/medium") == "Memory") {
        return false;
    }
    let root = volume_root.join(uid(pod)).join(MEMORY_EMPTY_DIR);
    let targets: Vec<PathBuf> = volumes
        .iter()
        .filter(|v| s(v, "/emptyDir/medium") == "Memory")
        .map(|v| root.join(s(v, "/name").replace('-', "_")))
        .collect();
    tokio::task::spawn_blocking(move || {
        targets
            .iter()
            .any(|t| !krab_runtime::subpath::tmpfs_mounted(t))
    })
    .await
    .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::time::Instant;

    #[test]
    fn term_log_path_rejects_names_outside_dns_labels() {
        assert_eq!(
            term_path(Path::new("/v"), "u-1", "c-1"),
            Some(PathBuf::from("/v/u-1/termlog/c-1"))
        );
        for bad in ["../evil", "a/b", "", "C", "a b", "."] {
            assert!(
                term_path(Path::new("/v"), "u-1", bad).is_none(),
                "{bad:?} accepted"
            );
        }
    }

    #[test]
    fn configured_cpu_quota_applies_the_kubelet_minimum_to_sub_milli() {
        let quota = |q: &str| configured_cpu_quota(&json!({"resources": {"limits": {"cpu": q}}}));
        assert_eq!(quota("1001m"), Some(100_100));
        assert_eq!(quota("750m"), Some(75_000));
        assert_eq!(quota("500u"), Some(1_000));
    }

    #[test]
    fn service_env_hold_waits_for_the_kubernetes_service() {
        let t0 = Instant::now();
        let mut hold = None;
        assert!(!service_env_wait(&mut hold, false, false, t0));
        assert!(!service_env_wait(&mut hold, true, true, t0));
        assert!(service_env_wait(&mut hold, true, false, t0));
        assert!(service_env_wait(
            &mut hold,
            true,
            false,
            t0 + Duration::from_secs(30)
        ));
        assert!(!service_env_wait(
            &mut hold,
            true,
            false,
            t0 + Duration::from_secs(61)
        ));
        let mut hold = Some(t0);
        assert!(!service_env_wait(&mut hold, true, true, t0));
        assert!(hold.is_none());
    }

    #[tokio::test]
    async fn host_network_probes_reach_the_host_address_when_the_container_has_no_ip() {
        let rt = Arc::new(crate::fake::Fake::default());
        let sh = Arc::new(Shared {
            store: krab_store::MemStore::new(1 << 20, 16),
            rt: rt.clone(),
            rec: Arc::new(crate::Recorder::default()),
            cfg: super::super::Config::new("node"),
            net: tokio::sync::Mutex::new(false),
        });
        util::create(
            &sh.store,
            "nodes/node",
            json!({"metadata":{"name":"node"}, "status":{"addresses":
                [{"type":"InternalIP","address":"10.0.0.5"}]}}),
        );
        let pod = json!({
            "metadata":{"namespace":"default", "name":"p", "uid":"u1"},
            "spec":{"hostNetwork":true,
                "containers":[{"name":"app","image":"app:1"}]}
        });
        let worker = Worker::new(sh, "pods/default/p".into(), pod);
        let probe = json!({"httpGet":{"path":"/x", "port":80}});
        assert_eq!(worker.probe_target(&probe, "").await.unwrap(), "10.0.0.5");
    }

    #[tokio::test]
    async fn a_sidecar_only_pod_publishes_the_shared_ip_under_native_only() {
        for (scheme, published) in [("native", true), ("fake", false)] {
            let rt = Arc::new(crate::fake::Fake::default());
            let sh = Arc::new(Shared {
                store: krab_store::MemStore::new(1 << 20, 16),
                rt: rt.clone(),
                rec: Arc::new(crate::Recorder::default()),
                cfg: super::super::Config::new("node"),
                net: tokio::sync::Mutex::new(false),
            });
            let key = "pods/default/p";
            let pod = json!({
                "metadata":{"namespace":"default", "name":"p", "uid":"u1"},
                "spec":{"enableServiceLinks":false, "restartPolicy":"Always",
                    "initContainers":[{"name":"sc","image":"side:1","restartPolicy":"Always"}],
                    "containers":[{"name":"app","image":"app:1"}]}
            });
            util::create(&sh.store, key, pod.clone());
            let mut worker = Worker::new(sh.clone(), key.into(), pod);
            worker.cid_scheme = scheme.into();
            worker.init[0].id = Some("sc1".into());
            worker.init[0].info = Some(ContainerInfo {
                id: "sc1".into(),
                state: "running".into(),
                ip: "10.42.0.7".into(),
                ip6: "fd00:10:244::7".into(),
                ..Default::default()
            });
            worker.write_status();
            let status = util::get(&sh.store, key).unwrap()["status"].clone();
            if published {
                assert_eq!(status["podIP"], "10.42.0.7", "{scheme}");
                assert_eq!(
                    status["podIPs"],
                    json!([{"ip": "10.42.0.7"}, {"ip": "fd00:10:244::7"}]),
                    "{scheme}"
                );
            } else {
                assert!(status["podIP"].is_null(), "{scheme}");
                assert!(status["podIPs"].is_null(), "{scheme}");
            }
        }
    }

    #[tokio::test]
    async fn a_pod_status_publishes_the_node_host_ips_like_the_kubelet() {
        let rt = Arc::new(crate::fake::Fake::default());
        let sh = Arc::new(Shared {
            store: krab_store::MemStore::new(1 << 20, 16),
            rt: rt.clone(),
            rec: Arc::new(crate::Recorder::default()),
            cfg: super::super::Config::new("node"),
            net: tokio::sync::Mutex::new(false),
        });
        util::create(
            &sh.store,
            "nodes/node",
            json!({"metadata":{"name":"node"}, "status":{"addresses":
                [{"type":"ExternalIP","address":"203.0.113.9"},
                 {"type":"InternalIP","address":"not-an-ip"},
                 {"type":"InternalIP","address":"10.0.0.5"},
                 {"type":"InternalIP","address":"fd00::5"}]}}),
        );
        let key = "pods/default/p";
        let pod = json!({
            "metadata":{"namespace":"default", "name":"p", "uid":"u1"},
            "spec":{"enableServiceLinks":false, "containers":[{"name":"app","image":"app:1"}]}
        });
        util::create(&sh.store, key, pod.clone());
        let mut worker = Worker::new(sh.clone(), key.into(), pod);
        worker.write_status();
        let status = util::get(&sh.store, key).unwrap()["status"].clone();
        assert_eq!(status["hostIP"], "10.0.0.5");
        assert_eq!(
            status["hostIPs"],
            json!([{"ip": "10.0.0.5"}, {"ip": "fd00::5"}])
        );
        util::update(&sh.store, "nodes/node", |n| {
            n["status"]["addresses"] = json!([{"type":"InternalIP","address":"10.0.0.5"},
                       {"type":"InternalIP","address":"fd00::5"}]);
            true
        });
        worker.write_status();
        let status = util::get(&sh.store, key).unwrap()["status"].clone();
        assert_eq!(status["hostIP"], "10.0.0.5");
        assert_eq!(
            status["hostIPs"],
            json!([{"ip": "10.0.0.5"}, {"ip": "fd00::5"}])
        );
        util::update(&sh.store, "nodes/node", |n| {
            n["status"]["addresses"] = json!([{"type":"InternalIP","address":"10.0.0.5"},
                       {"type":"ExternalIP","address":"203.0.113.9"}]);
            true
        });
        worker.write_status();
        let status = util::get(&sh.store, key).unwrap()["status"].clone();
        assert_eq!(status["hostIP"], "10.0.0.5");
        assert_eq!(status["hostIPs"], json!([{"ip": "10.0.0.5"}]));
    }

    #[tokio::test]
    async fn node_host_ips_canonicalise_ipv4_mapped_addresses_like_the_kubelet() {
        let rt = Arc::new(crate::fake::Fake::default());
        let sh = Arc::new(Shared {
            store: krab_store::MemStore::new(1 << 20, 16),
            rt: rt.clone(),
            rec: Arc::new(crate::Recorder::default()),
            cfg: super::super::Config::new("node"),
            net: tokio::sync::Mutex::new(false),
        });
        util::create(
            &sh.store,
            "nodes/node",
            json!({"metadata":{"name":"node"}, "status":{"addresses":
                [{"type":"InternalIP","address":"::ffff:10.0.0.5"}]}}),
        );
        let key = "pods/default/p";
        let pod = json!({
            "metadata":{"namespace":"default", "name":"p", "uid":"u1"},
            "spec":{"enableServiceLinks":false, "containers":[{"name":"app","image":"app:1"}]}
        });
        util::create(&sh.store, key, pod.clone());
        let mut worker = Worker::new(sh.clone(), key.into(), pod);
        worker.write_status();
        let status = util::get(&sh.store, key).unwrap()["status"].clone();
        assert_eq!(status["hostIP"], "10.0.0.5");
        assert_eq!(status["hostIPs"], json!([{"ip": "10.0.0.5"}]));
        util::update(&sh.store, "nodes/node", |n| {
            n["status"]["addresses"] = json!([{"type":"InternalIP","address":"10.0.0.5"},
                       {"type":"InternalIP","address":"::ffff:10.0.0.6"}]);
            true
        });
        worker.write_status();
        let status = util::get(&sh.store, key).unwrap()["status"].clone();
        assert_eq!(status["hostIPs"], json!([{"ip": "10.0.0.5"}]));
        util::update(&sh.store, "nodes/node", |n| {
            n["status"]["addresses"] = json!([{"type":"InternalIP","address":"::ffff:10.0.0.5"},
                       {"type":"InternalIP","address":"fd00::5"}]);
            true
        });
        worker.write_status();
        let status = util::get(&sh.store, key).unwrap()["status"].clone();
        assert_eq!(status["hostIP"], "10.0.0.5");
        assert_eq!(
            status["hostIPs"],
            json!([{"ip": "10.0.0.5"}, {"ip": "fd00::5"}])
        );
    }

    #[tokio::test]
    async fn restarted_running_container_reports_readiness_in_the_same_status() {
        for (probe, started, ready) in [
            ("", true, true),
            ("readinessProbe", true, false),
            ("startupProbe", false, false),
        ] {
            let rt = Arc::new(crate::fake::Fake::default());
            let sh = Arc::new(Shared {
                store: krab_store::MemStore::new(1 << 20, 16),
                rt: rt.clone(),
                rec: Arc::new(crate::Recorder::default()),
                cfg: super::super::Config::new("node"),
                net: tokio::sync::Mutex::new(false),
            });
            let mut app = json!({"name":"app", "image":"app:1"});
            if !probe.is_empty() {
                app[probe] = json!({"exec":{"command":["true"]}});
            }
            let key = "pods/default/p";
            let pod = json!({
                "metadata":{"namespace":"default", "name":"p", "uid":"u1"},
                "spec":{"enableServiceLinks":false, "restartPolicy":"Always", "containers":[app]}
            });
            util::create(&sh.store, key, pod.clone());
            let mut worker = Worker::new(sh.clone(), key.into(), pod);
            worker.adopted = true;
            rt.st.lock().unwrap().containers.insert(
                "c1".into(),
                ContainerInfo {
                    id: "c1".into(),
                    state: "exited".into(),
                    ..Default::default()
                },
            );
            worker.main[0].id = Some("c1".into());
            worker.main[0].restarts = 1;
            worker.main[0].next_start = Some(Instant::now());

            worker.sync().await;

            let current = util::get(&sh.store, key).unwrap();
            let status = &current["status"];
            let container = &status["containerStatuses"][0];
            assert_eq!(status["phase"], "Running", "{probe}");
            assert_eq!(container["restartCount"], 2, "{probe}");
            assert!(container["state"]["running"].is_object(), "{probe}");
            assert_eq!(container["ready"], ready, "{probe}");
            assert_eq!(container["started"], started, "{probe}");
            for kind in ["Ready", "ContainersReady"] {
                let condition = status["conditions"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|c| c["type"] == kind)
                    .unwrap();
                assert_eq!(
                    condition["status"],
                    if ready { "True" } else { "False" },
                    "{probe} {kind}"
                );
            }
        }
    }

    #[tokio::test]
    async fn a_probe_kill_honours_the_probe_grace_period_override() {
        for (field, probe_grace, want) in [
            ("livenessProbe", Some(5), 5),
            ("startupProbe", Some(5), 5),
            ("livenessProbe", None, 500),
        ] {
            let rt = Arc::new(crate::fake::Fake::default());
            let sh = Arc::new(Shared {
                store: krab_store::MemStore::new(1 << 20, 16),
                rt: rt.clone(),
                rec: Arc::new(crate::Recorder::default()),
                cfg: super::super::Config::new("node"),
                net: tokio::sync::Mutex::new(false),
            });
            let mut probe = json!({
                "exec": {"command": ["cat", "/tmp/startup"]},
                "failureThreshold": 1
            });
            if let Some(g) = probe_grace {
                probe["terminationGracePeriodSeconds"] = json!(g);
            }
            let app = json!({"name": "app", "image": "app:1", field: probe});
            let pod = json!({
                "metadata": {"namespace": "default", "name": "p", "uid": "u1"},
                "spec": {
                    "enableServiceLinks": false,
                    "restartPolicy": "Always",
                    "terminationGracePeriodSeconds": 500,
                    "containers": [app]
                }
            });
            let key = "pods/default/p";
            util::create(&sh.store, key, pod.clone());
            let mut worker = Worker::new(sh.clone(), key.into(), pod);
            rt.set_exec("app", 1);
            rt.st.lock().unwrap().containers.insert(
                "c1".into(),
                ContainerInfo {
                    id: "c1".into(),
                    name: "app".into(),
                    state: "running".into(),
                    ..Default::default()
                },
            );
            worker.main[0].id = Some("c1".into());

            worker.sync().await;

            assert_eq!(
                rt.st.lock().unwrap().stop_timeouts.as_slice(),
                [("c1".to_string(), want)],
                "{field} with probe grace {probe_grace:?}"
            );
            let status = util::get(&sh.store, key).unwrap()["status"].clone();
            assert_eq!(status["containerStatuses"][0]["restartCount"], 1);
        }
    }

    fn sidecar_shared() -> (Arc<crate::fake::Fake>, Arc<Shared<crate::fake::Fake>>) {
        let rt = Arc::new(crate::fake::Fake::default());
        let sh = Arc::new(Shared {
            store: krab_store::MemStore::new(1 << 20, 16),
            rt: rt.clone(),
            rec: Arc::new(crate::Recorder::default()),
            cfg: super::super::Config::new("node"),
            net: tokio::sync::Mutex::new(false),
        });
        (rt, sh)
    }

    fn running_sidecar(rt: &Arc<crate::fake::Fake>, worker: &mut Worker<crate::fake::Fake>) {
        rt.st.lock().unwrap().containers.insert(
            "c1".into(),
            ContainerInfo {
                id: "c1".into(),
                name: "web".into(),
                state: "running".into(),
                ..Default::default()
            },
        );
        worker.init[0].id = Some("c1".into());
    }

    #[tokio::test]
    async fn a_sidecar_kill_honours_the_probe_grace_period_override() {
        for (field, probe_grace, want, started_after_kill) in [
            ("livenessProbe", Some(5), 5, true),
            ("startupProbe", Some(5), 5, false),
            ("livenessProbe", None, 500, true),
        ] {
            let (rt, sh) = sidecar_shared();
            let mut probe = json!({
                "exec": {"command": ["/bin/false"]},
                "failureThreshold": 1
            });
            if let Some(g) = probe_grace {
                probe["terminationGracePeriodSeconds"] = json!(g);
            }
            let sidecar = json!({
                "name": "web", "image": "web:1", "restartPolicy": "Always", field: probe
            });
            let pod = json!({
                "metadata": {"namespace": "default", "name": "p", "uid": "u1"},
                "spec": {
                    "enableServiceLinks": false,
                    "restartPolicy": "Always",
                    "terminationGracePeriodSeconds": 500,
                    "initContainers": [sidecar],
                    "containers": [{"name": "app", "image": "app:1"}]
                }
            });
            let key = "pods/default/p";
            util::create(&sh.store, key, pod.clone());
            let mut worker = Worker::new(sh.clone(), key.into(), pod);
            running_sidecar(&rt, &mut worker);
            rt.set_exec("web", 1);

            worker.sync().await;

            assert_eq!(
                rt.st.lock().unwrap().stop_timeouts.as_slice(),
                [("c1".to_string(), want)],
                "{field} with probe grace {probe_grace:?}"
            );
            let status = util::get(&sh.store, key).unwrap()["status"].clone();
            assert_eq!(
                status["initContainerStatuses"][0]["restartCount"], 1,
                "{field} with probe grace {probe_grace:?}"
            );
            assert_eq!(
                status["initContainerStatuses"][0]["started"], started_after_kill,
                "{field}: a restarted container without a startup probe is started while running"
            );
            assert_eq!(status["conditions"][1]["type"], "Initialized");
            assert_eq!(
                status["conditions"][1]["status"],
                if started_after_kill { "True" } else { "False" },
                "{field}: Initialized follows the sidecar started report while the app gate is shut"
            );
            assert!(!status["initContainerStatuses"][0]["containerID"].is_null());
            assert!(
                status["containerStatuses"][0].get("containerID").is_none(),
                "{field}: the app container must stay behind the gate"
            );
            assert_eq!(rt.st.lock().unwrap().containers.len(), 1);
        }
    }

    #[tokio::test]
    async fn a_failing_sidecar_startup_probe_gates_the_app_until_it_passes() {
        let (rt, sh) = sidecar_shared();
        let sidecar = json!({
            "name": "web",
            "image": "web:1",
            "restartPolicy": "Always",
            "startupProbe": {
                "exec": {"command": ["/bin/false"]},
                "failureThreshold": 2,
                "periodSeconds": 1
            }
        });
        let pod = json!({
            "metadata": {"namespace": "default", "name": "p", "uid": "u1"},
            "spec": {
                "enableServiceLinks": false,
                "restartPolicy": "Always",
                "initContainers": [sidecar],
                "containers": [{"name": "app", "image": "app:1"}]
            }
        });
        let key = "pods/default/p";
        util::create(&sh.store, key, pod.clone());
        let mut worker = Worker::new(sh.clone(), key.into(), pod);
        running_sidecar(&rt, &mut worker);
        rt.set_exec("web", 1);

        worker.sync().await;

        let status = util::get(&sh.store, key).unwrap()["status"].clone();
        assert_eq!(status["initContainerStatuses"][0]["started"], false);
        assert_eq!(status["initContainerStatuses"][0]["restartCount"], 0);
        assert!(rt.st.lock().unwrap().stop_timeouts.is_empty());
        assert_eq!(rt.st.lock().unwrap().containers.len(), 1);

        rt.set_exec("web", 0);
        worker.init[0].next_probe[Kind::Startup as usize] = Some(Instant::now());
        worker.sync().await;

        let status = util::get(&sh.store, key).unwrap()["status"].clone();
        assert_eq!(status["initContainerStatuses"][0]["started"], true);
        assert_eq!(status["initContainerStatuses"][0]["ready"], true);
        assert!(!status["containerStatuses"][0]["containerID"].is_null());
        assert_eq!(rt.st.lock().unwrap().containers.len(), 2);
    }

    #[tokio::test]
    async fn a_sidecar_without_probes_starts_ready_and_gates_nothing() {
        let (rt, sh) = sidecar_shared();
        let sidecar = json!({"name": "web", "image": "web:1", "restartPolicy": "Always"});
        let pod = json!({
            "metadata": {"namespace": "default", "name": "p", "uid": "u1"},
            "spec": {
                "enableServiceLinks": false,
                "restartPolicy": "Always",
                "initContainers": [sidecar],
                "containers": [{"name": "app", "image": "app:1"}]
            }
        });
        let key = "pods/default/p";
        util::create(&sh.store, key, pod.clone());
        let mut worker = Worker::new(sh.clone(), key.into(), pod);
        running_sidecar(&rt, &mut worker);

        worker.sync().await;

        let status = util::get(&sh.store, key).unwrap()["status"].clone();
        assert_eq!(status["initContainerStatuses"][0]["started"], true);
        assert_eq!(status["initContainerStatuses"][0]["ready"], true);
        assert!(!status["containerStatuses"][0]["containerID"].is_null());
        assert_eq!(rt.st.lock().unwrap().containers.len(), 2);
        assert!(rt.st.lock().unwrap().stop_timeouts.is_empty());
    }

    #[tokio::test]
    async fn a_restarted_sidecar_reports_readiness_in_the_same_status() {
        for (probe, ready, started) in [
            ("", true, true),
            ("readinessProbe", false, true),
            ("startupProbe", false, false),
        ] {
            let (rt, sh) = sidecar_shared();
            let mut sidecar = json!({"name": "web", "image": "web:1", "restartPolicy": "Always"});
            if !probe.is_empty() {
                sidecar[probe] = json!({"exec": {"command": ["true"]}});
            }
            let pod = json!({
                "metadata": {"namespace": "default", "name": "p", "uid": "u1"},
                "spec": {
                    "enableServiceLinks": false,
                    "restartPolicy": "Always",
                    "initContainers": [sidecar],
                    "containers": [{"name": "app", "image": "app:1"}]
                }
            });
            let key = "pods/default/p";
            util::create(&sh.store, key, pod.clone());
            let mut worker = Worker::new(sh.clone(), key.into(), pod);
            worker.adopted = true;
            running_sidecar(&rt, &mut worker);

            worker.sync().await;
            let first = util::get(&sh.store, key).unwrap()["status"].clone();
            assert_eq!(first["initContainerStatuses"][0]["ready"], true, "{probe}");

            rt.st
                .lock()
                .unwrap()
                .containers
                .get_mut("c1")
                .unwrap()
                .state = "exited".into();
            worker.init[0].next_start = Some(Instant::now());
            worker.sync().await;

            let status = util::get(&sh.store, key).unwrap()["status"].clone();
            let sidecar = &status["initContainerStatuses"][0];
            assert_eq!(status["phase"], "Running", "{probe}");
            assert_eq!(sidecar["restartCount"], 1, "{probe}");
            assert!(sidecar["state"]["running"].is_object(), "{probe}");
            assert_eq!(sidecar["ready"], ready, "{probe}");
            assert_eq!(sidecar["started"], started, "{probe}");
            let condition = status["conditions"]
                .as_array()
                .unwrap()
                .iter()
                .find(|c| c["type"] == "ContainersReady")
                .unwrap();
            assert_eq!(condition["status"] == "True", ready, "{probe}");
        }
    }

    #[tokio::test]
    async fn an_adopted_pod_with_a_restarting_sidecar_stays_running_and_initialized() {
        let (rt, sh) = sidecar_shared();
        let sidecar = json!({
            "name": "web",
            "image": "web:1",
            "restartPolicy": "Always",
            "startupProbe": {
                "exec": {"command": ["/bin/false"]},
                "failureThreshold": 2,
                "periodSeconds": 1
            }
        });
        let pod = json!({
            "metadata": {"namespace": "default", "name": "p", "uid": "u1"},
            "spec": {
                "enableServiceLinks": false,
                "restartPolicy": "Always",
                "initContainers": [sidecar],
                "containers": [{"name": "app", "image": "app:1"}]
            }
        });
        let key = "pods/default/p";
        util::create(&sh.store, key, pod.clone());
        let mut worker = Worker::new(sh.clone(), key.into(), pod);
        worker.adopted = true;
        running_sidecar(&rt, &mut worker);
        worker.init[0].done = true;
        let app = ContainerInfo {
            id: "c2".into(),
            name: "app".into(),
            state: "running".into(),
            ..Default::default()
        };
        rt.st
            .lock()
            .unwrap()
            .containers
            .insert("c2".into(), app.clone());
        worker.main[0].id = Some("c2".into());
        worker.main[0].info = Some(app);
        rt.set_exec("web", 1);

        worker.sync().await;

        let status = util::get(&sh.store, key).unwrap()["status"].clone();
        assert_eq!(
            status["phase"], "Running",
            "the adopted app keeps the phase"
        );
        assert_eq!(status["initContainerStatuses"][0]["started"], false);
        assert_eq!(status["initContainerStatuses"][0]["ready"], false);
        assert!(status["containerStatuses"][0]["state"]["running"].is_object());
        assert_eq!(status["containerStatuses"][0]["ready"], true);
        let condition = |kind: &str| {
            status["conditions"]
                .as_array()
                .unwrap()
                .iter()
                .find(|c| c["type"] == kind)
                .unwrap()["status"]
                .clone()
        };
        assert_eq!(condition("Initialized"), "True", "the app already started");
        assert_eq!(
            condition("ContainersReady"),
            "False",
            "the sidecar is not started yet"
        );
        assert_eq!(condition("Ready"), "False");

        rt.set_exec("web", 0);
        worker.init[0].next_probe[Kind::Startup as usize] = Some(Instant::now());
        worker.sync().await;

        let status = util::get(&sh.store, key).unwrap()["status"].clone();
        assert_eq!(status["initContainerStatuses"][0]["started"], true);
        assert_eq!(status["initContainerStatuses"][0]["ready"], true);
        assert_eq!(status["phase"], "Running");
        let condition = |kind: &str| {
            status["conditions"]
                .as_array()
                .unwrap()
                .iter()
                .find(|c| c["type"] == kind)
                .unwrap()["status"]
                .clone()
        };
        assert_eq!(condition("ContainersReady"), "True");
        assert_eq!(condition("Ready"), "True");
    }

    #[tokio::test]
    async fn an_adopted_created_only_container_waits_behind_the_sidecar_gate() {
        let (rt, sh) = sidecar_shared();
        let sidecar = json!({
            "name": "web",
            "image": "web:1",
            "restartPolicy": "Always",
            "startupProbe": {
                "exec": {"command": ["/bin/false"]},
                "failureThreshold": 2,
                "periodSeconds": 1
            }
        });
        let pod = json!({
            "metadata": {"namespace": "default", "name": "p", "uid": "u1"},
            "spec": {
                "enableServiceLinks": false,
                "restartPolicy": "Always",
                "initContainers": [sidecar],
                "containers": [{"name": "app", "image": "app:1"}]
            }
        });
        let key = "pods/default/p";
        util::create(&sh.store, key, pod.clone());
        let mut worker = Worker::new(sh.clone(), key.into(), pod);
        worker.adopted = true;
        running_sidecar(&rt, &mut worker);
        worker.init[0].done = true;
        let created = ContainerInfo {
            id: "c2".into(),
            name: "app".into(),
            state: "created".into(),
            ..Default::default()
        };
        rt.st
            .lock()
            .unwrap()
            .containers
            .insert("c2".into(), created.clone());
        worker.main[0].id = Some("c2".into());
        worker.main[0].info = Some(created);
        rt.set_exec("web", 1);

        worker.sync().await;

        let status = util::get(&sh.store, key).unwrap()["status"].clone();
        assert_eq!(status["phase"], "Pending", "the app never started");
        let app = &status["containerStatuses"][0];
        assert_eq!(app["state"]["waiting"]["reason"], "ContainerCreating");
        assert_eq!(app["started"], false);
        assert_eq!(app["restartCount"], 0);
        assert_eq!(status["initContainerStatuses"][0]["started"], false);
        let condition = |kind: &str| {
            status["conditions"]
                .as_array()
                .unwrap()
                .iter()
                .find(|c| c["type"] == kind)
                .unwrap()["status"]
                .clone()
        };
        assert_eq!(condition("Initialized"), "False");
        assert_eq!(condition("ContainersReady"), "False");

        rt.set_exec("web", 0);
        worker.init[0].next_probe[Kind::Startup as usize] = Some(Instant::now());
        worker.sync().await;
        worker.sync().await;

        let status = util::get(&sh.store, key).unwrap()["status"].clone();
        assert!(status["containerStatuses"][0]["state"]["running"].is_object());
        assert_eq!(status["phase"], "Running");
        let condition = |kind: &str| {
            status["conditions"]
                .as_array()
                .unwrap()
                .iter()
                .find(|c| c["type"] == kind)
                .unwrap()["status"]
                .clone()
        };
        assert_eq!(condition("Initialized"), "True");
        assert_eq!(condition("ContainersReady"), "True");
    }

    #[tokio::test]
    async fn adopting_a_created_only_container_with_changed_spec_is_not_a_restart() {
        let (rt, sh) = sidecar_shared();
        let pod = json!({
            "metadata": {"namespace": "default", "name": "p", "uid": "u1"},
            "spec": {
                "enableServiceLinks": false,
                "restartPolicy": "Always",
                "containers": [{"name": "app", "image": "app:2"}]
            }
        });
        util::create(&sh.store, "pods/default/p", pod.clone());
        let mut worker = Worker::new(sh.clone(), "pods/default/p".into(), pod);
        rt.st.lock().unwrap().containers.insert(
            "c1".into(),
            ContainerInfo {
                id: "c1".into(),
                name: "krab_default_p_app".into(),
                image: "app:1".into(),
                state: "created".into(),
                labels: [
                    ("krab.io/managed".into(), "true".into()),
                    ("krab.io/uid".into(), "u1".into()),
                    ("krab.io/container".into(), "app".into()),
                    (
                        SPEC_HASH.into(),
                        spec_hash(&json!({"name": "app", "image": "app:1"})),
                    ),
                ]
                .into(),
                ..Default::default()
            },
        );

        assert!(worker.adopt().await);

        assert_eq!(
            worker.main[0].restarts, 0,
            "a container that never started was not restarted"
        );
        assert!(worker.main[0].id.is_none());
        assert!(rt.st.lock().unwrap().containers.is_empty());
    }

    #[test]
    fn startup_status_uses_verified_container_resources_after_the_spec_changes() {
        let desired = json!({"name":"app", "resources":{
            "requests":{"cpu":"100m","memory":"32Mi"},
            "limits":{"cpu":"500m","memory":"64Mi"}
        }});
        let spec = ContainerSpec {
            cpu_shares: Some(102),
            nano_cpus: Some(500_000_000),
            memory_bytes: Some(64 << 20),
            ..Default::default()
        };
        let mut slot = CState::new(&desired);
        slot.id = Some("old".into());
        slot.info = Some(ContainerInfo {
            state: "running".into(),
            labels: [(
                STARTUP_RESOURCES.into(),
                startup_resources(&desired, &spec).to_string(),
            )]
            .into(),
            ..Default::default()
        });
        slot.spec["resources"]["requests"]["cpu"] = json!("250m");

        type NativeWorker = Worker<krab_runtime::native::Native>;
        assert!(NativeWorker::container_status(&slot, "native", Role::Main)["resources"].is_null());
        slot.startup_resources_verified = true;
        let status = NativeWorker::container_status(&slot, "native", Role::Main);
        assert_eq!(status["resources"], desired["resources"]);
        assert_eq!(
            status["allocatedResources"],
            desired["resources"]["requests"]
        );
    }

    #[test]
    fn resize_status_publishes_the_allocated_resources_verbatim() {
        let desired = json!({"name":"app", "resources":{
            "requests":{"cpu":"20m","memory":"35Mi","ephemeral-storage":"1"}
        }});
        let spec = ContainerSpec {
            cpu_shares: Some(20),
            ..Default::default()
        };
        let mut slot = CState::new(&desired);
        slot.id = Some("c1".into());
        slot.startup_resources_verified = true;
        slot.info = Some(ContainerInfo {
            state: "running".into(),
            labels: [(
                STARTUP_RESOURCES.into(),
                startup_resources(&desired, &spec).to_string(),
            )]
            .into(),
            ..Default::default()
        });
        type NativeWorker = Worker<krab_runtime::native::Native>;
        let status = NativeWorker::container_status(&slot, "native", Role::Main);
        assert_eq!(
            status["allocatedResources"],
            json!({"cpu":"20m","memory":"35Mi","ephemeral-storage":"1"})
        );
        assert_eq!(
            status["resources"]["requests"],
            json!({"cpu":"20m","memory":"35Mi","ephemeral-storage":"1"})
        );
    }

    #[test]
    fn startup_resources_gate_only_the_actuated_compute_entries() {
        let desired = json!({"name":"app", "resources":{
            "requests":{"cpu":"100m","ephemeral-storage":"5Mi"},
            "limits":{"memory":"64Mi","ephemeral-storage":"10Mi"}
        }});
        let spec = ContainerSpec {
            memory_bytes: Some(64 << 20),
            ..Default::default()
        };
        assert_eq!(
            startup_resources(&desired, &spec),
            json!({
                "requests": {"cpu":"100m","ephemeral-storage":"5Mi"},
                "limits": {"memory":"64Mi","ephemeral-storage":"10Mi"}
            })
        );
        let garbage = json!({"name":"app", "resources":{
            "requests":{"cpu":"nonsense","ephemeral-storage":"5Mi"}
        }});
        assert_eq!(
            startup_resources(&garbage, &ContainerSpec::default()),
            json!({"requests": {"ephemeral-storage":"5Mi"}})
        );
    }

    #[test]
    fn resize_in_place_stays_open_for_pods_with_other_requests() {
        let current = json!({"name":"app", "resources":{
            "requests":{"cpu":"20m","memory":"35Mi","ephemeral-storage":"1"}
        }});
        let raised = json!({"name":"app", "resources":{
            "requests":{"cpu":"40m","memory":"35Mi","ephemeral-storage":"1"}
        }});
        assert!(can_resize_in_place(&current, &raised));
        let grown_storage = json!({"name":"app", "resources":{
            "requests":{"cpu":"20m","memory":"35Mi","ephemeral-storage":"3"}
        }});
        assert!(!can_resize_in_place(&current, &grown_storage));
    }

    #[tokio::test]
    async fn startup_resources_are_rechecked_for_the_same_running_container() {
        let rt = Arc::new(crate::fake::Fake::default());
        let pod = json!({"metadata":{"uid":"u1"}, "spec":{"containers":[{"name":"app"}]}});
        let sh = Arc::new(Shared {
            store: krab_store::MemStore::new(1 << 20, 16),
            rt: rt.clone(),
            rec: Arc::new(crate::Recorder::default()),
            cfg: super::super::Config::new("node"),
            net: tokio::sync::Mutex::new(false),
        });
        let mut worker = Worker::new(sh, "pods/default/p".into(), pod);
        let info = ContainerInfo {
            id: "c1".into(),
            started_at: "2026-12-06T00:00:00Z".into(),
            pid: 123,
            state: "running".into(),
            labels: [(STARTUP_RESOURCES.into(), "{}".into())].into(),
            ..Default::default()
        };
        worker.main[0].id = Some(info.id.clone());
        rt.st
            .lock()
            .unwrap()
            .containers
            .insert(info.id.clone(), info);
        worker.refresh(Role::Main, 0).await;
        assert!(!worker.main[0].startup_resources_verified);

        rt.st.lock().unwrap().startup_resources_verified = true;
        worker.refresh(Role::Main, 0).await;
        assert!(worker.main[0].startup_resources_verified);
    }

    #[tokio::test]
    async fn running_containers_keep_probing_when_volume_setup_fails_after_a_restart() {
        let rt = Arc::new(crate::fake::Fake::default());
        let sh = Arc::new(Shared {
            store: krab_store::MemStore::new(1 << 20, 16),
            rt: rt.clone(),
            rec: Arc::new(crate::Recorder::default()),
            cfg: super::super::Config::new("node"),
            net: tokio::sync::Mutex::new(false),
        });
        let app = json!({"name":"app", "image":"app:1"});
        let pod = json!({
            "metadata":{"uid":"u1"},
            "spec":{
                "enableServiceLinks": false,
                "volumes":[{"name":"s","secret":{"secretName":"nope"}}],
                "containers":[app]
            }
        });
        let mut worker = Worker::new(sh.clone(), "pods/default/p".into(), pod);
        worker.adopted = true;
        let info = ContainerInfo {
            id: "c1".into(),
            state: "running".into(),
            started_at: "2026-12-06T00:00:00Z".into(),
            labels: [(SPEC_HASH.into(), spec_hash(&app))].into(),
            ..Default::default()
        };
        rt.st
            .lock()
            .unwrap()
            .containers
            .insert("c1".into(), info.clone());
        worker.main[0].id = Some("c1".into());
        worker.main[0].info = Some(info);
        worker.sync().await;
        assert!(worker.main[0].ready);
        assert_eq!(rt.count("create app"), 0);
        assert!(
            crate::util::list(&sh.store, "events/")
                .iter()
                .any(|(_, e)| { e["reason"].as_str() == Some("FailedMount") })
        );
    }

    #[tokio::test]
    async fn pod_without_running_containers_still_waits_for_volume_setup() {
        let rt = Arc::new(crate::fake::Fake::default());
        let sh = Arc::new(Shared {
            store: krab_store::MemStore::new(1 << 20, 16),
            rt: rt.clone(),
            rec: Arc::new(crate::Recorder::default()),
            cfg: super::super::Config::new("node"),
            net: tokio::sync::Mutex::new(false),
        });
        let pod = json!({
            "metadata":{"uid":"u1"},
            "spec":{
                "enableServiceLinks": false,
                "volumes":[{"name":"s","secret":{"secretName":"nope"}}],
                "containers":[{"name":"app", "image":"app:1"}]
            }
        });
        let mut worker = Worker::new(sh.clone(), "pods/default/p".into(), pod);
        worker.adopted = true;
        worker.sync().await;
        assert!(!worker.main[0].ready);
        assert_eq!(rt.count("create app"), 0);
        assert!(
            crate::util::list(&sh.store, "events/")
                .iter()
                .any(|(_, e)| { e["reason"].as_str() == Some("FailedMount") })
        );
    }

    #[tokio::test(start_paused = true)]
    async fn request_resize_keeps_the_running_container_and_restores_its_prior_spec() {
        let rt = Arc::new(crate::fake::Fake::default());
        let sh = Arc::new(Shared {
            store: krab_store::MemStore::new(1 << 20, 16),
            rt: rt.clone(),
            rec: Arc::new(crate::Recorder::default()),
            cfg: super::super::Config::new("node"),
            net: tokio::sync::Mutex::new(false),
        });
        let current = json!({"name":"app", "image":"app:1", "resources":{
            "requests":{"cpu":"100m", "memory":"32Mi"}, "limits":{"memory":"128Mi"}
        }});
        let mut desired = current.clone();
        desired["resources"]["requests"] = json!({"cpu":"750m", "memory":"64Mi"});
        let info = ContainerInfo {
            id: "c1".into(),
            state: "running".into(),
            labels: [
                (SPEC_HASH.into(), spec_hash(&current)),
                (STARTUP_RESOURCES.into(), current["resources"].to_string()),
            ]
            .into(),
            ..Default::default()
        };
        assert_eq!(
            applied_before_resize(&info, &desired),
            Some(current.clone())
        );
        let mut replaced = desired.clone();
        replaced["image"] = json!("app:2");
        assert!(applied_before_resize(&info, &replaced).is_none());
        replaced = desired.clone();
        replaced["resources"]["limits"]["memory"] = json!("256Mi");
        assert!(can_resize_in_place(&current, &replaced));
        replaced["resources"]["limits"]
            .as_object_mut()
            .unwrap()
            .remove("memory");
        assert!(!can_resize_in_place(&current, &replaced));
        let mut requires_restart = current.clone();
        requires_restart["resizePolicy"] =
            json!([{"resourceName":"memory","restartPolicy":"RestartContainer"}]);
        let mut new_request = requires_restart.clone();
        new_request["resources"]["requests"]["memory"] = json!("64Mi");
        assert!(!can_resize_in_place(&requires_restart, &new_request));

        let pod = json!({"metadata":{"uid":"u1"}, "spec":{"containers":[desired.clone()]}});
        let mut worker = Worker::new(sh, "pods/default/p".into(), pod);
        worker.cid_scheme = "native".into();
        worker.main[0].spec = current.clone();
        worker.main[0].id = Some(info.id.clone());
        worker.main[0].info = Some(info.clone());
        rt.st
            .lock()
            .unwrap()
            .containers
            .insert(info.id.clone(), info);
        assert!(worker.reconcile_spec(Role::Main, 0).await);
        assert_eq!(worker.main[0].spec, current);
        assert_eq!(worker.main[0].id.as_deref(), Some("c1"));

        tokio::time::sleep(RESIZE_RETRY_AFTER).await;
        rt.st.lock().unwrap().startup_resources_verified = true;
        assert!(worker.reconcile_spec(Role::Main, 0).await);
        assert_eq!(worker.main[0].spec, desired);
        let status =
            Worker::<crate::fake::Fake>::container_status(&worker.main[0], "native", Role::Main);
        assert_eq!(status["containerID"], "native://c1");
        assert_eq!(status["restartCount"], 0);
        assert_eq!(status["resources"], desired["resources"]);
        assert_eq!(rt.count("update_container_resources 768"), 1);
        assert_eq!(rt.count("stop"), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_in_place_resize_publishes_the_resize_error_condition() {
        let rt = Arc::new(crate::fake::Fake::default());
        let sh = Arc::new(Shared {
            store: krab_store::MemStore::new(1 << 20, 16),
            rt: rt.clone(),
            rec: Arc::new(crate::Recorder::default()),
            cfg: super::super::Config::new("node"),
            net: tokio::sync::Mutex::new(false),
        });
        let key = "pods/default/p";
        let current = json!({"name":"app", "image":"app:1", "resources":{
            "requests":{"cpu":"100m", "memory":"8Mi"}, "limits":{"memory":"32Mi"}
        }});
        let mut desired = current.clone();
        desired["resources"]["requests"]["memory"] = json!("10Ki");
        desired["resources"]["limits"]["memory"] = json!("10Ki");
        let info = ContainerInfo {
            id: "c1".into(),
            state: "running".into(),
            labels: [
                (SPEC_HASH.into(), spec_hash(&current)),
                (STARTUP_RESOURCES.into(), current["resources"].to_string()),
            ]
            .into(),
            ..Default::default()
        };
        let pod = json!({"metadata":{"namespace":"default","name":"p","uid":"u1"},
            "spec":{"containers":[desired.clone()]}});
        util::create(&sh.store, key, pod.clone());
        let mut worker = Worker::new(sh.clone(), key.into(), pod);
        worker.cid_scheme = "native".into();
        worker.main[0].spec = current.clone();
        worker.main[0].id = Some(info.id.clone());
        worker.main[0].info = Some(info.clone());
        rt.st
            .lock()
            .unwrap()
            .containers
            .insert(info.id.clone(), info);

        assert!(worker.reconcile_spec(Role::Main, 0).await);
        worker.write_status();
        let stored = util::get(&sh.store, key).unwrap();
        let condition = util::condition(&stored, "PodResizeInProgress").expect("condition");
        assert_eq!(condition["status"], "True");
        assert_eq!(condition["reason"], "Error");
        assert!(
            condition["message"]
                .as_str()
                .is_some_and(|m| m.contains("cannot resize container app")),
            "{condition}"
        );
        assert_eq!(worker.main[0].spec, current);
        assert_eq!(rt.count("stop"), 0);

        rt.st.lock().unwrap().startup_resources_verified = true;
        assert!(worker.reconcile_spec(Role::Main, 0).await);
        worker.write_status();
        let stored = util::get(&sh.store, key).unwrap();
        assert_eq!(worker.main[0].spec, current);
        assert!(util::condition(&stored, "PodResizeInProgress").is_some());
        tokio::time::sleep(RESIZE_RETRY_AFTER).await;
        assert!(worker.reconcile_spec(Role::Main, 0).await);
        worker.write_status();
        let stored = util::get(&sh.store, key).unwrap();
        assert!(util::condition(&stored, "PodResizeInProgress").is_none());
        assert_eq!(worker.main[0].spec, desired);
    }

    #[tokio::test(start_paused = true)]
    async fn repeated_resize_failures_keep_the_first_message_and_one_event() {
        let rt = Arc::new(crate::fake::Fake::default());
        let sh = Arc::new(Shared {
            store: krab_store::MemStore::new(1 << 20, 16),
            rt: rt.clone(),
            rec: Arc::new(crate::Recorder::default()),
            cfg: super::super::Config::new("node"),
            net: tokio::sync::Mutex::new(false),
        });
        let key = "pods/default/p";
        let current = json!({"name":"app", "image":"app:1", "resources":{
            "requests":{"cpu":"100m", "memory":"8Mi"}, "limits":{"memory":"32Mi"}
        }});
        let mut desired = current.clone();
        desired["resources"]["requests"]["memory"] = json!("10Ki");
        desired["resources"]["limits"]["memory"] = json!("10Ki");
        let info = ContainerInfo {
            id: "c1".into(),
            state: "running".into(),
            labels: [
                (SPEC_HASH.into(), spec_hash(&current)),
                (STARTUP_RESOURCES.into(), current["resources"].to_string()),
            ]
            .into(),
            ..Default::default()
        };
        let pod = json!({"metadata":{"namespace":"default","name":"p","uid":"u1"},
            "spec":{"containers":[desired.clone()]}});
        util::create(&sh.store, key, pod.clone());
        let mut worker = Worker::new(sh.clone(), key.into(), pod);
        worker.cid_scheme = "native".into();
        worker.main[0].spec = current.clone();
        worker.main[0].id = Some(info.id.clone());
        worker.main[0].info = Some(info.clone());
        rt.st
            .lock()
            .unwrap()
            .containers
            .insert(info.id.clone(), info);

        assert!(worker.reconcile_spec(Role::Main, 0).await);
        worker.write_status();
        let stored = util::get(&sh.store, key).unwrap();
        let first =
            util::condition(&stored, "PodResizeInProgress").expect("condition")["message"].clone();
        assert!(
            first.as_str().is_some_and(|m| m.contains("attempt 1")),
            "{first}"
        );

        assert!(worker.reconcile_spec(Role::Main, 0).await);
        worker.write_status();
        assert_eq!(rt.st.lock().unwrap().resize_fails, 1);
        let stored = util::get(&sh.store, key).unwrap();
        assert_eq!(
            util::condition(&stored, "PodResizeInProgress").expect("condition")["message"],
            first
        );

        tokio::time::sleep(RESIZE_RETRY_AFTER).await;
        assert!(worker.reconcile_spec(Role::Main, 0).await);
        worker.write_status();
        assert_eq!(rt.st.lock().unwrap().resize_fails, 2);
        let stored = util::get(&sh.store, key).unwrap();
        let condition = util::condition(&stored, "PodResizeInProgress").expect("condition");
        assert_eq!(condition["message"], first);
        assert_eq!(worker.main[0].spec, current);
        let events = crate::util::list(&sh.store, "events/");
        let resize_events: Vec<&Value> = events
            .iter()
            .filter(|(_, e)| e["reason"] == "FailedResize")
            .map(|(_, e)| e)
            .collect();
        assert_eq!(resize_events.len(), 1, "{resize_events:?}");
        assert_eq!(resize_events[0]["count"], 2);
    }

    #[tokio::test(start_paused = true)]
    async fn a_rolled_back_resize_clears_the_error_condition() {
        let rt = Arc::new(crate::fake::Fake::default());
        let sh = Arc::new(Shared {
            store: krab_store::MemStore::new(1 << 20, 16),
            rt: rt.clone(),
            rec: Arc::new(crate::Recorder::default()),
            cfg: super::super::Config::new("node"),
            net: tokio::sync::Mutex::new(false),
        });
        let key = "pods/default/p";
        let current = json!({"name":"app", "image":"app:1", "resources":{
            "requests":{"cpu":"100m", "memory":"8Mi"}, "limits":{"memory":"32Mi"}
        }});
        let mut desired = current.clone();
        desired["resources"]["requests"]["memory"] = json!("10Ki");
        desired["resources"]["limits"]["memory"] = json!("10Ki");
        let info = ContainerInfo {
            id: "c1".into(),
            state: "running".into(),
            labels: [
                (SPEC_HASH.into(), spec_hash(&current)),
                (STARTUP_RESOURCES.into(), current["resources"].to_string()),
            ]
            .into(),
            ..Default::default()
        };
        let pod = json!({"metadata":{"namespace":"default","name":"p","uid":"u1"},
            "spec":{"containers":[desired.clone()]}});
        util::create(&sh.store, key, pod.clone());
        let mut worker = Worker::new(sh.clone(), key.into(), pod);
        worker.cid_scheme = "native".into();
        worker.main[0].spec = current.clone();
        worker.main[0].id = Some(info.id.clone());
        worker.main[0].info = Some(info.clone());
        rt.st
            .lock()
            .unwrap()
            .containers
            .insert(info.id.clone(), info);

        assert!(worker.reconcile_spec(Role::Main, 0).await);
        worker.write_status();
        let stored = util::get(&sh.store, key).unwrap();
        assert!(util::condition(&stored, "PodResizeInProgress").is_some());
        assert!(worker.main[0].resize_retry.is_some());

        util::update(&sh.store, key, |p| {
            p["spec"]["containers"][0] = current.clone();
            true
        });
        worker.pod["spec"]["containers"][0] = current.clone();
        assert!(worker.reconcile_spec(Role::Main, 0).await);
        worker.write_status();
        let stored = util::get(&sh.store, key).unwrap();
        assert!(util::condition(&stored, "PodResizeInProgress").is_none());
        assert!(worker.main[0].resize_retry.is_none());
    }

    fn pod_with_two_pending_resizes() -> (Worker<crate::fake::Fake>, [Value; 2]) {
        let rt = Arc::new(crate::fake::Fake::default());
        let sh = Arc::new(Shared {
            store: krab_store::MemStore::new(1 << 20, 16),
            rt: rt.clone(),
            rec: Arc::new(crate::Recorder::default()),
            cfg: super::super::Config::new("node"),
            net: tokio::sync::Mutex::new(false),
        });
        let current = ["app", "other"].map(|name| {
            json!({"name":name, "image":"app:1", "resources":{
                "requests":{"cpu":"100m", "memory":"8Mi"}, "limits":{"memory":"32Mi"}
            }})
        });
        let desired = current.clone().map(|mut container| {
            container["resources"]["requests"]["memory"] = json!("10Ki");
            container["resources"]["limits"]["memory"] = json!("10Ki");
            container
        });
        let pod = json!({"metadata":{"namespace":"default","name":"p","uid":"u1"},
            "spec":{"containers":desired}});
        let key = "pods/default/p";
        util::create(&sh.store, key, pod.clone());
        let mut worker = Worker::new(sh, key.into(), pod);
        worker.cid_scheme = "native".into();
        for (i, spec) in current.iter().enumerate() {
            let info = ContainerInfo {
                id: format!("c{i}"),
                state: "running".into(),
                labels: [
                    (SPEC_HASH.into(), spec_hash(spec)),
                    (STARTUP_RESOURCES.into(), spec["resources"].to_string()),
                ]
                .into(),
                ..Default::default()
            };
            worker.main[i].spec = spec.clone();
            worker.main[i].id = Some(info.id.clone());
            worker.main[i].info = Some(info.clone());
            rt.st
                .lock()
                .unwrap()
                .containers
                .insert(info.id.clone(), info);
        }
        (worker, current)
    }

    fn published_resize_error(worker: &mut Worker<crate::fake::Fake>) -> Option<String> {
        worker.write_status();
        let pod = util::get(&worker.sh.store, &worker.key).unwrap();
        let condition = util::condition(&pod, "PodResizeInProgress")?;
        assert_eq!(condition["reason"], "Error");
        Some(condition["message"].as_str().unwrap().into())
    }

    #[tokio::test(start_paused = true)]
    async fn resize_rollback_allows_immediate_resubmission_while_a_peer_is_failing() {
        let (mut worker, current) = pod_with_two_pending_resizes();
        let desired = worker.pod["spec"]["containers"][0].clone();
        assert!(worker.reconcile_spec(Role::Main, 0).await);
        assert!(worker.reconcile_spec(Role::Main, 1).await);

        worker.pod["spec"]["containers"][0] = current[0].clone();
        assert!(worker.reconcile_spec(Role::Main, 0).await);
        worker.pod["spec"]["containers"][0] = desired.clone();
        worker.sh.rt.st.lock().unwrap().startup_resources_verified = true;
        assert!(worker.reconcile_spec(Role::Main, 0).await);
        assert_eq!(worker.main[0].spec, desired);
        let message = published_resize_error(&mut worker).unwrap();
        assert!(
            message.contains("cannot resize container other"),
            "{message}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn staggered_resize_retries_keep_the_published_error_and_count_events_per_container() {
        let (mut worker, _) = pod_with_two_pending_resizes();
        assert!(worker.reconcile_spec(Role::Main, 0).await);
        let stagger = Duration::from_secs(2);
        tokio::time::sleep(stagger).await;
        assert!(worker.reconcile_spec(Role::Main, 1).await);
        let first = published_resize_error(&mut worker);
        assert!(first.is_some());

        tokio::time::sleep(RESIZE_RETRY_AFTER - stagger).await;
        assert!(worker.reconcile_spec(Role::Main, 0).await);
        assert!(worker.reconcile_spec(Role::Main, 1).await);
        assert_eq!(worker.sh.rt.st.lock().unwrap().resize_fails, 3);
        assert_eq!(published_resize_error(&mut worker), first);

        tokio::time::sleep(stagger).await;
        assert!(worker.reconcile_spec(Role::Main, 0).await);
        assert!(worker.reconcile_spec(Role::Main, 1).await);
        assert_eq!(worker.sh.rt.st.lock().unwrap().resize_fails, 4);
        assert_eq!(published_resize_error(&mut worker), first);
        let events: Vec<_> = util::list(&worker.sh.store, "events/")
            .into_iter()
            .filter(|(_, event)| event["reason"] == "FailedResize")
            .collect();
        assert_eq!(events.len(), 2);
        assert!(events.iter().all(|(_, event)| event["count"] == 2));
    }

    #[tokio::test(start_paused = true)]
    async fn pending_resize_verification_error_survives_peer_rollback() {
        let (mut worker, current) = pod_with_two_pending_resizes();
        let info = worker.main[0].info.as_mut().unwrap();
        info.labels.insert(
            STARTUP_RESOURCES.into(),
            json!({"limits":{"memory":"64Mi"}}).to_string(),
        );
        assert!(worker.reconcile_spec(Role::Main, 0).await);
        assert!(worker.reconcile_spec(Role::Main, 1).await);
        worker.pod["spec"]["containers"][1] = current[1].clone();
        assert!(worker.reconcile_spec(Role::Main, 1).await);
        assert!(worker.reconcile_spec(Role::Main, 0).await);
        let message = published_resize_error(&mut worker).unwrap();
        assert_eq!(
            message,
            "cannot verify the previous memory limit for container app"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn successful_init_completion_clears_its_resize_error() {
        let (mut worker, _) = pod_with_two_pending_resizes();
        let init = worker.main.pop().unwrap();
        let init_id = init.id.clone().unwrap();
        worker.init.push(init);
        let desired = worker.pod["spec"]["containers"].as_array_mut().unwrap();
        let init_desired = desired.pop().unwrap();
        let app_desired = desired[0].clone();
        worker.pod["spec"]["initContainers"] = json!([init_desired]);
        let rt = worker.sh.rt.clone();

        worker.step_init(0).await;
        let message = published_resize_error(&mut worker).unwrap();
        assert!(
            message.contains("cannot resize container other"),
            "{message}"
        );

        {
            let mut state = rt.st.lock().unwrap();
            let info = state.containers.get_mut(&init_id).unwrap();
            info.state = "exited".into();
            info.exit_code = 0;
        }
        worker.step_init(0).await;
        assert!(worker.init[0].done);

        rt.st.lock().unwrap().startup_resources_verified = true;
        worker.step_main(0).await;
        assert_eq!(worker.main[0].spec, app_desired);
        assert_eq!(published_resize_error(&mut worker), None);
    }

    #[tokio::test(start_paused = true)]
    async fn sidecar_resize_updates_the_running_init_container_in_place() {
        let rt = Arc::new(crate::fake::Fake::default());
        let sh = Arc::new(Shared {
            store: krab_store::MemStore::new(1 << 20, 16),
            rt: rt.clone(),
            rec: Arc::new(crate::Recorder::default()),
            cfg: super::super::Config::new("node"),
            net: tokio::sync::Mutex::new(false),
        });
        let current = json!({"name":"side", "image":"app:1", "restartPolicy":"Always",
            "resizePolicy":[{"resourceName":"cpu","restartPolicy":"NotRequired"}],
            "resources":{"requests":{"cpu":"100m"}}});
        let mut desired = current.clone();
        desired["resources"]["requests"] = json!({"cpu":"750m"});
        let info = ContainerInfo {
            id: "c0".into(),
            state: "running".into(),
            labels: [
                (SPEC_HASH.into(), spec_hash(&current)),
                (STARTUP_RESOURCES.into(), current["resources"].to_string()),
            ]
            .into(),
            ..Default::default()
        };
        let pod = json!({"metadata":{"uid":"u1"}, "spec":{"initContainers":[desired.clone()]}});
        let key = "pods/default/p";
        util::create(&sh.store, key, pod.clone());
        let mut worker = Worker::new(sh, key.into(), pod);
        worker.cid_scheme = "native".into();
        worker.init[0].spec = current.clone();
        worker.init[0].id = Some(info.id.clone());
        worker.init[0].info = Some(info.clone());
        rt.st
            .lock()
            .unwrap()
            .containers
            .insert(info.id.clone(), info);
        worker.step_init(0).await;
        assert_eq!(worker.init[0].spec, current);
        assert_eq!(worker.init[0].id.as_deref(), Some("c0"));
        assert!(worker.init[0].done);
        let message = published_resize_error(&mut worker).unwrap();
        assert!(
            message.contains("cannot resize container side"),
            "{message}"
        );

        tokio::time::sleep(RESIZE_RETRY_AFTER).await;
        rt.st.lock().unwrap().startup_resources_verified = true;
        worker.step_init(0).await;
        assert_eq!(worker.init[0].spec, desired);
        assert_eq!(published_resize_error(&mut worker), None);
        let status =
            Worker::<crate::fake::Fake>::container_status(&worker.init[0], "native", Role::Init);
        assert_eq!(status["restartCount"], 0);
        assert_eq!(rt.count("update_container_resources 768"), 1);
        assert_eq!(rt.count("stop"), 0);
        assert_eq!(rt.count("remove"), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn equivalent_cpu_limit_resize_recovers_and_keeps_the_running_container() {
        let (rt, sh) = sidecar_shared();
        let current = json!({"name":"app", "image":"app:1", "resources":{
            "requests":{"cpu":"2m"}, "limits":{"cpu":"10m","memory":"32Mi"}
        }});
        let mut desired = current.clone();
        desired["resources"]["requests"]["cpu"] = json!("1m");
        desired["resources"]["limits"]["cpu"] = json!("5m");
        let info = ContainerInfo {
            id: "c1".into(),
            name: "krab_default_p_app".into(),
            state: "running".into(),
            labels: [
                ("krab.io/managed".into(), "true".into()),
                ("krab.io/uid".into(), "u1".into()),
                ("krab.io/container".into(), "app".into()),
                (SPEC_HASH.into(), spec_hash(&current)),
                (STARTUP_RESOURCES.into(), current["resources"].to_string()),
            ]
            .into(),
            ..Default::default()
        };
        let mut changed_quota = desired.clone();
        changed_quota["resources"]["limits"]["cpu"] = json!("11m");
        assert_eq!(
            applied_before_resize(&info, &changed_quota),
            Some(current.clone())
        );
        let mut removed_limit = desired.clone();
        removed_limit["resources"]["limits"]
            .as_object_mut()
            .unwrap()
            .remove("cpu");
        assert!(!can_resize_in_place(&current, &removed_limit));
        assert!(can_resize_in_place(&removed_limit, &desired));
        let unlimited = ContainerInfo {
            labels: [
                (SPEC_HASH.into(), spec_hash(&removed_limit)),
                (
                    STARTUP_RESOURCES.into(),
                    removed_limit["resources"].to_string(),
                ),
            ]
            .into(),
            ..Default::default()
        };
        assert_eq!(
            applied_before_resize(&unlimited, &desired),
            Some(removed_limit)
        );
        let mut restart = current.clone();
        restart["resizePolicy"] =
            json!([{"resourceName":"cpu","restartPolicy":"RestartContainer"}]);
        let mut resize = restart.clone();
        resize["resources"]["limits"]["cpu"] = json!("5m");
        assert!(!can_resize_in_place(&restart, &resize));

        rt.st
            .lock()
            .unwrap()
            .containers
            .insert(info.id.clone(), info);
        let pod = json!({"metadata":{"uid":"u1"}, "spec":{"containers":[desired.clone()]}});
        let mut worker = Worker::new(sh, "pods/default/p".into(), pod);
        worker.cid_scheme = "native".into();

        assert!(worker.adopt().await);
        assert_eq!(worker.main[0].spec, current);
        assert!(worker.reconcile_spec(Role::Main, 0).await);
        assert_eq!(worker.main[0].spec, current);
        assert_eq!(worker.main[0].id.as_deref(), Some("c1"));

        tokio::time::sleep(RESIZE_RETRY_AFTER).await;
        rt.st.lock().unwrap().startup_resources_verified = true;
        assert!(worker.reconcile_spec(Role::Main, 0).await);
        assert_eq!(worker.main[0].spec, desired);
        let status =
            Worker::<crate::fake::Fake>::container_status(&worker.main[0], "native", Role::Main);
        assert_eq!(status["resources"], desired["resources"]);
        assert_eq!(status["containerID"], "native://c1");
        assert_eq!(status["restartCount"], 0);
        assert_eq!(rt.count("update_container_resources 2 quota Some(1000)"), 1);

        worker.pod["spec"]["containers"][0] = changed_quota.clone();
        assert!(worker.reconcile_spec(Role::Main, 0).await);
        assert_eq!(worker.main[0].spec, changed_quota);
        assert_eq!(rt.count("update_container_resources 2 quota Some(1100)"), 1);
        assert_eq!(worker.main[0].id.as_deref(), Some("c1"));
        assert_eq!(rt.count("stop"), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn adding_a_memory_limit_recovers_the_prior_spec_and_keeps_the_container() {
        let (rt, sh) = sidecar_shared();
        let current = json!({"name":"app", "image":"app:1", "resources":{
            "requests":{"memory":"32Mi"}
        }});
        let mut desired = current.clone();
        desired["resources"]["requests"]["memory"] = json!("30Mi");
        desired["resources"]["limits"]["memory"] = json!("50Mi");
        let info = ContainerInfo {
            id: "c1".into(),
            name: "krab_default_p_app".into(),
            state: "running".into(),
            labels: [
                ("krab.io/managed".into(), "true".into()),
                ("krab.io/uid".into(), "u1".into()),
                ("krab.io/container".into(), "app".into()),
                (SPEC_HASH.into(), spec_hash(&current)),
                (STARTUP_RESOURCES.into(), current["resources"].to_string()),
            ]
            .into(),
            ..Default::default()
        };
        assert_eq!(
            applied_before_resize(&info, &desired),
            Some(current.clone())
        );
        let mut lowered = desired.clone();
        lowered["resources"]["limits"]["memory"] = json!("40Mi");
        assert!(can_resize_in_place(&desired, &lowered));
        let mut removed = desired.clone();
        removed["resources"]
            .as_object_mut()
            .unwrap()
            .remove("limits");
        assert!(can_resize_in_place(&desired, &removed));
        let mut restart = desired.clone();
        restart["resizePolicy"] =
            json!([{"resourceName":"memory","restartPolicy":"RestartContainer"}]);
        let mut resize = restart.clone();
        resize["resources"]
            .as_object_mut()
            .unwrap()
            .remove("limits");
        assert!(!can_resize_in_place(&restart, &resize));

        rt.st
            .lock()
            .unwrap()
            .containers
            .insert(info.id.clone(), info);
        let pod = json!({"metadata":{"uid":"u1"}, "spec":{"containers":[desired.clone()]}});
        let mut worker = Worker::new(sh, "pods/default/p".into(), pod);
        worker.cid_scheme = "native".into();

        assert!(worker.adopt().await);
        assert!(worker.reconcile_spec(Role::Main, 0).await);
        assert_eq!(worker.main[0].spec, current);
        assert_eq!(worker.main[0].id.as_deref(), Some("c1"));

        tokio::time::sleep(RESIZE_RETRY_AFTER).await;
        rt.st.lock().unwrap().startup_resources_verified = true;
        assert!(worker.reconcile_spec(Role::Main, 0).await);
        assert_eq!(worker.main[0].spec, desired);
        let status =
            Worker::<crate::fake::Fake>::container_status(&worker.main[0], "native", Role::Main);
        assert_eq!(status["resources"], desired["resources"]);
        assert_eq!(status["containerID"], "native://c1");
        assert_eq!(status["restartCount"], 0);
        assert_eq!(
            rt.count("update_container_resources 2 quota None memory Some(52428800)"),
            1
        );
        assert_eq!(rt.count("stop"), 0);
    }

    #[tokio::test]
    async fn changing_an_existing_memory_limit_keeps_the_container() {
        let (rt, sh) = sidecar_shared();
        let current = json!({"name":"app", "image":"app:1", "resources":{
            "requests":{"memory":"32Mi"}, "limits":{"memory":"50Mi"}
        }});
        let mut raised = current.clone();
        raised["resources"]["limits"]["memory"] = json!("70Mi");
        let info = ContainerInfo {
            id: "c1".into(),
            name: "krab_default_p_app".into(),
            state: "running".into(),
            labels: [
                ("krab.io/managed".into(), "true".into()),
                ("krab.io/uid".into(), "u1".into()),
                ("krab.io/container".into(), "app".into()),
                (SPEC_HASH.into(), spec_hash(&current)),
                (STARTUP_RESOURCES.into(), current["resources"].to_string()),
            ]
            .into(),
            ..Default::default()
        };
        assert!(can_resize_in_place(&current, &raised));
        assert_eq!(applied_before_resize(&info, &raised), Some(current.clone()));

        rt.st.lock().unwrap().startup_resources_verified = true;
        rt.st
            .lock()
            .unwrap()
            .containers
            .insert(info.id.clone(), info);
        let pod = json!({"metadata":{"uid":"u1"}, "spec":{"containers":[raised.clone()]}});
        let mut worker = Worker::new(sh, "pods/default/p".into(), pod);
        worker.cid_scheme = "native".into();

        assert!(worker.adopt().await);
        assert!(worker.reconcile_spec(Role::Main, 0).await);
        assert_eq!(worker.main[0].spec, raised);
        assert_eq!(
            rt.count("update_container_resources 2 quota None memory Some(73400320)"),
            1
        );

        worker.pod["spec"]["containers"][0] = current.clone();
        assert!(worker.reconcile_spec(Role::Main, 0).await);
        assert_eq!(worker.main[0].spec, current);
        assert_eq!(
            rt.count("update_container_resources 2 quota None memory Some(52428800)"),
            1
        );
        assert_eq!(worker.main[0].id.as_deref(), Some("c1"));
        assert_eq!(rt.count("stop"), 0);
        assert_eq!(rt.count("create"), 0);
        let status =
            Worker::<crate::fake::Fake>::container_status(&worker.main[0], "native", Role::Main);
        assert_eq!(status["resources"], current["resources"]);
        assert_eq!(status["containerID"], "native://c1");
        assert_eq!(status["restartCount"], 0);
    }

    #[tokio::test(start_paused = true)]
    async fn removing_a_memory_limit_keeps_the_container() {
        let (rt, sh) = sidecar_shared();
        let current = json!({"name":"app", "image":"app:1", "resources":{
            "requests":{"memory":"32Mi"}, "limits":{"memory":"50Mi"}
        }});
        let removed = json!({"name":"app", "image":"app:1", "resources":{
            "requests":{"memory":"32Mi"}
        }});
        let info = ContainerInfo {
            id: "c1".into(),
            name: "krab_default_p_app".into(),
            state: "running".into(),
            labels: [
                ("krab.io/managed".into(), "true".into()),
                ("krab.io/uid".into(), "u1".into()),
                ("krab.io/container".into(), "app".into()),
                (SPEC_HASH.into(), spec_hash(&current)),
                (STARTUP_RESOURCES.into(), current["resources"].to_string()),
            ]
            .into(),
            ..Default::default()
        };
        assert!(can_resize_in_place(&current, &removed));
        assert_eq!(
            applied_before_resize(&info, &removed),
            Some(current.clone())
        );

        rt.st.lock().unwrap().startup_resources_verified = true;
        rt.st
            .lock()
            .unwrap()
            .containers
            .insert(info.id.clone(), info);
        let pod = json!({"metadata":{"uid":"u1"}, "spec":{"containers":[removed.clone()]}});
        let mut worker = Worker::new(sh, "pods/default/p".into(), pod);
        worker.cid_scheme = "native".into();

        assert!(worker.adopt().await);
        assert!(worker.reconcile_spec(Role::Main, 0).await);
        assert_eq!(worker.main[0].spec, removed);
        assert_eq!(
            rt.count("update_container_resources 2 quota None memory Some(max)"),
            1
        );
        assert_eq!(worker.main[0].id.as_deref(), Some("c1"));
        assert_eq!(rt.count("stop"), 0);
        assert_eq!(rt.count("create"), 0);
        let status =
            Worker::<crate::fake::Fake>::container_status(&worker.main[0], "native", Role::Main);
        assert_eq!(status["resources"], removed["resources"]);
        assert_eq!(status["containerID"], "native://c1");
        assert_eq!(status["restartCount"], 0);
        let snapshot: Value =
            serde_json::from_str(&rt.st.lock().unwrap().containers["c1"].labels[STARTUP_RESOURCES])
                .unwrap();
        assert!(snapshot["limits"]["memory"].is_null());
    }

    #[tokio::test]
    async fn interrupted_cpu_update_is_finished_after_the_spec_rolls_back() {
        let rt = Arc::new(crate::fake::Fake::default());
        let sh = Arc::new(Shared {
            store: krab_store::MemStore::new(1 << 20, 16),
            rt: rt.clone(),
            rec: Arc::new(crate::Recorder::default()),
            cfg: super::super::Config::new("node"),
            net: tokio::sync::Mutex::new(false),
        });
        // The agent wrote cpu.weight for 750m and was killed before the
        // checkpoint persisted; the API then rolled the requests back to 100m,
        // so desired equals the checkpoint and only the cgroup is off.
        let committed = json!({"name":"app", "image":"app:1", "resources":{
            "requests":{"cpu":"100m", "memory":"32Mi"}, "limits":{"memory":"128Mi"}
        }});
        let info = ContainerInfo {
            id: "c1".into(),
            state: "running".into(),
            labels: [
                (SPEC_HASH.into(), spec_hash(&committed)),
                (STARTUP_RESOURCES.into(), committed["resources"].to_string()),
            ]
            .into(),
            ..Default::default()
        };
        rt.st
            .lock()
            .unwrap()
            .containers
            .insert(info.id.clone(), info.clone());
        let pod = json!({"metadata":{"uid":"u1"}, "spec":{"containers":[committed.clone()]}});
        let mut worker = Worker::new(sh, "pods/default/p".into(), pod);
        worker.cid_scheme = "native".into();
        worker.main[0].spec = committed.clone();
        worker.main[0].id = Some(info.id.clone());
        worker.main[0].info = Some(info);
        assert!(!worker.main[0].startup_resources_verified);

        assert!(worker.reconcile_spec(Role::Main, 0).await);
        assert_eq!(rt.count("realign_cpu_shares 102"), 1);
        assert_eq!(rt.count("update_container_resources"), 0);
        assert_eq!(rt.count("stop"), 0);
        assert_eq!(rt.count("create"), 0);
        assert_eq!(worker.main[0].spec, committed);
        assert!(worker.main[0].startup_resources_verified);
        let status =
            Worker::<crate::fake::Fake>::container_status(&worker.main[0], "native", Role::Main);
        assert_eq!(status["containerID"], "native://c1");
        assert_eq!(status["restartCount"], 0);
        assert_eq!(status["resources"], committed["resources"]);
        assert_eq!(
            status["allocatedResources"],
            committed["resources"]["requests"]
        );

        assert!(worker.reconcile_spec(Role::Main, 0).await);
        assert_eq!(rt.count("realign_cpu_shares 102"), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn failed_cpu_realign_waits_before_retrying_and_hides_allocated_resources() {
        let rt = Arc::new(crate::fake::Fake::default());
        let store = krab_store::MemStore::new(1 << 20, 16);
        let sh = Arc::new(Shared {
            store: store.clone(),
            rt: rt.clone(),
            rec: Arc::new(crate::Recorder::default()),
            cfg: super::super::Config::new("node"),
            net: tokio::sync::Mutex::new(false),
        });
        let committed = json!({"name":"app", "image":"app:1", "resources":{
            "requests":{"cpu":"100m"}
        }});
        let info = ContainerInfo {
            id: "gone".into(),
            state: "running".into(),
            labels: [
                (SPEC_HASH.into(), spec_hash(&committed)),
                (STARTUP_RESOURCES.into(), committed["resources"].to_string()),
            ]
            .into(),
            ..Default::default()
        };
        let key = "pods/default/p";
        let pod = json!({"metadata":{"namespace":"default","name":"p","uid":"u1"},
            "spec":{"containers":[committed.clone()]}});
        util::create(&store, key, pod.clone());
        let mut worker = Worker::new(sh, key.into(), pod);
        worker.cid_scheme = "native".into();
        worker.main[0].spec = committed.clone();
        worker.main[0].id = Some(info.id.clone());
        worker.main[0].info = Some(info.clone());

        assert!(worker.reconcile_spec(Role::Main, 0).await);
        assert!(!worker.main[0].startup_resources_verified);
        let status =
            Worker::<crate::fake::Fake>::container_status(&worker.main[0], "native", Role::Main);
        assert!(
            status.get("resources").is_none() && status.get("allocatedResources").is_none(),
            "resources stay hidden until the cgroup readback matches: {status}"
        );
        worker.write_status();
        let stored = util::get(&store, key).unwrap();
        assert!(util::condition(&stored, "PodResizeInProgress").is_none());
        assert!(worker.reconcile_spec(Role::Main, 0).await);
        assert_eq!(rt.count("realign_cpu_shares 102"), 1);
        tokio::time::sleep(RESIZE_RETRY_AFTER).await;
        assert!(worker.reconcile_spec(Role::Main, 0).await);
        assert_eq!(rt.count("realign_cpu_shares 102"), 2);
        let events: Vec<_> = crate::util::list(&store, "events/")
            .into_iter()
            .map(|(_, event)| event)
            .filter(|event| event["reason"] == "FailedResize")
            .collect();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["count"], 2);
        assert!(
            events[0]["message"]
                .as_str()
                .unwrap()
                .contains("cannot realign startup resources for container app")
        );

        rt.st
            .lock()
            .unwrap()
            .containers
            .insert(info.id.clone(), info);
        tokio::time::sleep(RESIZE_RETRY_AFTER).await;
        assert!(worker.reconcile_spec(Role::Main, 0).await);
        assert_eq!(rt.count("realign_cpu_shares 102"), 3);
        assert!(worker.main[0].startup_resources_verified);
        assert!(worker.main[0].resize_retry.is_none());
    }
}
