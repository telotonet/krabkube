pub mod probe;
pub mod spec;
pub mod static_pods;
mod worker;

use crate::util::{self, Recorder, s, uid};
use krab_runtime::{Runtime, is_managed};
use krab_store::{Event, EventKind, MemStore};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;
use tokio::sync::Notify;
use tokio::sync::broadcast::error::RecvError;
use tokio::task::JoinHandle;

pub type PodGate = tokio::sync::mpsc::Sender<PodGateRequest>;
pub const DEFAULT_CLUSTER_DOMAIN: &str = "cluster.local";

pub enum PodGateRequest {
    Start {
        pod: Value,
        done: tokio::sync::oneshot::Sender<()>,
    },
    ProbeOverride {
        source_uid: String,
        target_uid: String,
        target_ip: std::net::Ipv4Addr,
        done: tokio::sync::oneshot::Sender<()>,
    },
}

#[cfg(all(feature = "csi", target_os = "linux"))]
pub type ClaimFuture<'a, T> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<T, String>> + Send + 'a>>;

#[cfg(all(feature = "csi", target_os = "linux"))]
pub trait ClaimMounter: Send + Sync {
    fn mount<'a>(&'a self, pod: &'a Value, source: &'a Value) -> ClaimFuture<'a, spec::VolSrc>;
    fn retain<'a>(&'a self, live: &'a HashSet<String>) -> ClaimFuture<'a, ()>;
}

pub type PodCertificateFuture<'a> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<spec::VolSrc, String>> + Send + 'a>>;

pub trait PodCertificateMounter: Send + Sync {
    fn mount<'a>(&'a mut self, pod: &'a Value, volume: &'a Value) -> PodCertificateFuture<'a>;
}

pub type PodCertificateMounterFactory = dyn Fn() -> Box<dyn PodCertificateMounter> + Send + Sync;

pub struct Config {
    pub node_name: String,
    pub network: String,
    pub cluster_domain: String,
    pub volume_root: PathBuf,
    pub local_persistent_volumes: bool,
    pub pod_certificates: Option<Arc<PodCertificateMounterFactory>>,
    #[cfg(all(feature = "csi", target_os = "linux"))]
    pub csi: Option<Arc<dyn ClaimMounter>>,
    pub sync_period: Duration,
    pub resync: Duration,
    pub allow_host_paths: Vec<PathBuf>,
    pub allow_host_network: bool,
    pub allow_caps: Vec<String>,
    pub allow_privileged: bool,
    pub probe_hosts: Option<krab_runtime::native::net::Subnet>,
    pub service_aliases: bool,
    pub gate: Option<PodGate>,
    pub shutdown: Option<Arc<ShutdownState>>,
}

impl Config {
    pub fn new(node_name: impl Into<String>) -> Self {
        let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
        Self {
            node_name: node_name.into(),
            network: "krab".into(),
            cluster_domain: DEFAULT_CLUSTER_DOMAIN.into(),
            volume_root: PathBuf::from(home).join(".krab/volumes"),
            local_persistent_volumes: true,
            pod_certificates: None,
            #[cfg(all(feature = "csi", target_os = "linux"))]
            csi: None,
            sync_period: Duration::from_secs(1),
            resync: Duration::from_secs(10),
            allow_host_paths: Vec::new(),
            allow_host_network: false,
            allow_caps: Vec::new(),
            allow_privileged: false,
            service_aliases: false,
            probe_hosts: None,
            gate: None,
            shutdown: None,
        }
    }

    fn accepts_pods(&self) -> bool {
        self.shutdown
            .as_ref()
            .is_none_or(|shutdown| shutdown.accepts_pods())
    }
}

pub struct ShutdownState {
    pending: AtomicBool,
    budget: Duration,
    critical_reserved: Duration,
    deadline: std::sync::Mutex<Option<tokio::time::Instant>>,
    regular_end: std::sync::Mutex<Option<tokio::time::Instant>>,
    regular_active: AtomicUsize,
    wake: Arc<Notify>,
}

pub struct RunningRegular(Arc<ShutdownState>);

impl Drop for RunningRegular {
    fn drop(&mut self) {
        self.0.regular_active.fetch_sub(1, Ordering::AcqRel);
        self.0.wake.notify_waiters();
    }
}

pub(crate) fn critical_pod(pod: &Value) -> bool {
    pod["spec"]["priorityClassName"]
        .as_str()
        .is_some_and(|p| p == "system-cluster-critical" || p == "system-node-critical")
        || pod["metadata"]["namespace"] == "kube-system"
}

impl ShutdownState {
    pub fn new(budget: Duration) -> Self {
        Self {
            pending: AtomicBool::new(false),
            budget,
            critical_reserved: budget / 3,
            deadline: std::sync::Mutex::new(None),
            regular_end: std::sync::Mutex::new(None),
            regular_active: AtomicUsize::new(0),
            wake: Arc::new(Notify::new()),
        }
    }

    fn begin_running_regular(self: &Arc<Self>) -> RunningRegular {
        self.regular_active.fetch_add(1, Ordering::AcqRel);
        RunningRegular(self.clone())
    }

    pub fn trigger(&self) {
        let mut deadline = self.deadline.lock().unwrap();
        if deadline.is_none() {
            let now = tokio::time::Instant::now();
            *deadline = Some(now + self.budget);
            *self.regular_end.lock().unwrap() = Some(now + self.budget - self.critical_reserved);
        }
        drop(deadline);
        self.pending.store(true, Ordering::Release);
        self.wake.notify_waiters();
    }

    pub fn cancel(&self) {
        *self.deadline.lock().unwrap() = None;
        *self.regular_end.lock().unwrap() = None;
        self.pending.store(false, Ordering::Release);
        self.wake.notify_waiters();
    }

    pub fn is_pending(&self) -> bool {
        self.pending.load(Ordering::Acquire)
    }

    pub fn wake(&self) -> Arc<Notify> {
        self.wake.clone()
    }

    pub fn remaining(&self) -> Option<Duration> {
        (*self.deadline.lock().unwrap())
            .map(|d| d.saturating_duration_since(tokio::time::Instant::now()))
    }

    pub fn phase_remaining(&self, critical: bool) -> Option<Duration> {
        let total = self.remaining()?;
        if critical {
            return Some(total);
        }
        Some(
            (*self.regular_end.lock().unwrap())
                .map(|e| e.saturating_duration_since(tokio::time::Instant::now()))
                .unwrap_or(total)
                .min(total),
        )
    }

    pub fn regular_phase_over(&self) -> bool {
        !self.pending.load(Ordering::Acquire)
            || self.regular_active.load(Ordering::Acquire) == 0
            || self
                .regular_end
                .lock()
                .unwrap()
                .is_none_or(|e| tokio::time::Instant::now() >= e)
    }

    fn accepts_pods(&self) -> bool {
        !self.pending.load(Ordering::Acquire)
    }
}

pub struct Shared<R> {
    pub store: Arc<MemStore>,
    pub rt: Arc<R>,
    pub rec: Arc<Recorder>,
    pub cfg: Config,
    pub net: tokio::sync::Mutex<bool>,
}

struct Handle {
    notify: Arc<Notify>,
    task: JoinHandle<()>,
}

impl Drop for Handle {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn mine(cfg: &Config, pod: &Value) -> bool {
    s(pod, "/spec/nodeName") == cfg.node_name
        && pod["metadata"]["annotations"]["krab.io/source"].as_str() != Some("docker")
}

fn spawn<R: Runtime>(
    sh: &Arc<Shared<R>>,
    workers: &mut HashMap<String, Handle>,
    key: &str,
    pod: &Value,
) {
    let notify = Arc::new(Notify::new());
    let w = worker::Worker::new(sh.clone(), key.to_string(), pod.clone());
    let task = tokio::spawn(w.run(notify.clone()));
    workers.insert(uid(pod).to_string(), Handle { notify, task });
}

fn on_event<R: Runtime>(sh: &Arc<Shared<R>>, workers: &mut HashMap<String, Handle>, e: &Event) {
    if e.key.starts_with("endpoints/") {
        for h in workers.values() {
            h.notify.notify_one();
        }
        return;
    }
    if !e.key.starts_with("pods/") {
        return;
    }
    let Some(pod) = util::parse(&e.obj) else {
        return;
    };
    match workers.get(uid(&pod)) {
        Some(h) => h.notify.notify_one(),
        None if e.kind != EventKind::Deleted && mine(&sh.cfg, &pod) => {
            spawn(sh, workers, &e.key, &pod)
        }
        None => {}
    }
}

fn uid_like(s: &str) -> bool {
    s.len() == 36
        && s.bytes().enumerate().all(|(i, b)| {
            matches!(i, 8 | 13 | 18 | 23) == (b == b'-') && (b == b'-' || b.is_ascii_hexdigit())
        })
}

pub(super) async fn remove_volume_dir(dir: PathBuf) {
    let remove = move || {
        if let Err(e) = krab_runtime::subpath::remove_dir_safely(&dir) {
            eprintln!("krab: remove pod volume directory {}: {e}", dir.display());
        }
    };
    if krab_runtime::subpath::systemd_empty_dir() {
        let _ = tokio::task::spawn_blocking(remove).await;
    } else {
        remove();
    }
}

async fn sweep_volume_dirs(root: &Path, live: &HashSet<String>) {
    let Ok(rd) = std::fs::read_dir(root) else {
        return;
    };
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if uid_like(&name) && !live.contains(&name) && e.file_type().is_ok_and(|t| t.is_dir()) {
            remove_volume_dir(e.path()).await;
        }
    }
}

async fn resync<R: Runtime>(
    sh: &Arc<Shared<R>>,
    workers: &mut HashMap<String, Handle>,
    sweeping: &Arc<AtomicBool>,
) {
    workers.retain(|_, h| !h.task.is_finished());
    let mut live: HashSet<String> = workers.keys().cloned().collect();
    let mut assigned: BTreeMap<String, String> = BTreeMap::new();
    for (key, pod) in util::list(&sh.store, "pods/") {
        live.insert(uid(&pod).to_string());
        if mine(&sh.cfg, &pod) {
            assigned.insert(
                key.trim_start_matches("pods/").to_string(),
                uid(&pod).to_string(),
            );
            if !workers.contains_key(uid(&pod)) {
                spawn(sh, workers, &key, &pod);
            }
        }
    }
    sh.rt.net_reconcile(assigned).await;
    #[cfg(all(feature = "csi", target_os = "linux"))]
    let csi_live = sh.cfg.csi.as_ref().map(|_| live.clone());
    if !sweeping.swap(true, Ordering::Relaxed) {
        let root = sh.cfg.volume_root.clone();
        let flag = sweeping.clone();
        tokio::spawn(async move {
            sweep_volume_dirs(&root, &live).await;
            flag.store(false, Ordering::Relaxed);
        });
    }
    let Ok(list) = sh.rt.list().await else { return };
    let mut left = 0;
    let node = Some(&sh.cfg.node_name);
    for c in list
        .iter()
        .filter(|c| is_managed(c) && c.labels.get("krab.io/node") == node)
    {
        let owner = c
            .labels
            .get("krab.io/uid")
            .map(String::as_str)
            .unwrap_or("");
        if workers.contains_key(owner) {
            left += 1;
            continue;
        }
        let _ = sh.rt.stop(&c.id, 10).await;
        if sh.rt.remove(&c.id, true).await.is_err() {
            left += 1;
        }
    }
    #[cfg(all(feature = "csi", target_os = "linux"))]
    if let (Some(csi), Some(mut live)) = (&sh.cfg.csi, csi_live) {
        live.extend(
            list.iter()
                .filter(|c| is_managed(c))
                .filter_map(|c| c.labels.get("krab.io/uid").cloned()),
        );
        if let Err(e) = csi.retain(&live).await {
            eprintln!("krab: CSI volume cleanup: {e}");
        }
    }
    if workers.is_empty() && left == 0 {
        let mut net = sh.net.lock().await;
        if *net && sh.rt.remove_network(&sh.cfg.network).await.is_ok() {
            *net = false;
        }
    }
}

pub async fn run<R: Runtime>(store: Arc<MemStore>, rt: Arc<R>, rec: Arc<Recorder>, cfg: Config) {
    let sh = Arc::new(Shared {
        store,
        rt,
        rec,
        cfg,
        net: tokio::sync::Mutex::new(false),
    });
    let mut workers: HashMap<String, Handle> = HashMap::new();
    let mut rx = util::subscribe(&sh.store);
    let mut tick = tokio::time::interval(sh.cfg.resync);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let sweeping = Arc::new(AtomicBool::new(false));
    loop {
        tokio::select! {
            ev = rx.recv() => match ev {
                Ok(e) => on_event(&sh, &mut workers, &e),
                Err(RecvError::Lagged(_)) => resync(&sh, &mut workers, &sweeping).await,
                Err(RecvError::Closed) => return,
            },
            _ = tick.tick() => resync(&sh, &mut workers, &sweeping).await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::Fake;
    use serde_json::json;

    fn cfg(tag: &str) -> Config {
        let mut c = Config::new("n1");
        c.volume_root =
            std::env::temp_dir().join(format!("krab-kubelet-{tag}-{}", util::rand_suffix(6)));
        c
    }

    fn pod(name: &str, uid: &str, spec: serde_json::Value) -> serde_json::Value {
        let mut spec = spec;
        spec["nodeName"] = json!("n1");
        json!({"apiVersion": "v1", "kind": "Pod", "metadata": {"name": name, "namespace": "default", "uid": uid}, "spec": spec})
    }

    async fn wait(mut f: impl FnMut() -> bool) {
        for _ in 0..600 {
            if f() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("condition not reached");
    }

    fn start(st: &Arc<MemStore>, rt: &Arc<Fake>, c: Config) -> crate::Tasks {
        seed_kubernetes_service(st);
        crate::Tasks(vec![tokio::spawn(run(
            st.clone(),
            rt.clone(),
            Arc::new(Recorder::default()),
            c,
        ))])
    }

    pub(super) fn seed_kubernetes_service(st: &Arc<MemStore>) {
        if util::get(st, "services/default/kubernetes").is_none() {
            util::create(
                st,
                "services/default/kubernetes",
                json!({"metadata": {"name": "kubernetes", "namespace": "default"}, "spec": {"clusterIP": "10.43.0.1", "ports": [{"name": "https", "port": 443}]}}),
            );
        }
    }

    fn status(st: &MemStore, key: &str) -> serde_json::Value {
        util::get(st, key)
            .map(|p| p["status"].clone())
            .unwrap_or_default()
    }

    fn reasons(st: &MemStore) -> Vec<String> {
        util::list(st, "events/")
            .into_iter()
            .map(|(_, e)| e["reason"].as_str().unwrap_or("").to_string())
            .collect()
    }

    #[tokio::test(start_paused = true)]
    async fn reports_persistent_volume_claim_as_unsupported_on_external_worker() {
        let st = MemStore::new(1 << 22, 1024);
        let rt = Arc::new(Fake::with_images(&["app:1"]));
        let mut c = cfg("agent-pvc");
        c.local_persistent_volumes = false;
        let _t = start(&st, &rt, c);
        util::create(
            &st,
            "pods/default/p",
            pod(
                "p",
                "u-pvc",
                json!({
                    "containers": [{"name": "c", "image": "app:1"}],
                    "volumes": [{"name": "data", "persistentVolumeClaim": {"claimName": "work"}}]
                }),
            ),
        );
        wait(|| {
            util::list(&st, "events/").iter().any(|(_, e)| {
                e["reason"] == "FailedMount"
                    && e["message"].as_str().is_some_and(|m| {
                        m.contains("volume data: persistentVolumeClaim volumes are not supported by krab agent")
                    })
            })
        })
        .await;
        assert_eq!(rt.count("create"), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn status_mirrors_the_pod_generation() {
        let st = MemStore::new(1 << 22, 1024);
        let rt = Arc::new(Fake::with_images(&["app:1"]));
        let _t = start(&st, &rt, cfg("gen"));
        let mut p = pod(
            "p",
            "u-gen",
            json!({"containers": [{"name": "c", "image": "app:1"}]}),
        );
        p["metadata"]["generation"] = json!(1);
        util::create(&st, "pods/default/p", p);
        wait(|| status(&st, "pods/default/p")["observedGeneration"] == 1).await;
        util::update(&st, "pods/default/p", |p| {
            p["metadata"]["generation"] = json!(2);
            p["spec"]["activeDeadlineSeconds"] = json!(600);
            true
        });
        wait(|| status(&st, "pods/default/p")["observedGeneration"] == 2).await;
    }

    #[tokio::test(start_paused = true)]
    async fn failed_image_volume_only_blocks_containers_that_mount_it() {
        let st = MemStore::new(1 << 22, 1024);
        let rt = Arc::new(Fake::with_images(&["app:1"]));
        let _t = start(&st, &rt, cfg("unused-image-volume"));
        util::create(
            &st,
            "pods/default/p",
            pod(
                "p",
                "u-image",
                json!({
                    "containers": [
                        {"name": "plain", "image": "app:1"},
                        {"name": "needs-image", "image": "app:1",
                         "volumeMounts": [{"name": "data", "mountPath": "/data"}]}
                    ],
                    "volumes": [{"name": "data", "image": {"reference": "data:1", "pullPolicy": "Never"}}]
                }),
            ),
        );
        wait(|| {
            let st = status(&st, "pods/default/p");
            st["containerStatuses"][0]["state"]["running"].is_object()
                && st["containerStatuses"][1]["state"]["waiting"]["reason"]
                    == "CreateContainerConfigError"
        })
        .await;
        assert_eq!(rt.count("create"), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn failed_certificate_refresh_does_not_skip_later_volumes() {
        use std::sync::atomic::AtomicUsize;

        struct Certificates {
            first: bool,
            other_mounts: Arc<AtomicUsize>,
        }

        impl PodCertificateMounter for Certificates {
            fn mount<'a>(
                &'a mut self,
                _: &'a Value,
                volume: &'a Value,
            ) -> PodCertificateFuture<'a> {
                Box::pin(async move {
                    if volume["name"] == "first" {
                        if self.first {
                            return Err("signer unavailable".into());
                        }
                        self.first = true;
                    } else {
                        self.other_mounts.fetch_add(1, Ordering::Relaxed);
                    }
                    Ok(spec::VolSrc::ReadOnly("/var/run/test-certificate".into()))
                })
            }
        }

        let st = MemStore::new(1 << 22, 1024);
        let rt = Arc::new(Fake::with_images(&["app:1"]));
        let mut c = cfg("cert-refresh");
        let other_mounts = Arc::new(AtomicUsize::new(0));
        c.pod_certificates = Some(Arc::new({
            let other_mounts = other_mounts.clone();
            move || {
                Box::new(Certificates {
                    first: false,
                    other_mounts: other_mounts.clone(),
                })
            }
        }));
        let _t = start(&st, &rt, c);
        util::create(
            &st,
            "pods/default/p",
            pod(
                "p",
                "u-cert",
                json!({
                    "containers": [{"name": "c", "image": "app:1"}],
                    "volumes": [
                        {"name": "first", "projected": {"sources": [{"podCertificate": {}}]}},
                        {"name": "other", "projected": {"sources": [{"podCertificate": {}}]}}
                    ]
                }),
            ),
        );
        wait(|| status(&st, "pods/default/p")["phase"] == "Running").await;
        wait(|| reasons(&st).iter().any(|r| r == "FailedMount")).await;
        assert!(other_mounts.load(Ordering::Relaxed) >= 2);
    }

    #[tokio::test(start_paused = true)]
    async fn creates_and_deletes_containers() {
        let st = MemStore::new(1 << 22, 1024);
        let rt = Arc::new(Fake::with_images(&[]));
        let _t = start(&st, &rt, cfg("cd"));
        util::create(
            &st,
            "pods/default/p1",
            pod(
                "p1",
                "u-1",
                json!({"containers": [{"name": "c", "image": "nginx:alpine", "ports": [{"containerPort": 80}]}]}),
            ),
        );
        util::create(
            &st,
            "pods/default/other",
            json!({"metadata": {"name": "other", "namespace": "default", "uid": "u-x"}, "spec": {"nodeName": "n2", "containers": [{"name": "c", "image": "nginx:alpine"}]}}),
        );
        wait(|| {
            status(&st, "pods/default/p1")["phase"] == "Running"
                && util::pod_ready(&util::get(&st, "pods/default/p1").unwrap())
        })
        .await;
        let c = rt.by_name("krab_default_p1_c").unwrap();
        assert_eq!(c.labels["krab.io/uid"], "u-1");
        assert_eq!(c.labels["krab.io/managed"], "true");
        assert!(rt.by_name("krab_default_other_c").is_none());
        let s = status(&st, "pods/default/p1");
        assert_eq!(s["podIP"], "127.0.0.1");
        assert_eq!(s["podIPs"], json!([{"ip": "127.0.0.1"}]));
        assert_eq!(
            s["containerStatuses"][0]["containerID"],
            format!("fake://{}", c.id)
        );
        assert!(s["containerStatuses"][0]["state"]["running"].is_object());
        assert!(rt.st.lock().unwrap().networks.contains(&"krab".to_string()));
        let r = reasons(&st);
        for want in ["Pulling", "Pulled", "Created", "Started"] {
            assert!(r.contains(&want.to_string()), "{want} missing in {r:?}");
        }
        util::update(&st, "pods/default/p1", |p| {
            p["metadata"]["deletionTimestamp"] = json!(util::now_rfc());
            true
        });
        wait(|| rt.by_name("krab_default_p1_c").is_none() && st.get("pods/default/p1").is_none())
            .await;
        assert!(reasons(&st).contains(&"Killing".to_string()));
        util::create(
            &st,
            "pods/default/p2",
            pod(
                "p2",
                "u-2",
                json!({"containers": [{"name": "c", "image": "nginx:alpine"}]}),
            ),
        );
        wait(|| {
            rt.by_name("krab_default_p2_c")
                .is_some_and(|c| c.state == "running")
        })
        .await;
        util::delete(&st, "pods/default/p2");
        wait(|| rt.by_name("krab_default_p2_c").is_none()).await;
        wait(|| rt.st.lock().unwrap().networks.is_empty()).await;
    }

    #[tokio::test(start_paused = true)]
    async fn dual_stack_pod_publishes_both_pod_ips() {
        let st = MemStore::new(1 << 22, 1024);
        let rt = Arc::new(Fake::with_images(&[]));
        rt.st.lock().unwrap().pod6 = Some("fd00:10:244::5".into());
        let _t = start(&st, &rt, cfg("ds6"));
        util::create(
            &st,
            "pods/default/p1",
            pod(
                "p1",
                "u-1",
                json!({"containers": [{"name": "c", "image": "nginx:alpine"}]}),
            ),
        );
        wait(|| status(&st, "pods/default/p1")["phase"] == "Running").await;
        let s = status(&st, "pods/default/p1");
        assert_eq!(s["podIP"], "127.0.0.1");
        assert_eq!(
            s["podIPs"],
            json!([{"ip": "127.0.0.1"}, {"ip": "fd00:10:244::5"}])
        );
    }

    #[tokio::test(start_paused = true)]
    async fn recreated_pod_with_same_name_gets_new_container() {
        let st = MemStore::new(1 << 22, 1024);
        let rt = Arc::new(Fake::with_images(&["nginx:alpine"]));
        let _t = start(&st, &rt, cfg("re"));
        let spec = json!({"containers": [{"name": "c", "image": "nginx:alpine"}]});
        util::create(&st, "pods/default/p", pod("p", "old-uid", spec.clone()));
        wait(|| {
            rt.by_name("krab_default_p_c")
                .is_some_and(|c| c.state == "running")
        })
        .await;
        util::delete(&st, "pods/default/p");
        util::create(&st, "pods/default/p", pod("p", "new-uid", spec));
        wait(|| {
            rt.by_name("krab_default_p_c")
                .is_some_and(|c| c.labels["krab.io/uid"] == "new-uid" && c.state == "running")
                && status(&st, "pods/default/p")["phase"] == "Running"
        })
        .await;
        tokio::time::sleep(Duration::from_secs(15)).await;
        let all = rt.st.lock().unwrap().containers.len();
        assert_eq!(all, 1);
        assert_eq!(
            rt.by_name("krab_default_p_c").unwrap().labels["krab.io/uid"],
            "new-uid"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn restart_adopts_containers_and_recreates_changed_spec() {
        let st = MemStore::new(1 << 22, 1024);
        let rt = Arc::new(Fake::with_images(&["app:1", "app:2"]));
        let c = cfg("ad");
        let root = c.volume_root.clone();
        let t = start(&st, &rt, c);
        util::create(
            &st,
            "pods/default/p",
            pod(
                "p",
                "u-ad",
                json!({"containers": [{"name": "c", "image": "app:1"}]}),
            ),
        );
        wait(|| rt.running().len() == 1).await;
        let first = rt.by_name("krab_default_p_c").unwrap().id;
        drop(t);
        util::update(&st, "pods/default/p", |p| {
            p["status"]["containerStatuses"][0]["restartCount"] = json!(3);
            true
        });
        let mut c = cfg("ad");
        c.volume_root = root.clone();
        let t = start(&st, &rt, c);
        tokio::time::sleep(Duration::from_secs(15)).await;
        assert_eq!(rt.by_name("krab_default_p_c").unwrap().id, first);
        assert_eq!(rt.count("create"), 1);
        assert_eq!(rt.count("stop"), 0);
        assert_eq!(
            status(&st, "pods/default/p")["containerStatuses"][0]["restartCount"],
            3
        );
        drop(t);
        util::update(&st, "pods/default/p", |p| {
            p["spec"]["containers"][0]["image"] = json!("app:2");
            true
        });
        let mut c = cfg("ad");
        c.volume_root = root;
        let _t = start(&st, &rt, c);
        wait(|| {
            rt.by_name("krab_default_p_c")
                .is_some_and(|c| c.image == "app:2" && c.state == "running")
        })
        .await;
        assert_eq!(rt.count("create"), 2);
        assert!(rt.by_name("krab_default_p_c").unwrap().id != first);
        wait(|| status(&st, "pods/default/p")["containerStatuses"][0]["restartCount"] == 4).await;
    }

    #[tokio::test(start_paused = true)]
    async fn adopt_counts_initial_delay_from_the_container_start() {
        let st = MemStore::new(1 << 22, 1024);
        let rt = Arc::new(Fake::with_images(&["app:1"]));
        {
            // The container has been running for 130 s from the old agent;
            // its readinessProbe initial delay of 120 s was already spent.
            // The elapsed stays under any plausible host monotonic uptime so
            // the checked_sub backdate cannot silently underflow here.
            let mut s = rt.st.lock().unwrap();
            let mut labels = BTreeMap::new();
            labels.insert("krab.io/managed".into(), "true".into());
            labels.insert("krab.io/uid".into(), "u-delay".into());
            labels.insert("krab.io/container".into(), "c".into());
            s.containers.insert(
                "old".into(),
                krab_runtime::ContainerInfo {
                    id: "old".into(),
                    name: "krab_default_p_c".into(),
                    image: "app:1".into(),
                    state: "running".into(),
                    started_at: util::rfc3339(util::now_secs() - 130),
                    labels,
                    ..Default::default()
                },
            );
        }
        let _t = start(&st, &rt, cfg("delay"));
        util::create(
            &st,
            "pods/default/p",
            pod(
                "p",
                "u-delay",
                json!({"containers": [{"name": "c", "image": "app:1",
                "readinessProbe": {
                    "exec": {"command": ["true"]}, "initialDelaySeconds": 120
                }}]}),
            ),
        );
        wait(|| util::pod_ready(&util::get(&st, "pods/default/p").unwrap())).await;
        assert_eq!(rt.count("create"), 0, "the adopted container stays");
        assert_eq!(rt.count("stop"), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn added_container_restarts_the_pod_like_kubelet() {
        let st = MemStore::new(1 << 22, 1024);
        let rt = Arc::new(Fake::with_images(&["app:1", "app:2"]));
        let _t = start(&st, &rt, cfg("shape-add"));
        util::create(
            &st,
            "pods/default/p",
            pod(
                "p",
                "u-sha",
                json!({"containers": [{"name": "c1", "image": "app:1"}]}),
            ),
        );
        wait(|| {
            rt.by_name("krab_default_p_c1")
                .is_some_and(|c| c.state == "running")
        })
        .await;
        let first = rt.by_name("krab_default_p_c1").unwrap().id;
        util::update(&st, "pods/default/p", |p| {
            p["spec"]["containers"]
                .as_array_mut()
                .unwrap()
                .push(json!({"name": "c2", "image": "app:2"}));
            true
        });
        wait(|| {
            rt.by_name("krab_default_p_c2")
                .is_some_and(|c| c.state == "running")
                && rt
                    .by_name("krab_default_p_c1")
                    .is_some_and(|c| c.id != first && c.state == "running")
        })
        .await;
        assert!(reasons(&st).iter().any(|r| r == "Killing"));
        assert_eq!(
            status(&st, "pods/default/p")["containerStatuses"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
    }

    #[tokio::test(start_paused = true)]
    async fn removed_container_is_stopped_by_pod_restart() {
        let st = MemStore::new(1 << 22, 1024);
        let rt = Arc::new(Fake::with_images(&["app:1", "app:2"]));
        let _t = start(&st, &rt, cfg("shape-del"));
        util::create(
            &st,
            "pods/default/p",
            pod(
                "p",
                "u-shd",
                json!({"containers": [
                    {"name": "c1", "image": "app:1"},
                    {"name": "c2", "image": "app:2"}
                ]}),
            ),
        );
        wait(|| {
            rt.by_name("krab_default_p_c1")
                .is_some_and(|c| c.state == "running")
                && rt
                    .by_name("krab_default_p_c2")
                    .is_some_and(|c| c.state == "running")
        })
        .await;
        util::update(&st, "pods/default/p", |p| {
            p["spec"]["containers"] = json!([{"name": "c1", "image": "app:1"}]);
            true
        });
        wait(|| rt.by_name("krab_default_p_c2").is_none()).await;
        wait(|| {
            rt.by_name("krab_default_p_c1")
                .is_some_and(|c| c.state == "running")
        })
        .await;
        assert_eq!(
            status(&st, "pods/default/p")["containerStatuses"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
    }

    #[tokio::test(start_paused = true)]
    async fn renamed_container_replaces_the_old_one() {
        let st = MemStore::new(1 << 22, 1024);
        let rt = Arc::new(Fake::with_images(&["app:1"]));
        let _t = start(&st, &rt, cfg("shape-ren"));
        util::create(
            &st,
            "pods/default/p",
            pod(
                "p",
                "u-shr",
                json!({"containers": [{"name": "old", "image": "app:1"}]}),
            ),
        );
        wait(|| {
            rt.by_name("krab_default_p_old")
                .is_some_and(|c| c.state == "running")
        })
        .await;
        util::update(&st, "pods/default/p", |p| {
            p["spec"]["containers"] = json!([{"name": "new", "image": "app:1"}]);
            true
        });
        wait(|| {
            rt.by_name("krab_default_p_old").is_none()
                && rt
                    .by_name("krab_default_p_new")
                    .is_some_and(|c| c.state == "running")
        })
        .await;
    }

    #[tokio::test(start_paused = true)]
    async fn restart_drops_containers_no_longer_in_the_spec() {
        let st = MemStore::new(1 << 22, 1024);
        let rt = Arc::new(Fake::with_images(&["app:1", "app:2"]));
        let c = cfg("adopt-del");
        let root = c.volume_root.clone();
        let t = start(&st, &rt, c);
        util::create(
            &st,
            "pods/default/p",
            pod(
                "p",
                "u-ado",
                json!({"containers": [
                    {"name": "c1", "image": "app:1"},
                    {"name": "c2", "image": "app:2"}
                ]}),
            ),
        );
        wait(|| {
            rt.by_name("krab_default_p_c1")
                .is_some_and(|x| x.state == "running")
                && rt
                    .by_name("krab_default_p_c2")
                    .is_some_and(|x| x.state == "running")
        })
        .await;
        drop(t);
        let first = rt.by_name("krab_default_p_c1").unwrap().id;
        util::update(&st, "pods/default/p", |p| {
            p["spec"]["containers"] = json!([{"name": "c1", "image": "app:1"}]);
            true
        });
        let mut c = cfg("adopt-del");
        c.volume_root = root;
        let _t = start(&st, &rt, c);
        wait(|| rt.by_name("krab_default_p_c2").is_none()).await;
        assert_eq!(rt.by_name("krab_default_p_c1").unwrap().id, first);
        assert_eq!(rt.count("create"), 2);
        assert_eq!(rt.count("stop"), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn probes_gate_readiness_and_restart() {
        let st = MemStore::new(1 << 22, 1024);
        let rt = Arc::new(Fake::with_images(&["app:1"]));
        let _t = start(&st, &rt, cfg("pr"));
        rt.set_exec("krab_default_p_c", 1);
        util::create(
            &st,
            "pods/default/p",
            pod(
                "p",
                "u-p",
                json!({"containers": [{"name": "c", "image": "app:1",
            "readinessProbe": {"exec": {"command": ["true"]}, "periodSeconds": 1, "failureThreshold": 1},
            "livenessProbe": {"exec": {"command": ["true"]}, "initialDelaySeconds": 30, "periodSeconds": 1, "failureThreshold": 2}}]}),
            ),
        );
        wait(|| status(&st, "pods/default/p")["phase"] == "Running").await;
        tokio::time::sleep(Duration::from_secs(3)).await;
        let p = util::get(&st, "pods/default/p").unwrap();
        assert!(!util::pod_ready(&p));
        assert_eq!(p["status"]["containerStatuses"][0]["ready"], false);
        assert!(reasons(&st).contains(&"Unhealthy".to_string()));
        rt.set_exec("krab_default_p_c", 0);
        wait(|| util::pod_ready(&util::get(&st, "pods/default/p").unwrap())).await;
        assert_eq!(rt.count("stop"), 0);
        rt.set_exec("krab_default_p_c", 1);
        wait(|| status(&st, "pods/default/p")["containerStatuses"][0]["restartCount"] == 1).await;
        assert!(rt.count("stop") >= 1);
        assert!(rt.count("start") >= 2);
        assert!(
            status(&st, "pods/default/p")["containerStatuses"][0]["lastState"]["terminated"]
                .is_object()
        );
    }

    #[test]
    fn probe_host_needs_opt_in_and_a_pod_address() {
        let net = krab_runtime::native::net::Subnet::parse("10.42.0.0/16").unwrap();
        let get = |h: &str| json!({"httpGet": {"port": 80, "host": h}});
        let at = |h: &str, n| probe::target(&get(h), "10.42.1.5", n);
        assert_eq!(at("", None).unwrap(), "10.42.1.5");
        assert_eq!(at("10.42.1.5", None).unwrap(), "10.42.1.5");
        assert!(at("10.42.2.9", None).is_err());
        assert_eq!(at("10.42.2.9", Some(net)).unwrap(), "10.42.2.9");
        for bad in ["127.0.0.1", "169.254.169.254", "10.43.0.1", "example.com"] {
            assert!(at(bad, Some(net)).is_err(), "{bad}");
        }
    }

    #[tokio::test]
    async fn https_probe_reads_the_status_over_tls() {
        let dir = std::env::temp_dir().join(format!("krab-probe-tls-{}", util::rand_suffix(6)));
        let pki = krab_tls::pki::ensure(&dir, "127.0.0.1", &[]).unwrap();
        let acceptor = krab_tls::tls::acceptor_for(
            &pki.server_cert_pem,
            &pki.server_key_pem,
            &pki.ca_cert_pem,
        )
        .unwrap();
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            loop {
                let (s, _) = l.accept().await.unwrap();
                let Ok(mut s) = acceptor.accept(s).await else {
                    continue;
                };
                let mut buf = [0u8; 1024];
                let n = s.read(&mut buf).await.unwrap();
                let code = if buf[..n].starts_with(b"GET /ok ") {
                    "200 OK"
                } else {
                    "503 Down"
                };
                let reply = format!("HTTP/1.1 {code}\r\nContent-Length: 0\r\n\r\n");
                s.write_all(reply.as_bytes()).await.unwrap();
                s.shutdown().await.unwrap();
            }
        });
        let rt = Fake::default();
        let c = json!({});
        let get = |path: &str| json!({"httpGet": {"path": path, "port": port, "scheme": "HTTPS"}});
        assert_eq!(
            probe::run(&rt, "x", &c, &get("/ok"), "127.0.0.1").await,
            Ok(())
        );
        let down = probe::run(&rt, "x", &c, &get("/down"), "127.0.0.1").await;
        assert!(down.unwrap_err().contains("503"));
    }

    #[tokio::test(start_paused = true)]
    async fn unsafe_sysctl_fails_the_pod() {
        let st = MemStore::new(1 << 22, 1024);
        let rt = Arc::new(Fake::with_images(&["app:1"]));
        let _t = start(&st, &rt, cfg("sysctl"));
        util::create(
            &st,
            "pods/default/p",
            pod(
                "p",
                "u-sys",
                json!({"securityContext": {"sysctls": [{"name": "kernel.msgmax", "value": "1"}]},
                    "containers": [{"name": "c", "image": "app:1"}]}),
            ),
        );
        wait(|| {
            let p = util::get(&st, "pods/default/p").unwrap();
            p["status"]["phase"] == "Failed" && p["status"]["reason"] == "SysctlForbidden"
        })
        .await;
        assert!(reasons(&st).contains(&"SysctlForbidden".to_string()));
    }

    #[tokio::test(start_paused = true)]
    async fn unsafe_sysctl_terminates_containers_from_before_the_gate() {
        let st = MemStore::new(1 << 22, 1024);
        let rt = Arc::new(Fake::with_images(&["app:1"]));
        {
            // The Pod started before the safe list existed (pre-0.2.9 agent).
            let mut s = rt.st.lock().unwrap();
            let mut labels = BTreeMap::new();
            labels.insert("krab.io/managed".into(), "true".into());
            labels.insert("krab.io/uid".into(), "u-sys".into());
            labels.insert("krab.io/container".into(), "c".into());
            s.containers.insert(
                "old".into(),
                krab_runtime::ContainerInfo {
                    id: "old".into(),
                    name: "krab_default_p_c".into(),
                    image: "app:1".into(),
                    state: "running".into(),
                    labels,
                    ..Default::default()
                },
            );
        }
        let _t = start(&st, &rt, cfg("sysctl-teardown"));
        util::create(
            &st,
            "pods/default/p",
            pod(
                "p",
                "u-sys",
                json!({"securityContext": {"sysctls": [{"name": "kernel.msgmax", "value": "1"}]},
                    "containers": [{"name": "c", "image": "app:1"}]}),
            ),
        );
        wait(|| util::get(&st, "pods/default/p").unwrap()["status"]["reason"] == "SysctlForbidden")
            .await;
        assert!(
            rt.by_name("krab_default_p_c").is_none(),
            "containers started before the safe list must not survive the rejection"
        );
        assert_eq!(rt.count("create"), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn shared_process_namespace_fails_the_pod() {
        let st = MemStore::new(1 << 22, 1024);
        let rt = Arc::new(Fake::with_images(&["app:1"]));
        let _t = start(&st, &rt, cfg("pidns"));
        util::create(
            &st,
            "pods/default/p",
            pod(
                "p",
                "u-pid",
                json!({"shareProcessNamespace": true,
                    "containers": [{"name": "c", "image": "app:1"}]}),
            ),
        );
        wait(|| {
            let p = util::get(&st, "pods/default/p").unwrap();
            p["status"]["phase"] == "Failed"
                && p["status"]["reason"] == "UnexpectedAdmissionError"
                && p["status"]["message"]
                    .as_str()
                    .is_some_and(|m| m.contains("shareProcessNamespace"))
        })
        .await;
        assert!(reasons(&st).contains(&"UnexpectedAdmissionError".to_string()));
        assert_eq!(rt.count("create"), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn host_port_conflict_fails_the_pod() {
        let st = MemStore::new(1 << 22, 1024);
        let rt = Arc::new(Fake::with_images(&["app:1"]));
        rt.set_create_fail(
            std::io::ErrorKind::AddrInUse,
            "hostPort 21017/tcp is already used by another krab pod",
        );
        let _t = start(&st, &rt, cfg("hostport"));
        util::create(
            &st,
            "pods/default/p",
            pod(
                "p",
                "u-hp",
                json!({"containers": [{"name": "c", "image": "app:1",
                    "ports": [{"hostPort": 21017, "containerPort": 21017, "protocol": "TCP"}]}]}),
            ),
        );
        wait(|| {
            let p = util::get(&st, "pods/default/p").unwrap();
            p["status"]["phase"] == "Failed"
                && p["status"]["reason"] == "UnexpectedAdmissionError"
                && p["status"]["message"]
                    .as_str()
                    .is_some_and(|m| m.contains("hostPort 21017/tcp"))
        })
        .await;
        for _ in 0..50 {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let p = util::get(&st, "pods/default/p").unwrap();
        assert_eq!(p["status"]["phase"], "Failed");
        assert_eq!(
            reasons(&st)
                .iter()
                .filter(|r| r.as_str() == "UnexpectedAdmissionError")
                .count(),
            1
        );
    }

    #[tokio::test(start_paused = true)]
    async fn evicted_pod_publishes_a_terminal_status_when_killed() {
        let st = MemStore::new(1 << 22, 1024);
        let rt = Arc::new(Fake::with_images(&["app:1"]));
        let _t = start(&st, &rt, cfg("evict-status"));
        util::create(
            &st,
            "pods/default/p",
            pod(
                "p",
                "u-ev",
                json!({"containers": [{"name": "c", "image": "app:1"}]}),
            ),
        );
        wait(|| {
            status(&st, "pods/default/p")["conditions"]
                .as_array()
                .is_some_and(|cs| {
                    cs.iter()
                        .any(|c| c["type"] == "Ready" && c["status"] == "True")
                })
        })
        .await;
        util::update(&st, "pods/default/p", |p| {
            p["metadata"]["annotations"]["krab.io/evict"] =
                json!("The node was low on resource: memory.");
            true
        });
        wait(|| status(&st, "pods/default/p")["reason"] == "Evicted").await;
        let p = util::get(&st, "pods/default/p").expect("evicted pod stays until deleted");
        assert_eq!(p["status"]["phase"], "Failed");
        for kind in ["Ready", "ContainersReady"] {
            let cnd = p["status"]["conditions"]
                .as_array()
                .unwrap()
                .iter()
                .find(|x| x["type"] == kind)
                .unwrap();
            assert_eq!(cnd["status"], "False");
            assert_eq!(cnd["reason"], "Evicted");
        }
        let cs = &p["status"]["containerStatuses"][0];
        assert_eq!(cs["state"]["terminated"]["exitCode"], 137);
        assert_eq!(cs["ready"], false);
        assert_eq!(cs["started"], false);
        assert!(rt.running().is_empty());
        assert!(reasons(&st).contains(&"Evicted".to_string()));
    }

    #[tokio::test(start_paused = true)]
    async fn an_edit_after_a_terminal_phase_restarts_the_worker() {
        let st = MemStore::new(1 << 22, 1024);
        let rt = Arc::new(Fake::with_images(&["app:1", "app:2"]));
        let _t = start(&st, &rt, cfg("terminal-edit"));
        util::create(
            &st,
            "pods/default/p",
            pod(
                "p",
                "u-te",
                json!({"containers": [{"name": "c", "image": "app:1"}]}),
            ),
        );
        wait(|| {
            status(&st, "pods/default/p")["conditions"]
                .as_array()
                .is_some_and(|cs| {
                    cs.iter()
                        .any(|c| c["type"] == "Ready" && c["status"] == "True")
                })
        })
        .await;
        util::update(&st, "pods/default/p", |p| {
            p["metadata"]["annotations"]["krab.io/evict"] =
                json!("The node was low on resource: memory.");
            true
        });
        wait(|| status(&st, "pods/default/p")["reason"] == "Evicted").await;
        let before = rt.count("create");
        util::delete(&st, "pods/default/p");
        util::create(
            &st,
            "pods/default/p",
            pod(
                "p",
                "u-te",
                json!({"containers": [{"name": "c", "image": "app:2"}]}),
            ),
        );
        wait(|| {
            rt.count("create") > before
                && status(&st, "pods/default/p")["conditions"]
                    .as_array()
                    .is_some_and(|cs| {
                        cs.iter()
                            .any(|c| c["type"] == "Ready" && c["status"] == "True")
                    })
        })
        .await;
        let started = status(&st, "pods/default/p");
        assert_eq!(rt.by_name("krab_default_p_c").unwrap().image, "app:2");
        assert_eq!(started["containerStatuses"][0]["restartCount"], 0);
        assert!(
            reasons(&st)
                .iter()
                .filter(|r| r.as_str() == "Evicted")
                .count()
                >= 1
        );
    }

    #[tokio::test(start_paused = true)]
    async fn an_edit_during_the_kill_grace_restarts_the_pod() {
        let st = MemStore::new(1 << 22, 1024);
        let rt = Arc::new(Fake::with_images(&["app:1", "app:2"]));
        rt.st.lock().unwrap().stop_gate = Some(Arc::new(tokio::sync::Semaphore::new(0)));
        let _t = start(&st, &rt, cfg("grace-edit"));
        util::create(
            &st,
            "pods/default/p",
            pod(
                "p",
                "u-ge",
                json!({
                    "terminationGracePeriodSeconds": 600,
                    "containers": [{"name": "c", "image": "app:1"}]
                }),
            ),
        );
        util::update(&st, "pods/default/p", |p| {
            p["metadata"]["annotations"] =
                json!({"krab.io/static-hash": "11111111111111111111111111111111"});
            true
        });
        wait(|| {
            status(&st, "pods/default/p")["conditions"]
                .as_array()
                .is_some_and(|cs| {
                    cs.iter()
                        .any(|c| c["type"] == "Ready" && c["status"] == "True")
                })
        })
        .await;
        let before = rt.count("create");
        util::update(&st, "pods/default/p", |p| {
            p["metadata"]["annotations"]["krab.io/evict"] =
                json!("The node was low on resource: memory.");
            true
        });
        wait(|| rt.count("stop") == 1).await;
        util::update(&st, "pods/default/p", |p| {
            p["metadata"]["annotations"] =
                json!({"krab.io/static-hash": "22222222222222222222222222222222"});
            p["spec"] = json!({
                "terminationGracePeriodSeconds": 600,
                "containers": [{"name": "c", "image": "app:2"}],
                "nodeName": "n1",
            });
            true
        });
        let permits = rt.st.lock().unwrap().stop_gate.take().unwrap();
        permits.add_permits(1);
        drop(permits);
        wait(|| {
            rt.count("create") == before + 1
                && status(&st, "pods/default/p")["conditions"]
                    .as_array()
                    .is_some_and(|cs| {
                        cs.iter()
                            .any(|c| c["type"] == "Ready" && c["status"] == "True")
                    })
        })
        .await;
        let started = status(&st, "pods/default/p");
        assert_eq!(started["phase"], "Running");
        assert_eq!(rt.by_name("krab_default_p_c").unwrap().image, "app:2");
        assert_eq!(rt.running().len(), 1);
        assert_eq!(started["containerStatuses"][0]["restartCount"], 0);
    }

    #[tokio::test(start_paused = true)]
    async fn deadline_exceeded_publishes_a_terminal_status_when_killed() {
        let st = MemStore::new(1 << 22, 1024);
        let rt = Arc::new(Fake::with_images(&["app:1"]));
        let _t = start(&st, &rt, cfg("deadline-status"));
        util::create(
            &st,
            "pods/default/p",
            pod(
                "p",
                "u-dl",
                json!({"activeDeadlineSeconds": 60,
                    "containers": [{"name": "c", "image": "app:1"}]}),
            ),
        );
        wait(|| {
            status(&st, "pods/default/p")["conditions"]
                .as_array()
                .is_some_and(|cs| {
                    cs.iter()
                        .any(|c| c["type"] == "Ready" && c["status"] == "True")
                })
        })
        .await;
        util::update(&st, "pods/default/p", |p| {
            p["status"]["startTime"] = json!(util::rfc3339(util::now_secs() - 120));
            true
        });
        wait(|| status(&st, "pods/default/p")["reason"] == "DeadlineExceeded").await;
        let p = util::get(&st, "pods/default/p").expect("expired pod stays until deleted");
        assert_eq!(p["status"]["phase"], "Failed");
        for kind in ["Ready", "ContainersReady"] {
            let cnd = p["status"]["conditions"]
                .as_array()
                .unwrap()
                .iter()
                .find(|x| x["type"] == kind)
                .unwrap();
            assert_eq!(cnd["status"], "False");
            assert_eq!(cnd["reason"], "DeadlineExceeded");
        }
        let cs = &p["status"]["containerStatuses"][0];
        assert_eq!(cs["state"]["terminated"]["exitCode"], 137);
        assert_eq!(cs["ready"], false);
        assert!(rt.running().is_empty());
        assert!(reasons(&st).contains(&"DeadlineExceeded".to_string()));
    }

    #[tokio::test(start_paused = true)]
    async fn shared_process_namespace_terminates_containers_from_before_the_gate() {
        let st = MemStore::new(1 << 22, 1024);
        let rt = Arc::new(Fake::with_images(&["app:1"]));
        {
            // The Pod started while the field was still silently ignored.
            let mut s = rt.st.lock().unwrap();
            let mut labels = BTreeMap::new();
            labels.insert("krab.io/managed".into(), "true".into());
            labels.insert("krab.io/uid".into(), "u-pid".into());
            labels.insert("krab.io/container".into(), "c".into());
            s.containers.insert(
                "old".into(),
                krab_runtime::ContainerInfo {
                    id: "old".into(),
                    name: "krab_default_p_c".into(),
                    image: "app:1".into(),
                    state: "running".into(),
                    labels,
                    ..Default::default()
                },
            );
        }
        let _t = start(&st, &rt, cfg("pidns-teardown"));
        util::create(
            &st,
            "pods/default/p",
            pod(
                "p",
                "u-pid",
                json!({"shareProcessNamespace": true,
                    "containers": [{"name": "c", "image": "app:1"}]}),
            ),
        );
        wait(|| {
            util::get(&st, "pods/default/p").unwrap()["status"]["reason"]
                == "UnexpectedAdmissionError"
        })
        .await;
        assert!(
            rt.by_name("krab_default_p_c").is_none(),
            "containers adopted across an upgrade must not survive the rejection"
        );
        assert_eq!(rt.count("create"), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn readiness_gates_hold_ready() {
        let st = MemStore::new(1 << 22, 1024);
        let rt = Arc::new(Fake::with_images(&["app:1"]));
        let _t = start(&st, &rt, cfg("rg"));
        util::create(
            &st,
            "pods/default/p",
            pod(
                "p",
                "u-rg",
                json!({"readinessGates": [{"conditionType": "example.com/ready"}, {"conditionType": "example.com/target"}],
            "containers": [{"name": "c", "image": "app:1"}]}),
            ),
        );
        wait(|| {
            let p = util::get(&st, "pods/default/p").unwrap();
            p["status"]["phase"] == "Running"
                && util::condition(&p, "ContainersReady").is_some_and(|c| c["status"] == "True")
                && util::condition(&p, "Ready").is_some_and(|c| {
                    c["status"] == "False" && c["reason"] == "ReadinessGatesNotReady"
                })
        })
        .await;
        assert!(!util::pod_ready(&util::get(&st, "pods/default/p").unwrap()));
        let gate = |t: &'static str, v: &'static str| {
            move |p: &mut Value| {
                let cs = p["status"]["conditions"].as_array_mut().unwrap();
                cs.retain(|c| c["type"] != t);
                cs.push(json!({"type": t, "status": v}));
                true
            }
        };
        util::update(&st, "pods/default/p", gate("example.com/ready", "True"));
        util::update(&st, "pods/default/p", gate("example.com/target", "Unknown"));
        wait(|| {
            let p = util::get(&st, "pods/default/p").unwrap();
            util::condition(&p, "Ready").is_some_and(|c| {
                c["status"] == "False"
                    && util::s(c, "/message").contains("example.com/target")
                    && !util::s(c, "/message").contains("example.com/ready")
            })
        })
        .await;
        util::update(&st, "pods/default/p", gate("example.com/target", "True"));
        wait(|| {
            util::condition(&util::get(&st, "pods/default/p").unwrap(), "Ready")
                .is_some_and(|c| c["status"] == "True")
        })
        .await;
        util::update(&st, "pods/default/p", |p| {
            p["status"]["conditions"]
                .as_array_mut()
                .unwrap()
                .retain(|c| c["type"] != "example.com/ready");
            true
        });
        wait(|| {
            let p = util::get(&st, "pods/default/p").unwrap();
            util::condition(&p, "Ready").is_some_and(|c| c["status"] == "False")
                && util::condition(&p, "ContainersReady").is_some_and(|c| c["status"] == "True")
                && p["status"]["phase"] == "Running"
        })
        .await;
    }

    #[tokio::test(start_paused = true)]
    async fn restart_policy_and_backoff() {
        let st = MemStore::new(1 << 22, 1024);
        let rt = Arc::new(Fake::with_images(&["app:1"]));
        let _t = start(&st, &rt, cfg("rs"));
        util::create(
            &st,
            "pods/default/a",
            pod(
                "a",
                "u-a",
                json!({"containers": [{"name": "c", "image": "app:1"}]}),
            ),
        );
        util::create(
            &st,
            "pods/default/n",
            pod(
                "n",
                "u-n",
                json!({"restartPolicy": "Never", "containers": [{"name": "c", "image": "app:1"}]}),
            ),
        );
        wait(|| rt.running().len() == 2).await;
        rt.set_state("krab_default_a_c", "exited", 1);
        rt.set_state("krab_default_n_c", "exited", 0);
        wait(|| {
            status(&st, "pods/default/a")["containerStatuses"][0]["state"]["waiting"]["reason"]
                == "CrashLoopBackOff"
        })
        .await;
        wait(|| status(&st, "pods/default/a")["containerStatuses"][0]["restartCount"] == 1).await;
        assert_eq!(rt.by_name("krab_default_a_c").unwrap().state, "running");
        assert!(reasons(&st).contains(&"BackOff".to_string()));
        wait(|| status(&st, "pods/default/n")["phase"] == "Succeeded").await;
        assert_eq!(rt.by_name("krab_default_n_c").unwrap().state, "exited");
    }

    #[tokio::test(start_paused = true)]
    async fn backoff_rank_decays_after_healthy_run() {
        let st = MemStore::new(1 << 22, 1024);
        let rt = Arc::new(Fake::with_images(&["app:1"]));
        let _t = start(&st, &rt, cfg("decay"));
        util::create(
            &st,
            "pods/default/p",
            pod(
                "p",
                "u-decay",
                json!({"containers": [{"name": "c", "image": "app:1"}]}),
            ),
        );
        wait(|| {
            rt.by_name("krab_default_p_c")
                .is_some_and(|c| c.state == "running")
        })
        .await;
        rt.set_state("krab_default_p_c", "exited", 1);
        wait(|| {
            status(&st, "pods/default/p")["containerStatuses"][0]["state"]["waiting"]["reason"]
                == "CrashLoopBackOff"
        })
        .await;
        wait(|| {
            rt.by_name("krab_default_p_c")
                .is_some_and(|c| c.state == "running")
                && status(&st, "pods/default/p")["containerStatuses"][0]["restartCount"] == 1
        })
        .await;
        tokio::time::sleep(Duration::from_secs(601)).await;
        rt.set_state("krab_default_p_c", "exited", 1);
        wait(|| {
            status(&st, "pods/default/p")["containerStatuses"][0]["state"]["waiting"]["reason"]
                == "CrashLoopBackOff"
        })
        .await;
        let t0 = tokio::time::Instant::now();
        wait(|| {
            rt.by_name("krab_default_p_c")
                .is_some_and(|c| c.state == "running")
                && status(&st, "pods/default/p")["containerStatuses"][0]["restartCount"] == 2
        })
        .await;
        assert!(
            t0.elapsed() < Duration::from_secs(15),
            "the backoff rank must decay after 10 min without backoff events, waited {}s",
            t0.elapsed().as_secs_f64(),
        );
    }

    #[tokio::test(start_paused = true)]
    async fn recreate_hands_off_the_container_to_the_new_uid() {
        let st = MemStore::new(1 << 22, 1024);
        let rt = Arc::new(Fake::with_images(&["app:1"]));
        {
            // The old Pod's container, still held by its terminating worker:
            // the orphan sweep skips it, so only the old worker can remove it.
            let mut s = rt.st.lock().unwrap();
            let mut labels = BTreeMap::new();
            labels.insert("krab.io/managed".into(), "true".into());
            labels.insert("krab.io/uid".into(), "u-old".into());
            labels.insert("krab.io/container".into(), "c".into());
            s.containers.insert(
                "old".into(),
                krab_runtime::ContainerInfo {
                    id: "old".into(),
                    name: "krab_default_p_c".into(),
                    image: "app:1".into(),
                    state: "running".into(),
                    labels,
                    ..Default::default()
                },
            );
        }
        let mut c = cfg("recreate");
        c.resync = Duration::from_secs(3600);
        let _t = start(&st, &rt, c);
        util::create(
            &st,
            "pods/default/p",
            pod(
                "p",
                "u-new",
                json!({"containers": [{"name": "c", "image": "app:1"}]}),
            ),
        );
        wait(|| {
            status(&st, "pods/default/p")["containerStatuses"][0]["state"]["waiting"]["reason"]
                == "CreateContainerError"
        })
        .await;
        let left = rt.by_name("krab_default_p_c").unwrap();
        assert_eq!(left.labels["krab.io/uid"], "u-old");
        assert_eq!(
            rt.count("remove"),
            0,
            "the old pod's container must survive"
        );
        rt.remove("old", true).await.unwrap();
        wait(|| {
            rt.by_name("krab_default_p_c")
                .is_some_and(|c| c.state == "running" && c.labels["krab.io/uid"] == "u-new")
        })
        .await;
    }

    #[tokio::test(start_paused = true)]
    async fn restart_waits_for_network_policy() {
        let st = MemStore::new(1 << 22, 1024);
        let rt = Arc::new(Fake::with_images(&["app:1"]));
        let c = cfg("np-restart");
        let root = c.volume_root.clone();
        let t = start(&st, &rt, c);
        util::create(
            &st,
            "pods/default/p",
            pod(
                "p",
                "u-np",
                json!({"containers": [{"name": "c", "image": "app:1"}]}),
            ),
        );
        wait(|| rt.running().len() == 1).await;
        drop(t);
        rt.set_state("krab_default_p_c", "exited", 1);
        rt.set_ip6("krab_default_p_c", "fd00::2");
        let (gate, mut recv) = tokio::sync::mpsc::channel(1);
        let mut c = cfg("np-restart");
        c.volume_root = root;
        c.gate = Some(gate);
        let _t = start(&st, &rt, c);

        let PodGateRequest::Start { pod: pending, done } =
            tokio::time::timeout(Duration::from_secs(20), recv.recv())
                .await
                .expect("restart did not ask for network policy")
                .unwrap()
        else {
            panic!("expected start admission");
        };
        assert_eq!(pending["metadata"]["uid"], "u-np");
        assert_eq!(
            pending["status"]["podIPs"],
            json!([{"ip": pending["status"]["podIP"]}, {"ip": "fd00::2"}])
        );
        assert_eq!(rt.count("start"), 1);
        done.send(()).unwrap();
        wait(|| rt.count("start") == 2).await;
        assert_eq!(rt.running().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_pauses_pod_admission_until_cancelled() {
        let st = MemStore::new(1 << 22, 1024);
        let rt = Arc::new(Fake::with_images(&["app:1"]));
        let shutdown = Arc::new(ShutdownState::new(Duration::from_secs(3600)));
        shutdown.trigger();
        let mut c = cfg("shutdown-admission");
        c.shutdown = Some(shutdown.clone());
        let _t = start(&st, &rt, c);
        util::create(
            &st,
            "pods/default/p",
            pod(
                "p",
                "uid-shutdown",
                json!({"containers": [{"name": "c", "image": "app:1"}]}),
            ),
        );
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert_eq!(rt.count("create"), 0);
        assert_eq!(rt.count("start"), 0);
        assert_eq!(rt.count("stop"), 0);
        assert_ne!(
            util::get(&st, "pods/default/p").unwrap()["status"]["phase"],
            "Failed"
        );

        shutdown.cancel();
        wait(|| rt.count("start") == 1).await;
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_blocks_restart_after_network_admission() {
        let st = MemStore::new(1 << 22, 1024);
        let rt = Arc::new(Fake::with_images(&["app:1"]));
        let c = cfg("shutdown-during-admission");
        let root = c.volume_root.clone();
        let t = start(&st, &rt, c);
        util::create(
            &st,
            "pods/default/p",
            pod(
                "p",
                "uid-shutdown",
                json!({"containers": [{"name": "c", "image": "app:1"}]}),
            ),
        );
        wait(|| rt.running().len() == 1).await;
        drop(t);
        rt.set_state("krab_default_p_c", "exited", 1);

        let shutdown = Arc::new(ShutdownState::new(Duration::from_secs(3600)));
        let (gate, mut recv) = tokio::sync::mpsc::channel(1);
        let mut c = cfg("shutdown-during-admission");
        c.volume_root = root;
        c.gate = Some(gate);
        c.shutdown = Some(shutdown.clone());
        let _t = start(&st, &rt, c);
        let Some(PodGateRequest::Start { done, .. }) =
            tokio::time::timeout(Duration::from_secs(20), recv.recv())
                .await
                .expect("pod did not request network policy")
        else {
            panic!("expected start admission");
        };
        shutdown.trigger();
        done.send(()).unwrap();
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert_eq!(rt.count("start"), 1);
        assert!(rt.running().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_stops_pods_and_publishes_terminal_status() {
        let st = MemStore::new(1 << 22, 1024);
        let rt = Arc::new(Fake::with_images(&["app:1"]));
        let shutdown = Arc::new(ShutdownState::new(Duration::from_secs(20)));
        let mut c = cfg("shutdown-stop");
        c.shutdown = Some(shutdown.clone());
        let _t = start(&st, &rt, c);
        util::create(
            &st,
            "pods/default/p",
            pod(
                "p",
                "uid-shutdown",
                json!({
                    "terminationGracePeriodSeconds": 12,
                    "containers": [{"name": "c", "image": "app:1"}]
                }),
            ),
        );
        wait(|| rt.running().len() == 1).await;
        shutdown.trigger();
        wait(|| status(&st, "pods/default/p")["phase"] == "Failed").await;
        assert!(rt.running().is_empty());
        assert_eq!(rt.count("stop"), 1);
        assert_eq!(rt.st.lock().unwrap().stop_timeouts[0].1, 12);
        assert_eq!(rt.count("remove"), 1);
        let p = util::get(&st, "pods/default/p").expect("pod object must survive shutdown");
        assert_eq!(p["status"]["phase"], "Failed");
        let ready = p["status"]["conditions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|x| x["type"] == "Ready")
            .unwrap();
        assert_eq!(ready["status"], "False");
        assert_eq!(ready["reason"], "NodeShutdown");
        let cs = &p["status"]["containerStatuses"][0];
        assert_eq!(cs["name"], "c");
        assert_eq!(cs["state"]["terminated"]["exitCode"], 137);
        assert_eq!(cs["ready"], false);
        assert!(reasons(&st).contains(&"Killing".to_string()));
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_deadline_caps_container_stop_timeout() {
        let st = MemStore::new(1 << 22, 1024);
        let rt = Arc::new(Fake::with_images(&["app:1"]));
        let shutdown = Arc::new(ShutdownState::new(Duration::from_secs(5)));
        let mut c = cfg("shutdown-deadline");
        c.shutdown = Some(shutdown.clone());
        let _t = start(&st, &rt, c);
        util::create(
            &st,
            "pods/default/p",
            pod(
                "p",
                "uid-shutdown",
                json!({
                    "terminationGracePeriodSeconds": 30,
                    "containers": [{"name": "c", "image": "app:1"}]
                }),
            ),
        );
        wait(|| rt.running().len() == 1).await;
        shutdown.trigger();
        wait(|| rt.count("stop") == 1).await;
        assert_eq!(rt.st.lock().unwrap().stop_timeouts[0].1, 3);
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_stops_critical_pods_after_regular_ones() {
        let st = MemStore::new(1 << 22, 1024);
        let rt = Arc::new(Fake::with_images(&["app:1"]));
        let shutdown = Arc::new(ShutdownState::new(Duration::from_secs(30)));
        let mut c = cfg("shutdown-order");
        c.shutdown = Some(shutdown.clone());
        let _t = start(&st, &rt, c);
        util::create(
            &st,
            "pods/default/regular",
            pod(
                "regular",
                "u-regular",
                json!({"containers": [{"name": "c", "image": "app:1"}]}),
            ),
        );
        util::create(
            &st,
            "pods/default/critical",
            pod(
                "critical",
                "u-critical",
                json!({
                    "priorityClassName": "system-node-critical",
                    "containers": [{"name": "c", "image": "app:1"}]
                }),
            ),
        );
        wait(|| rt.running().len() == 2).await;
        let regular_id = rt.by_name("krab_default_regular_c").unwrap().id;
        let critical_id = rt.by_name("krab_default_critical_c").unwrap().id;
        tokio::time::sleep(Duration::from_secs(10)).await;
        shutdown.trigger();
        wait(|| rt.count("stop") == 2).await;
        let timeouts = rt.st.lock().unwrap().stop_timeouts.clone();
        assert_eq!(
            timeouts,
            vec![(regular_id.clone(), 20), (critical_id.clone(), 30),]
        );
        wait(|| status(&st, "pods/default/regular")["phase"] == "Failed").await;
        wait(|| status(&st, "pods/default/critical")["phase"] == "Failed").await;
        assert!(rt.running().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_completed_pod_releases_the_regular_shutdown_guard() {
        let st = MemStore::new(1 << 22, 1024);
        let rt = Arc::new(Fake::with_images(&["app:1"]));
        let shutdown = Arc::new(ShutdownState::new(Duration::from_secs(3600)));
        let mut c = cfg("shutdown-guard");
        c.shutdown = Some(shutdown.clone());
        let _t = start(&st, &rt, c);
        util::create(
            &st,
            "pods/default/p",
            pod(
                "p",
                "u-guard",
                json!({"restartPolicy": "Never", "containers": [{"name": "c", "image": "app:1"}]}),
            ),
        );
        wait(|| shutdown.regular_active.load(Ordering::Acquire) == 1).await;
        rt.set_state("krab_default_p_c", "exited", 0);
        wait(|| status(&st, "pods/default/p")["phase"] == "Succeeded").await;
        wait(|| shutdown.regular_active.load(Ordering::Acquire) == 0).await;
        shutdown.trigger();
        assert!(shutdown.regular_phase_over());
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_terminates_sidecar_and_ephemeral_containers_in_the_status() {
        let st = MemStore::new(1 << 22, 1024);
        let rt = Arc::new(Fake::with_images(&["app:1", "side:1", "debug:1"]));
        let shutdown = Arc::new(ShutdownState::new(Duration::from_secs(20)));
        let mut c = cfg("shutdown-sidecar");
        c.shutdown = Some(shutdown.clone());
        let _t = start(&st, &rt, c);
        util::create(
            &st,
            "pods/default/p",
            pod(
                "p",
                "u-sidecar",
                json!({
                    "initContainers": [{"name": "s", "image": "side:1", "restartPolicy": "Always"}],
                    "containers": [{"name": "c", "image": "app:1"}]
                }),
            ),
        );
        wait(|| util::pod_ready(&util::get(&st, "pods/default/p").unwrap())).await;
        util::update(&st, "pods/default/p", |p| {
            p["spec"]["ephemeralContainers"] =
                json!([{"name": "dbg", "image": "debug:1", "stdin": true, "tty": true}]);
            true
        });
        wait(|| {
            rt.by_name("krab_default_p_dbg")
                .is_some_and(|c| c.state == "running")
        })
        .await;
        shutdown.trigger();
        wait(|| status(&st, "pods/default/p")["phase"] == "Failed").await;
        assert!(rt.running().is_empty());
        let p = util::get(&st, "pods/default/p").unwrap();
        for (field, name) in [
            ("containerStatuses", "c"),
            ("initContainerStatuses", "s"),
            ("ephemeralContainerStatuses", "dbg"),
        ] {
            let cs = p["status"][field]
                .as_array()
                .unwrap()
                .iter()
                .find(|cs| cs["name"] == name)
                .unwrap();
            assert_eq!(cs["state"]["terminated"]["exitCode"], 137, "{field}/{name}");
            assert_eq!(cs["ready"], false, "{field}/{name}");
            assert_eq!(cs["started"], false, "{field}/{name}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn teardown_waits_the_full_grace_period() {
        let st = MemStore::new(1 << 22, 1024);
        let rt = Arc::new(Fake::with_images(&["app:1"]));
        let _t = start(&st, &rt, cfg("grace"));
        util::create(
            &st,
            "pods/default/p",
            pod(
                "p",
                "u-grace",
                json!({
                    "terminationGracePeriodSeconds": 120,
                    "containers": [{"name": "c", "image": "app:1"}]
                }),
            ),
        );
        wait(|| {
            rt.by_name("krab_default_p_c")
                .is_some_and(|c| c.state == "running")
        })
        .await;
        util::delete_pod(&st, "pods/default/p");
        wait(|| rt.by_name("krab_default_p_c").is_none()).await;
        let timeouts = rt.st.lock().unwrap().stop_timeouts.clone();
        assert_eq!(
            timeouts.iter().map(|(_, t)| *t).collect::<Vec<_>>(),
            vec![120],
            "rt.stop must receive the full requested grace period, not a 30s cap",
        );
    }

    #[tokio::test(start_paused = true)]
    async fn prestop_hook_gets_the_remaining_grace() {
        let st = MemStore::new(1 << 22, 1024);
        let rt = Arc::new(Fake::with_images(&["app:1"]));
        let _t = start(&st, &rt, cfg("prestop"));
        util::create(
            &st,
            "pods/default/p",
            pod(
                "p",
                "u-prestop",
                json!({
                    "terminationGracePeriodSeconds": 45,
                    "containers": [{
                        "name": "c",
                        "image": "app:1",
                        "lifecycle": {"preStop": {"exec": {"command": ["sleep", "40"]}}}
                    }]
                }),
            ),
        );
        wait(|| {
            rt.by_name("krab_default_p_c")
                .is_some_and(|c| c.state == "running")
        })
        .await;
        util::delete_pod(&st, "pods/default/p");
        wait(|| rt.by_name("krab_default_p_c").is_none()).await;
        assert_eq!(
            rt.st.lock().unwrap().stop_timeouts[0].1,
            5,
            "rt.stop must receive the grace left after the 40s hook ran inside the shared budget",
        );
        assert!(
            !reasons(&st).contains(&"FailedPreStopHook".to_string()),
            "a preStop hook finishing inside the remaining grace must complete, not be cut to 30s",
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_slow_prestop_hook_leaves_the_remaining_grace_for_the_other_containers() {
        let st = MemStore::new(1 << 22, 1024);
        let rt = Arc::new(Fake::with_images(&["app:1"]));
        let _t = start(&st, &rt, cfg("prestop-budget"));
        util::create(
            &st,
            "pods/default/p",
            pod(
                "p",
                "u-prestop-budget",
                json!({
                    "terminationGracePeriodSeconds": 50,
                    "containers": [
                        {"name": "a", "image": "app:1",
                         "lifecycle": {"preStop": {"exec": {"command": ["sleep", "40"]}}}},
                        {"name": "b", "image": "app:1",
                         "lifecycle": {"preStop": {"exec": {"command": ["sleep", "20"]}}}}
                    ]
                }),
            ),
        );
        wait(|| {
            rt.by_name("krab_default_p_a")
                .is_some_and(|c| c.state == "running")
                && rt
                    .by_name("krab_default_p_b")
                    .is_some_and(|c| c.state == "running")
        })
        .await;
        util::delete_pod(&st, "pods/default/p");
        wait(|| {
            rt.by_name("krab_default_p_a").is_none() && rt.by_name("krab_default_p_b").is_none()
        })
        .await;
        let timeouts = rt.st.lock().unwrap().stop_timeouts.clone();
        assert_eq!(
            timeouts.iter().map(|(_, t)| *t).collect::<Vec<_>>(),
            vec![10, 2],
            "the stops must share one grace budget: a gets the 10s left after its hook, \
             b's hook eats the rest and its stop keeps only the minimum grace",
        );
        assert!(
            reasons(&st).contains(&"FailedPreStopHook".to_string()),
            "b's hook outlives the shared deadline and must report failure",
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_plain_init_container_runs_its_prestop_hook_before_the_kill() {
        let st = MemStore::new(1 << 22, 1024);
        let rt = Arc::new(Fake::with_images(&["init:1", "app:1"]));
        let _t = start(&st, &rt, cfg("prestop-init"));
        util::create(
            &st,
            "pods/default/p",
            pod(
                "p",
                "u-prestop-init",
                json!({
                    "terminationGracePeriodSeconds": 45,
                    "initContainers": [{
                        "name": "i",
                        "image": "init:1",
                        "lifecycle": {"preStop": {"exec": {"command": ["sleep", "40"]}}}
                    }],
                    "containers": [{"name": "c", "image": "app:1"}]
                }),
            ),
        );
        wait(|| {
            rt.by_name("krab_default_p_i")
                .is_some_and(|c| c.state == "running")
        })
        .await;
        util::delete_pod(&st, "pods/default/p");
        wait(|| rt.by_name("krab_default_p_i").is_none()).await;
        let timeouts = rt.st.lock().unwrap().stop_timeouts.clone();
        assert_eq!(
            timeouts.iter().map(|(_, t)| *t).collect::<Vec<_>>(),
            vec![5],
            "the init hook must run inside the shared grace, leaving 5s for its stop",
        );
        assert!(
            !reasons(&st).contains(&"FailedPreStopHook".to_string()),
            "the init preStop hook finished inside the grace",
        );
    }

    #[tokio::test(start_paused = true)]
    async fn an_ephemeral_container_runs_its_prestop_hook_before_the_kill() {
        let st = MemStore::new(1 << 22, 1024);
        let rt = Arc::new(Fake::with_images(&["app:1", "debug:1"]));
        let _t = start(&st, &rt, cfg("prestop-eph"));
        util::create(
            &st,
            "pods/default/p",
            pod(
                "p",
                "u-prestop-eph",
                json!({
                    "terminationGracePeriodSeconds": 50,
                    "containers": [{"name": "c", "image": "app:1"}]
                }),
            ),
        );
        wait(|| util::pod_ready(&util::get(&st, "pods/default/p").unwrap())).await;
        util::update(&st, "pods/default/p", |p| {
            p["spec"]["ephemeralContainers"] = json!([{
                "name": "dbg",
                "image": "debug:1",
                "stdin": true,
                "tty": true,
                "lifecycle": {"preStop": {"exec": {"command": ["sleep", "20"]}}}
            }]);
            true
        });
        wait(|| {
            rt.by_name("krab_default_p_dbg")
                .is_some_and(|c| c.state == "running")
        })
        .await;
        util::delete_pod(&st, "pods/default/p");
        wait(|| {
            rt.by_name("krab_default_p_c").is_none() && rt.by_name("krab_default_p_dbg").is_none()
        })
        .await;
        let timeouts = rt.st.lock().unwrap().stop_timeouts.clone();
        assert_eq!(
            timeouts.iter().map(|(_, t)| *t).collect::<Vec<_>>(),
            vec![50, 30],
            "the hookless main keeps the full grace, the ephemeral hook eats 20s of the next stop",
        );
        assert!(
            !reasons(&st).contains(&"FailedPreStopHook".to_string()),
            "the ephemeral preStop hook finished inside the grace",
        );
    }

    #[tokio::test(start_paused = true)]
    async fn node_shutdown_runs_the_ephemeral_prestop_hook() {
        let st = MemStore::new(1 << 22, 1024);
        let rt = Arc::new(Fake::with_images(&["app:1", "debug:1"]));
        let shutdown = Arc::new(ShutdownState::new(Duration::from_secs(20)));
        let mut c = cfg("shutdown-eph-hook");
        c.shutdown = Some(shutdown.clone());
        let _t = start(&st, &rt, c);
        util::create(
            &st,
            "pods/default/p",
            pod(
                "p",
                "u-sh-eph",
                json!({"containers": [{"name": "c", "image": "app:1"}]}),
            ),
        );
        wait(|| util::pod_ready(&util::get(&st, "pods/default/p").unwrap())).await;
        util::update(&st, "pods/default/p", |p| {
            p["spec"]["ephemeralContainers"] = json!([{
                "name": "dbg",
                "image": "debug:1",
                "stdin": true,
                "tty": true,
                "lifecycle": {"preStop": {"exec": {"command": ["sh", "-c", "echo s3cr3t-shutdown"]}}}
            }]);
            true
        });
        wait(|| {
            rt.by_name("krab_default_p_dbg")
                .is_some_and(|c| c.state == "running")
        })
        .await;
        rt.set_exec("krab_default_p_dbg", 1);
        shutdown.trigger();
        wait(|| status(&st, "pods/default/p")["phase"] == "Failed").await;
        assert!(
            reasons(&st).contains(&"FailedPreStopHook".to_string()),
            "shutdown must run the ephemeral preStop hook before the kill",
        );
        let hook_events: Vec<String> = util::list(&st, "events/")
            .into_iter()
            .filter(|(_, e)| e["reason"] == "FailedPreStopHook")
            .map(|(_, e)| e["message"].as_str().unwrap_or("").to_string())
            .collect();
        assert!(
            hook_events.iter().all(|m| m == "PreStopHook failed"),
            "the shutdown path must not put hook output into events either",
        );
        assert!(
            hook_events.iter().all(|m| !m.contains("s3cr3t")),
            "no event may carry the hook command output",
        );
    }

    #[tokio::test(start_paused = true)]
    async fn an_exited_container_does_not_get_its_prestop_hook() {
        let st = MemStore::new(1 << 22, 1024);
        let rt = Arc::new(Fake::with_images(&["init:1", "app:1"]));
        let _t = start(&st, &rt, cfg("prestop-exited"));
        util::create(
            &st,
            "pods/default/p",
            pod(
                "p",
                "u-prestop-exited",
                json!({
                    "terminationGracePeriodSeconds": 45,
                    "initContainers": [{
                        "name": "i",
                        "image": "init:1",
                        "lifecycle": {"preStop": {"exec": {"command": ["sleep", "40"]}}}
                    }],
                    "containers": [{"name": "c", "image": "app:1"}]
                }),
            ),
        );
        wait(|| {
            rt.by_name("krab_default_p_i")
                .is_some_and(|c| c.state == "running")
        })
        .await;
        rt.set_state("krab_default_p_i", "exited", 0);
        wait(|| {
            rt.by_name("krab_default_p_c")
                .is_some_and(|c| c.state == "running")
        })
        .await;
        util::delete_pod(&st, "pods/default/p");
        wait(|| {
            rt.by_name("krab_default_p_c").is_none() && rt.by_name("krab_default_p_i").is_none()
        })
        .await;
        let timeouts = rt.st.lock().unwrap().stop_timeouts.clone();
        assert_eq!(
            timeouts.iter().map(|(_, t)| *t).collect::<Vec<_>>(),
            vec![45, 45],
            "the completed init already exited; kubelet kills only running containers, so its hook must not eat the grace",
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_prestop_hook_event_does_not_leak_the_hook_output() {
        let st = MemStore::new(1 << 22, 1024);
        let rt = Arc::new(Fake::with_images(&["app:1"]));
        let _t = start(&st, &rt, cfg("prestop-leak"));
        util::create(
            &st,
            "pods/default/p",
            pod(
                "p",
                "u-prestop-leak",
                json!({
                    "containers": [{
                        "name": "c",
                        "image": "app:1",
                        "lifecycle": {"preStop": {"exec": {"command": ["sh", "-c", "echo s3cr3t-token"]}}}
                    }]
                }),
            ),
        );
        wait(|| util::pod_ready(&util::get(&st, "pods/default/p").unwrap())).await;
        rt.set_exec("krab_default_p_c", 1);
        util::delete_pod(&st, "pods/default/p");
        wait(|| rt.by_name("krab_default_p_c").is_none()).await;
        let events: Vec<(String, String)> = util::list(&st, "events/")
            .into_iter()
            .map(|(_, e)| {
                (
                    e["reason"].as_str().unwrap_or("").to_string(),
                    e["message"].as_str().unwrap_or("").to_string(),
                )
            })
            .collect();
        assert!(
            events.iter().any(|(r, _)| r == "FailedPreStopHook"),
            "a failing hook must still report the reason",
        );
        assert!(
            events
                .iter()
                .all(|(r, m)| r != "FailedPreStopHook" || m == "PreStopHook failed"),
            "kubelet hides hook output from events so secrets cannot leak from the server",
        );
        assert!(
            events.iter().all(|(_, m)| !m.contains("s3cr3t")),
            "no event may carry the hook command output",
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_poststart_hook_event_does_not_leak_the_hook_output() {
        let st = MemStore::new(1 << 22, 1024);
        let rt = Arc::new(Fake::with_images(&["app:1"]));
        let _t = start(&st, &rt, cfg("poststart-leak"));
        rt.set_exec("krab_default_p_c", 1);
        util::create(
            &st,
            "pods/default/p",
            pod(
                "p",
                "u-poststart-leak",
                json!({
                    "containers": [{
                        "name": "c",
                        "image": "app:1",
                        "lifecycle": {"postStart": {"exec": {"command": ["sh", "-c", "echo s3cr3t-boot"]}}}
                    }]
                }),
            ),
        );
        wait(|| {
            util::list(&st, "events/")
                .iter()
                .any(|(_, e)| e["reason"] == "FailedPostStartHook")
        })
        .await;
        let hook_events: Vec<String> = util::list(&st, "events/")
            .into_iter()
            .filter(|(_, e)| e["reason"] == "FailedPostStartHook")
            .map(|(_, e)| e["message"].as_str().unwrap_or("").to_string())
            .collect();
        assert!(
            hook_events.iter().all(|m| m == "PostStartHook failed"),
            "kubelet reports PostStartHook failed without the command output",
        );
        assert!(
            hook_events.iter().all(|m| !m.contains("s3cr3t")),
            "no event may carry the hook command output",
        );
    }

    #[tokio::test(start_paused = true)]
    async fn network_policy_requires_pod_ip_before_start() {
        let st = MemStore::new(1 << 22, 1024);
        let rt = Arc::new(Fake::with_images(&["app:1"]));
        let (gate, mut recv) = tokio::sync::mpsc::channel(1);
        let mut c = cfg("np-no-ip");
        c.gate = Some(gate);
        let _t = start(&st, &rt, c);
        util::create(
            &st,
            "pods/default/p",
            pod(
                "p",
                "u-no-ip",
                json!({"containers": [{"name": "c", "image": "app:1"}]}),
            ),
        );
        wait(|| {
            status(&st, "pods/default/p")["containerStatuses"][0]["state"]["waiting"]["reason"]
                == "NetworkPolicyNotReady"
        })
        .await;
        assert_eq!(rt.count("start"), 0);
        assert!(recv.try_recv().is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn live_image_update_resets_backoff() {
        let st = MemStore::new(1 << 22, 1024);
        let rt = Arc::new(Fake::with_images(&["app:1", "app:2"]));
        let _t = start(&st, &rt, cfg("lu"));
        util::create(
            &st,
            "pods/default/p",
            pod(
                "p",
                "u-lu",
                json!({"containers": [{"name": "c", "image": "app:1"}]}),
            ),
        );
        wait(|| {
            rt.by_name("krab_default_p_c")
                .is_some_and(|c| c.state == "running")
        })
        .await;
        rt.set_state("krab_default_p_c", "exited", 1);
        wait(|| {
            status(&st, "pods/default/p")["containerStatuses"][0]["state"]["waiting"]["reason"]
                == "CrashLoopBackOff"
        })
        .await;
        assert!(reasons(&st).contains(&"BackOff".to_string()));
        let old = rt.by_name("krab_default_p_c").unwrap().id;
        let t0 = tokio::time::Instant::now();
        util::update(&st, "pods/default/p", |p| {
            p["spec"]["containers"][0]["image"] = json!("app:2");
            true
        });
        wait(|| {
            rt.by_name("krab_default_p_c")
                .is_some_and(|c| c.image == "app:2" && c.state == "running")
                && status(&st, "pods/default/p")["containerStatuses"][0]["image"] == "app:2"
        })
        .await;
        assert!(
            t0.elapsed() < Duration::from_secs(10),
            "recreate waited {}s, not under the initial 10s backoff",
            t0.elapsed().as_secs_f64()
        );
        let new = rt.by_name("krab_default_p_c").unwrap();
        assert_ne!(new.id, old);
        assert_eq!(rt.count("create"), 2);
        assert_eq!(
            rt.count("start"),
            2,
            "the crashed app:1 container was restarted"
        );
        let statuses = status(&st, "pods/default/p");
        assert_eq!(statuses["containerStatuses"][0]["restartCount"], 1);
        assert_eq!(
            statuses["containerStatuses"][0]["lastState"]["terminated"]["exitCode"],
            1
        );
        wait(|| util::pod_ready(&util::get(&st, "pods/default/p").unwrap())).await;
    }

    #[tokio::test(start_paused = true)]
    async fn live_init_image_update_resets_backoff() {
        let st = MemStore::new(1 << 22, 1024);
        let rt = Arc::new(Fake::with_images(&["init:1", "init:2", "app:1"]));
        let _t = start(&st, &rt, cfg("init-image"));
        util::create(
            &st,
            "pods/default/p",
            pod(
                "p",
                "u-init-image",
                json!({
                    "initContainers": [{"name": "init", "image": "init:1"}],
                    "containers": [{"name": "c", "image": "app:1"}]
                }),
            ),
        );
        wait(|| rt.running().len() == 1).await;
        rt.set_state("krab_default_p_init", "exited", 1);
        wait(|| reasons(&st).contains(&"BackOff".to_string())).await;
        util::update(&st, "pods/default/p", |p| {
            p["spec"]["initContainers"][0]["image"] = json!("init:2");
            true
        });
        tokio::time::timeout(
            Duration::from_secs(9),
            wait(|| {
                rt.by_name("krab_default_p_init")
                    .is_some_and(|c| c.image == "init:2" && c.state == "running")
            }),
        )
        .await
        .expect("init container kept its previous back-off");
        assert!(rt.by_name("krab_default_p_c").is_none());
        rt.set_state("krab_default_p_init", "exited", 0);
        wait(|| util::pod_ready(&util::get(&st, "pods/default/p").unwrap())).await;
    }

    #[tokio::test(start_paused = true)]
    async fn init_containers_run_first() {
        let st = MemStore::new(1 << 22, 1024);
        let rt = Arc::new(Fake::with_images(&["busybox:1", "app:1"]));
        let _t = start(&st, &rt, cfg("in"));
        util::create(
            &st,
            "pods/default/p",
            pod(
                "p",
                "u-i",
                json!({
            "initContainers": [{"name": "i1", "image": "busybox:1"}, {"name": "i2", "image": "busybox:1"}],
            "containers": [{"name": "c", "image": "app:1"}]}),
            ),
        );
        wait(|| {
            rt.by_name("krab_default_p_i1")
                .is_some_and(|c| c.state == "running")
        })
        .await;
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert!(rt.by_name("krab_default_p_i2").is_none());
        assert!(rt.by_name("krab_default_p_c").is_none());
        assert_eq!(status(&st, "pods/default/p")["phase"], "Pending");
        rt.set_state("krab_default_p_i1", "exited", 0);
        wait(|| rt.by_name("krab_default_p_i2").is_some()).await;
        rt.set_state("krab_default_p_i2", "exited", 0);
        wait(|| {
            rt.by_name("krab_default_p_c")
                .is_some_and(|c| c.state == "running")
        })
        .await;
        wait(|| {
            util::condition(&util::get(&st, "pods/default/p").unwrap(), "Initialized")
                .is_some_and(|c| c["status"] == "True")
        })
        .await;
        assert_eq!(
            status(&st, "pods/default/p")["initContainerStatuses"][1]["ready"],
            true
        );
    }

    #[tokio::test(start_paused = true)]
    async fn removed_init_containers_clear_their_status_entries() {
        let st = MemStore::new(1 << 22, 1024);
        let rt = Arc::new(Fake::with_images(&["busybox:1", "app:1"]));
        let _t = start(&st, &rt, cfg("init-del"));
        util::create(
            &st,
            "pods/default/p",
            pod(
                "p",
                "u-idel",
                json!({
                    "initContainers": [{"name": "i1", "image": "busybox:1"}],
                    "containers": [{"name": "c", "image": "app:1"}]
                }),
            ),
        );
        wait(|| {
            rt.by_name("krab_default_p_i1")
                .is_some_and(|c| c.state == "running")
        })
        .await;
        rt.set_state("krab_default_p_i1", "exited", 0);
        wait(|| {
            rt.by_name("krab_default_p_c")
                .is_some_and(|c| c.state == "running")
        })
        .await;
        assert_eq!(
            status(&st, "pods/default/p")["initContainerStatuses"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        util::update(&st, "pods/default/p", |p| {
            p["spec"].as_object_mut().unwrap().remove("initContainers");
            true
        });
        wait(|| {
            status(&st, "pods/default/p")["initContainerStatuses"]
                .as_array()
                .is_some_and(|a| a.is_empty())
        })
        .await;
        assert_eq!(
            util::condition(&util::get(&st, "pods/default/p").unwrap(), "Initialized").unwrap()["status"],
            "True"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn restartable_init_gates_main_and_survives_crash() {
        let st = MemStore::new(1 << 22, 1024);
        let rt = Arc::new(Fake::with_images(&["side:1", "app:1"]));
        let _t = start(&st, &rt, cfg("sc"));
        util::create(
            &st,
            "pods/default/p",
            pod(
                "p",
                "u-sc",
                json!({
                    "initContainers": [
                        {
                            "name": "sc", "image": "side:1", "restartPolicy": "Always"
                        },
                        {
                            "name": "sc2", "image": "side:1", "restartPolicy": "Always"
                        }
                    ],
                    "containers": [{"name": "c", "image": "app:1"}]
                }),
            ),
        );
        wait(|| {
            rt.by_name("krab_default_p_sc")
                .is_some_and(|c| c.state == "running")
        })
        .await;
        wait(|| {
            rt.by_name("krab_default_p_sc2")
                .is_some_and(|c| c.state == "running")
        })
        .await;
        wait(|| {
            rt.by_name("krab_default_p_c")
                .is_some_and(|c| c.state == "running")
        })
        .await;
        wait(|| util::pod_ready(&util::get(&st, "pods/default/p").unwrap())).await;
        let stt = status(&st, "pods/default/p");
        assert_eq!(stt["phase"], "Running");
        assert_eq!(stt["initContainerStatuses"][0]["ready"], true);
        assert_eq!(stt["initContainerStatuses"][0]["started"], true);
        rt.set_state("krab_default_p_sc", "exited", 1);
        wait(|| reasons(&st).contains(&"BackOff".to_string())).await;
        let stt = status(&st, "pods/default/p");
        assert_eq!(stt["phase"], "Running");
        assert!(
            util::condition(&util::get(&st, "pods/default/p").unwrap(), "Initialized")
                .is_some_and(|c| c["status"] == "True"),
        );
        assert_eq!(stt["initContainerStatuses"][0]["ready"], false);
        wait(|| {
            rt.by_name("krab_default_p_sc")
                .is_some_and(|c| c.state == "running")
        })
        .await;
        assert_eq!(
            status(&st, "pods/default/p")["initContainerStatuses"][0]["restartCount"],
            1
        );
        wait(|| util::pod_ready(&util::get(&st, "pods/default/p").unwrap())).await;
    }

    #[tokio::test(start_paused = true)]
    async fn dead_sidecar_rolls_the_pod_out_of_ready() {
        let st = MemStore::new(1 << 22, 1024);
        let rt = Arc::new(Fake::with_images(&["side:1", "app:1"]));
        let _t = start(&st, &rt, cfg("rdy"));
        util::create(
            &st,
            "pods/default/p",
            pod(
                "p",
                "u-rdy",
                json!({
                    "initContainers": [
                        {"name": "sc", "image": "side:1", "restartPolicy": "Always"}
                    ],
                    "containers": [{"name": "c", "image": "app:1"}]
                }),
            ),
        );
        wait(|| {
            rt.by_name("krab_default_p_c")
                .is_some_and(|c| c.state == "running")
        })
        .await;
        wait(|| util::pod_ready(&util::get(&st, "pods/default/p").unwrap())).await;
        rt.set_state("krab_default_p_sc", "exited", 1);
        wait(|| reasons(&st).contains(&"BackOff".to_string())).await;
        let p = util::get(&st, "pods/default/p").unwrap();
        assert_eq!(p["status"]["phase"], "Running");
        assert!(
            util::condition(&p, "Initialized").is_some_and(|c| c["status"] == "True"),
            "Initialized must survive a sidecar crash",
        );
        for ty in ["Ready", "ContainersReady"] {
            let c = util::condition(&p, ty).unwrap();
            assert_eq!(c["status"], "False", "{ty}");
            assert_eq!(c["reason"], "ContainersNotReady", "{ty}");
            assert!(
                c["message"].as_str().is_some_and(|m| m.contains("sc")),
                "{ty}: {c}",
            );
        }
        assert_eq!(
            status(&st, "pods/default/p")["initContainerStatuses"][0]["ready"],
            false
        );
        rt.set_state("krab_default_p_sc", "running", 0);
        wait(|| util::pod_ready(&util::get(&st, "pods/default/p").unwrap())).await;
    }

    #[tokio::test(start_paused = true)]
    async fn sidecar_readiness_probe_gates_ready() {
        let st = MemStore::new(1 << 22, 1024);
        let rt = Arc::new(Fake::with_images(&["side:1", "app:1"]));
        let _t = start(&st, &rt, cfg("rdyp"));
        rt.set_exec("krab_default_p_sc", 1);
        util::create(
            &st,
            "pods/default/p",
            pod(
                "p",
                "u-rdyp",
                json!({
                    "initContainers": [{
                        "name": "sc", "image": "side:1", "restartPolicy": "Always",
                        "readinessProbe": {"exec": {"command": ["true"]}, "periodSeconds": 1, "failureThreshold": 1}
                    }],
                    "containers": [{"name": "c", "image": "app:1"}]
                }),
            ),
        );
        wait(|| status(&st, "pods/default/p")["phase"] == "Running").await;
        tokio::time::sleep(Duration::from_secs(3)).await;
        let p = util::get(&st, "pods/default/p").unwrap();
        assert!(!util::pod_ready(&p));
        assert_eq!(
            util::condition(&p, "ContainersReady").unwrap()["reason"],
            "ContainersNotReady"
        );
        assert_eq!(
            p["status"]["initContainerStatuses"][0]["ready"], false,
            "a running sidecar with a failing readiness probe is not ready",
        );
        assert_eq!(rt.count("stop"), 0, "a failed readiness must not restart");
        rt.set_exec("krab_default_p_sc", 0);
        wait(|| util::pod_ready(&util::get(&st, "pods/default/p").unwrap())).await;
    }

    #[tokio::test(start_paused = true)]
    async fn sidecar_startup_probe_reaches_the_sidecar_before_the_app_exists() {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            loop {
                let (mut s, _) = l.accept().await.unwrap();
                let mut buf = [0u8; 512];
                let n = s.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let code = if req.starts_with("GET /ok ") {
                    "200 OK"
                } else {
                    "500 Internal"
                };
                let _ = s
                    .write_all(format!("HTTP/1.1 {code}\r\nContent-Length: 0\r\n\r\n").as_bytes())
                    .await;
            }
        });
        let st = MemStore::new(1 << 22, 1024);
        let rt = Arc::new(Fake::with_images(&["side:1", "app:1"]));
        let _t = start(&st, &rt, cfg("scip"));
        util::create(
            &st,
            "pods/default/p",
            pod(
                "p",
                "u-scip",
                json!({
                    "initContainers": [{
                        "name": "sc", "image": "side:1", "restartPolicy": "Always",
                        "startupProbe": {
                            "httpGet": {"path": "/ok", "port": port},
                            "periodSeconds": 1, "failureThreshold": 2
                        }
                    }],
                    "containers": [{"name": "c", "image": "app:1"}]
                }),
            ),
        );
        wait(|| {
            rt.by_name("krab_default_p_sc")
                .is_some_and(|c| c.state == "running")
        })
        .await;
        rt.set_ip("krab_default_p_sc", "127.0.0.1");
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert_eq!(
            rt.count("stop"),
            0,
            "the startup probe must reach the running sidecar under its own address, \
             not the app container address that does not exist yet",
        );
        wait(|| {
            rt.by_name("krab_default_p_c")
                .is_some_and(|c| c.state == "running")
        })
        .await;
        wait(|| util::pod_ready(&util::get(&st, "pods/default/p").unwrap())).await;
        assert_eq!(status(&st, "pods/default/p")["phase"], "Running");
    }

    #[tokio::test(start_paused = true)]
    async fn appended_ephemeral_container_runs_once() {
        let st = MemStore::new(1 << 22, 1024);
        let rt = Arc::new(Fake::with_images(&["app:1", "debug:1"]));
        let _t = start(&st, &rt, cfg("eph"));
        util::create(
            &st,
            "pods/default/p",
            pod(
                "p",
                "u-eph",
                json!({"containers": [{"name": "c", "image": "app:1"}]}),
            ),
        );
        wait(|| {
            rt.by_name("krab_default_p_c")
                .is_some_and(|c| c.state == "running")
                && util::pod_ready(&util::get(&st, "pods/default/p").unwrap())
        })
        .await;
        let starts = rt.count("start");
        util::update(&st, "pods/default/p", |p| {
            p["spec"]["ephemeralContainers"] =
                json!([{"name": "dbg", "image": "debug:1", "stdin": true, "tty": true}]);
            true
        });
        wait(|| {
            rt.by_name("krab_default_p_dbg")
                .is_some_and(|c| c.state == "running")
                && status(&st, "pods/default/p")["ephemeralContainerStatuses"][0]["state"]["running"]
                    .is_object()
        })
        .await;
        assert_eq!(
            rt.by_name("krab_default_p_dbg").unwrap().labels["krab.io/ephemeral"],
            "true"
        );
        let s = status(&st, "pods/default/p");
        assert_eq!(s["phase"], "Running");
        assert_eq!(s["containerStatuses"][0]["restartCount"], 0);
        assert!(util::pod_ready(&util::get(&st, "pods/default/p").unwrap()));
        rt.set_state("krab_default_p_dbg", "exited", 7);
        wait(|| {
            status(&st, "pods/default/p")["ephemeralContainerStatuses"][0]["state"]["terminated"]
                .is_object()
        })
        .await;
        tokio::time::sleep(Duration::from_secs(5)).await;
        let s = status(&st, "pods/default/p");
        assert_eq!(
            s["ephemeralContainerStatuses"][0]["state"]["terminated"]["exitCode"],
            7
        );
        assert_eq!(s["ephemeralContainerStatuses"][0]["restartCount"], 0);
        assert!(s["ephemeralContainerStatuses"][0]["lastState"].is_null());
        assert_eq!(s["phase"], "Running");
        assert_eq!(rt.by_name("krab_default_p_dbg").unwrap().state, "exited");
        assert_eq!(rt.count("start"), starts + 1);
        assert!(util::pod_ready(&util::get(&st, "pods/default/p").unwrap()));
    }

    #[tokio::test(start_paused = true)]
    async fn ephemeral_capabilities_follow_the_node_policy() {
        let st = MemStore::new(1 << 22, 1024);
        let rt = Arc::new(Fake::with_images(&["app:1", "debug:1"]));
        let _t = start(&st, &rt, cfg("ephcap"));
        util::create(
            &st,
            "pods/default/p",
            pod(
                "p",
                "u-ephcap",
                json!({"containers": [{"name": "c", "image": "app:1"}]}),
            ),
        );
        wait(|| {
            rt.by_name("krab_default_p_c")
                .is_some_and(|c| c.state == "running")
        })
        .await;
        util::update(&st, "pods/default/p", |p| {
            p["spec"]["ephemeralContainers"] = json!([
                {"name": "ok", "image": "debug:1",
                 "securityContext": {"capabilities": {"add": ["NET_BIND_SERVICE"]}}},
                {"name": "no", "image": "debug:1",
                 "securityContext": {"capabilities": {"add": ["SYS_PTRACE"]}}}
            ]);
            true
        });
        wait(|| {
            rt.by_name("krab_default_p_ok").is_some_and(|c| c.state == "running")
                && status(&st, "pods/default/p")["ephemeralContainerStatuses"][1]["state"]["waiting"]
                    ["message"]
                    .as_str()
                    .is_some_and(|m| m.contains("--allow-capability SYS_PTRACE"))
        })
        .await;
        let s = status(&st, "pods/default/p");
        assert_eq!(
            s["ephemeralContainerStatuses"][1]["state"]["waiting"]["reason"],
            "CreateContainerConfigError"
        );
        assert_eq!(s["phase"], "Running");
        assert!(rt.by_name("krab_default_p_no").is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn ephemeral_capability_opt_in_allows_the_added_cap() {
        let st = MemStore::new(1 << 22, 1024);
        let rt = Arc::new(Fake::with_images(&["app:1", "debug:1"]));
        let mut c = cfg("ephopt");
        c.allow_caps = vec!["SYS_PTRACE".into()];
        let _t = start(&st, &rt, c);
        util::create(
            &st,
            "pods/default/p",
            pod(
                "p",
                "u-ephopt",
                json!({"containers": [{"name": "c", "image": "app:1"}]}),
            ),
        );
        wait(|| {
            rt.by_name("krab_default_p_c")
                .is_some_and(|c| c.state == "running")
        })
        .await;
        util::update(&st, "pods/default/p", |p| {
            p["spec"]["ephemeralContainers"] = json!([
                {"name": "dbg", "image": "debug:1",
                 "securityContext": {"capabilities": {"add": ["SYS_PTRACE"]}}}
            ]);
            true
        });
        wait(|| {
            rt.by_name("krab_default_p_dbg").is_some_and(|c| c.state == "running")
                && status(&st, "pods/default/p")["ephemeralContainerStatuses"][0]["state"]["running"]
                    .is_object()
        })
        .await;
        assert_eq!(
            rt.by_name("krab_default_p_dbg").unwrap().labels["krab.io/ephemeral"],
            "true"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn service_aliases_follow_endpoints() {
        let st = MemStore::new(1 << 22, 1024);
        let rt = Arc::new(Fake::with_images(&["app:1"]));
        let mut c = cfg("al");
        c.service_aliases = true;
        let _t = start(&st, &rt, c);
        util::create(
            &st,
            "pods/default/p",
            pod(
                "p",
                "u-al",
                json!({"containers": [{"name": "c", "image": "app:1"}]}),
            ),
        );
        wait(|| rt.running().len() == 1).await;
        util::create(
            &st,
            "endpoints/default/web",
            json!({"metadata": {"name": "web", "namespace": "default"},
            "subsets": [{"addresses": [{"ip": "127.0.0.1", "targetRef": {"kind": "Pod", "uid": "u-al"}}], "ports": [{"port": 80}]}]}),
        );
        let id = rt.by_name("krab_default_p_c").unwrap().id;
        wait(|| {
            rt.st.lock().unwrap().aliases.get(&id)
                == Some(&vec![
                    "web".to_string(),
                    "web.default.svc.cluster.local".to_string(),
                ])
        })
        .await;
    }

    #[tokio::test(start_paused = true)]
    async fn service_aliases_are_off_by_default() {
        let st = MemStore::new(1 << 22, 1024);
        let rt = Arc::new(Fake::with_images(&["app:1"]));
        let _t = start(&st, &rt, cfg("aloff"));
        util::create(
            &st,
            "pods/default/p",
            pod(
                "p",
                "u-aloff",
                json!({"containers": [{"name": "c", "image": "app:1"}]}),
            ),
        );
        wait(|| rt.running().len() == 1).await;
        util::create(
            &st,
            "endpoints/default/web",
            json!({"metadata": {"name": "web", "namespace": "default"},
            "subsets": [{"addresses": [{"ip": "127.0.0.1", "targetRef": {"kind": "Pod", "uid": "u-aloff"}}], "ports": [{"port": 80}]}]}),
        );
        tokio::time::sleep(Duration::from_secs(5)).await;
        // Service names must never reach /etc/hosts or docker aliases by
        // default: they shadow cluster DNS and bypass ClusterIP balancing.
        let id = rt.by_name("krab_default_p_c").unwrap().id;
        assert!(!rt.st.lock().unwrap().aliases.contains_key(&id));
        assert_eq!(rt.count("disconnect"), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn agent_restart_keeps_pod_network_when_aliases_unchanged() {
        let st = MemStore::new(1 << 22, 1024);
        let rt = Arc::new(Fake::with_images(&["app:1"]));
        let mut c = cfg("alrt");
        c.service_aliases = true;
        let root = c.volume_root.clone();
        let t = start(&st, &rt, c);
        util::create(
            &st,
            "pods/default/p",
            pod(
                "p",
                "u-alrt",
                json!({"containers": [{"name": "c", "image": "app:1"}]}),
            ),
        );
        wait(|| rt.running().len() == 1).await;
        let id = rt.by_name("krab_default_p_c").unwrap().id;
        util::create(
            &st,
            "endpoints/default/web",
            json!({"metadata": {"name": "web", "namespace": "default"},
            "subsets": [{"addresses": [{"ip": "127.0.0.1", "targetRef": {"kind": "Pod", "uid": "u-alrt"}}], "ports": [{"port": 80}]}]}),
        );
        let want = vec![
            "web".to_string(),
            "web.default.svc.cluster.local".to_string(),
        ];
        wait(|| rt.st.lock().unwrap().aliases.get(&id) == Some(&want)).await;
        assert_eq!(rt.count("disconnect"), 1);
        drop(t);
        let mut c = cfg("alrt");
        c.volume_root = root;
        c.service_aliases = true;
        let _t = start(&st, &rt, c);
        tokio::time::sleep(Duration::from_secs(15)).await;
        assert_eq!(rt.count("disconnect"), 1);
        assert_eq!(rt.st.lock().unwrap().aliases.get(&id), Some(&want));
        util::create(
            &st,
            "endpoints/default/db",
            json!({"metadata": {"name": "db", "namespace": "default"},
            "subsets": [{"addresses": [{"ip": "127.0.0.1", "targetRef": {"kind": "Pod", "uid": "u-alrt"}}], "ports": [{"port": 5432}]}]}),
        );
        wait(|| {
            rt.st.lock().unwrap().aliases.get(&id)
                == Some(&vec![
                    "db".to_string(),
                    "db.default.svc.cluster.local".to_string(),
                    "web".to_string(),
                    "web.default.svc.cluster.local".to_string(),
                ])
        })
        .await;
        assert_eq!(rt.count("disconnect"), 2);
    }

    #[tokio::test]
    async fn orphan_volume_dirs_are_swept() {
        let root = std::env::temp_dir().join(format!("krab-sweep-{}", util::rand_suffix(6)));
        let live = "0123abcd-0000-4000-8000-00000000aaaa";
        let dead = "0123abcd-0000-4000-8000-00000000bbbb";
        for d in [live, dead, "keep-me"] {
            std::fs::create_dir_all(root.join(d).join("s")).unwrap();
        }
        sweep_volume_dirs(&root, &HashSet::from([live.to_string()])).await;
        assert!(root.join(live).exists());
        assert!(!root.join(dead).exists());
        assert!(root.join("keep-me").exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn http_and_tcp_probes() {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            loop {
                let (mut s, _) = l.accept().await.unwrap();
                let mut buf = [0u8; 512];
                let n = s.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let code = if req.starts_with("GET /ok ") {
                    "200 OK"
                } else {
                    "500 Internal"
                };
                let _ = s
                    .write_all(format!("HTTP/1.1 {code}\r\nContent-Length: 0\r\n\r\n").as_bytes())
                    .await;
            }
        });
        let rt = Fake::default();
        let c = json!({"ports": [{"name": "http", "containerPort": port}]});
        let ok = json!({"httpGet": {"path": "/ok", "port": "http"}});
        let bad = json!({"httpGet": {"path": "/bad", "port": port}});
        let tcp = json!({"tcpSocket": {"port": port}});
        let closed = json!({"tcpSocket": {"port": 1}});
        assert!(probe::run(&rt, "x", &c, &ok, "127.0.0.1").await.is_ok());
        assert!(
            probe::run(&rt, "x", &c, &bad, "127.0.0.1")
                .await
                .unwrap_err()
                .contains("500")
        );
        assert!(probe::run(&rt, "x", &c, &tcp, "127.0.0.1").await.is_ok());
        let inject = json!({"httpGet": {"path": "/ok HTTP/1.1\r\nX-A: b", "port": port}});
        assert!(
            probe::run(&rt, "x", &c, &inject, "127.0.0.1")
                .await
                .unwrap_err()
                .contains("forbidden")
        );
        let hdr = json!({"httpGet": {"path": "/ok", "port": port, "httpHeaders": [{"name": "A", "value": "b\r\nPOST / HTTP/1.1"}]}});
        assert!(probe::run(&rt, "x", &c, &hdr, "127.0.0.1").await.is_err());
        let hosted = json!({"httpGet": {"path": "/ok", "port": port, "host": "192.0.2.1"}});
        assert!(probe::run(&rt, "x", &c, &hosted, "127.0.0.1").await.is_ok());
        assert!(
            probe::run(&rt, "x", &c, &closed, "127.0.0.1")
                .await
                .is_err()
        );
    }
}
