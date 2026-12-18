pub mod layer;
pub mod logfile;
pub mod net;
pub mod oci;
pub mod pause;
pub mod registry;
pub mod shim;
pub mod sys;

use crate::{
    CONTAINER_SPEC_HASH_LABEL, ContainerInfo, ContainerResourceUpdate, ContainerSpec, DnsMode,
    ExecHandle, ExecOpts, LogOpts, MANAGED_LABEL, Mount, NAME_PREFIX, Runtime,
    STARTUP_RESOURCES_LABEL, is_managed, seccomp_supported,
};
use bytes::Bytes;
use logfile::Render;
use registry::{ImageRecord, Manifest, Session};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::future::Future;
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio::sync::mpsc;

const LOG_MAX: u64 = 8 << 20;
#[cfg(not(test))]
const START_TRIES: u32 = 300;
#[cfg(test)]
const START_TRIES: u32 = 4;
const IMAGE_GC_MIN_AGE: u64 = 600;
const LAUNCH_MARKER: &str = "launch";
#[cfg(not(test))]
const SHIM_PUBLICATION_TIMEOUT: Duration = Duration::from_secs(10);
#[cfg(test)]
const SHIM_PUBLICATION_TIMEOUT: Duration = Duration::from_millis(200);
const SHIM_PUBLICATION_RETRY: Duration = Duration::from_secs(1);
const CGROUP_ROOT: &str = "/sys/fs/cgroup";
const POD_IP: &str = "127.0.0.1";

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Meta {
    id: String,
    image: String,
    image_id: String,
    labels: BTreeMap<String, String>,
    created: i64,
    state: String,
    started_at: String,
    finished_at: String,
    exit_code: i64,
    #[serde(default)]
    oom_killed: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    cleanup_pending: bool,
    restart_count: u64,
    tty: bool,
    stdin: bool,
    pid: i64,
    restart: String,
    aliases: Vec<String>,
    #[serde(default)]
    host_aliases: Vec<(String, String)>,
    #[serde(default)]
    host_ip: Option<String>,
    hostname: String,
    #[serde(default)]
    hostname_domain: Option<String>,
    no_new_privs: bool,
    layers: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cpu_shares_override: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cpu_quota_override: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    memory_limit_override: Option<crate::MemoryLimit>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pidns_key: Option<String>,
}

impl Meta {
    fn restart_after(&self, code: i64) -> bool {
        let kubelet_owned = self.labels.get(MANAGED_LABEL).is_some_and(|v| v == "true")
            && ["krab.io/uid", "krab.io/node", "krab.io/container"]
                .iter()
                .all(|key| self.labels.get(*key).is_some_and(|v| !v.is_empty()));
        !kubelet_owned
            && match self.restart.as_str() {
                "Never" => false,
                "OnFailure" => code != 0,
                _ => true,
            }
    }
}

struct Entry {
    meta: Meta,
    stopping: bool,
    epoch: u64,
    backoff_ms: u64,
    launched: Option<Instant>,
    starting: bool,
    removing: bool,
}

impl Entry {
    fn advance_restart_backoff(&mut self) -> Duration {
        self.backoff_ms = (self.backoff_ms * 2).clamp(100, 60_000);
        Duration::from_millis(self.backoff_ms)
    }
}

struct ExecState {
    code: Option<i64>,
}

enum Adopt {
    Starting,
    Running(i32),
}

struct Inner {
    root: PathBuf,
    youki: PathBuf,
    shim: PathBuf,
    adopt: Mutex<Vec<(String, u64, Adopt)>>,
    state: Mutex<HashMap<String, Entry>>,
    execs: Mutex<HashMap<String, ExecState>>,
    key_locks: Mutex<HashMap<String, std::sync::Weak<tokio::sync::Mutex<()>>>>,
    image_volume_gc: tokio::sync::Mutex<()>,
    seq: AtomicU64,
    net: Option<Arc<net::Net>>,
    seccomp: Option<oci::Profile>,
}

fn shim_identity(exe: &str, want: &str, comm: &str, argv: &[u8]) -> bool {
    if exe.trim_end_matches(" (deleted)") == want {
        return true;
    }
    comm == "krab" && argv.split(|b| *b == 0).nth(1) == Some(&b"shim"[..])
}

#[derive(Clone)]
pub struct Native {
    inner: Arc<Inner>,
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn not_found(id: &str) -> io::Error {
    io::Error::new(io::ErrorKind::NotFound, format!("no such container: {id}"))
}

fn id_ok(id: &str) -> bool {
    id.len() <= 200
        && id.starts_with(NAME_PREFIX)
        && id.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-' | b'.')
        })
        && crate::cgroup::native_cgroup_path(id).is_some()
}

fn exit_code(st: &std::process::ExitStatus) -> i64 {
    use std::os::unix::process::ExitStatusExt;
    match (st.code(), st.signal()) {
        (Some(c), _) => c as i64,
        (None, Some(s)) => 128 + s as i64,
        _ => -1,
    }
}

fn write_atomic(path: &Path, data: &[u8]) -> io::Result<()> {
    let tmp = path.with_extension("tmp");
    {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
    }
    fs::rename(&tmp, path)?;
    if let Some(d) = path.parent()
        && let Ok(d) = fs::File::open(d)
    {
        let _ = d.sync_all();
    }
    Ok(())
}

fn launch_guard(dir: &Path) -> io::Result<fs::File> {
    let tmp = dir.join("launch.tmp");
    let guard = fs::File::create(&tmp)?;
    guard.lock()?;
    guard.sync_all()?;
    fs::rename(tmp, dir.join(LAUNCH_MARKER))?;
    fs::File::open(dir)?.sync_all()?;
    Ok(guard)
}

async fn wait_shim_publication(dir: &Path) -> io::Result<()> {
    let guard = fs::File::options()
        .write(true)
        .open(dir.join(LAUNCH_MARKER))?;
    tokio::time::timeout(SHIM_PUBLICATION_TIMEOUT, async {
        loop {
            match guard.try_lock() {
                Ok(()) => return Ok(()),
                Err(fs::TryLockError::WouldBlock) => {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                Err(fs::TryLockError::Error(error)) => return Err(error),
            }
        }
    })
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "krab shim did not publish its PID"))?
}

fn try_oci_guard(dir: &Path) -> io::Result<fs::File> {
    let guard = shim::open_oci_lock(dir)?;
    match guard.try_lock() {
        Ok(()) => Ok(guard),
        Err(fs::TryLockError::WouldBlock) => Err(shim::oci_active_error()),
        Err(fs::TryLockError::Error(error)) => Err(error),
    }
}

fn try_cleanup_guard(dir: &Path) -> io::Result<fs::File> {
    let guard = try_oci_guard(dir)?;
    if shim::active_oci(dir)?.is_some() {
        return Err(shim::oci_active_error());
    }
    Ok(guard)
}

fn overlay_whiteout(p: &Path, w: layer::Whiteout) -> io::Result<()> {
    match w {
        layer::Whiteout::File => sys::whiteout(p),
        layer::Whiteout::Opaque => sys::opaque(p),
    }
}

struct Deadline<R> {
    r: R,
    until: Instant,
}

impl<R: Read> Read for Deadline<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if Instant::now() >= self.until {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "image pull deadline exceeded",
            ));
        }
        self.r.read(buf)
    }
}

fn install_layer(
    blob: &Path,
    dst: &Path,
    budget: layer::Limits,
    lowers: &[PathBuf],
    until: Instant,
) -> io::Result<layer::Limits> {
    let mut budget = budget;
    unpack_layer(blob, dst, &mut budget, lowers, until)?;
    let _ = fs::remove_file(blob);
    Ok(budget)
}

fn unpack_layer(
    blob: &Path,
    dst: &Path,
    budget: &mut layer::Limits,
    lowers: &[PathBuf],
    until: Instant,
) -> io::Result<()> {
    let tmp = dst.with_file_name(format!(
        ".tmp-{}",
        dst.file_name().unwrap_or_default().to_string_lossy()
    ));
    if tmp.exists() {
        fs::remove_dir_all(&tmp)?;
    }
    let mut f = fs::File::open(blob)?;
    let mut magic = [0u8; 4];
    let n = f.read(&mut magic)?;
    let f = Deadline {
        r: fs::File::open(blob)?,
        until,
    };
    let r: Box<dyn Read> = if n >= 2 && magic[..2] == [0x1f, 0x8b] {
        Box::new(flate2::read::GzDecoder::new(io::BufReader::new(f)))
    } else if n == 4 && magic == [0x28, 0xb5, 0x2f, 0xfd] {
        return Err(io::Error::other("zstd layers are not supported"));
    } else {
        Box::new(io::BufReader::new(f))
    };
    let res = layer::unpack_in(r, &tmp, budget, lowers, &overlay_whiteout)
        .and_then(|_| fs::rename(&tmp, dst));
    if res.is_err() {
        let _ = fs::remove_dir_all(&tmp);
    }
    res
}

async fn pump_chan<R: AsyncRead + Unpin>(mut r: R, tx: mpsc::Sender<Bytes>) {
    let mut buf = vec![0u8; 8192];
    loop {
        match r.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if tx.send(Bytes::copy_from_slice(&buf[..n])).await.is_err() {
                    break;
                }
            }
        }
    }
}

struct Starting<'a> {
    n: &'a Native,
    id: &'a str,
    epoch: u64,
    automatic: bool,
    recovering: bool,
}

impl Drop for Starting<'_> {
    fn drop(&mut self) {
        if self.recovering {
            return;
        }
        if let Some(e) = self
            .n
            .lock()
            .get_mut(self.id)
            .filter(|e| e.epoch == self.epoch)
        {
            e.starting = false;
        }
    }
}

struct PendingAttachment {
    net: Option<(Arc<net::Net>, tokio::runtime::Handle)>,
    id: String,
    creation: Option<tokio::sync::OwnedMutexGuard<()>>,
}

impl PendingAttachment {
    fn release(&mut self) -> Option<tokio::task::JoinHandle<io::Result<()>>> {
        let (net, executor) = self.net.take()?;
        let id = std::mem::take(&mut self.id);
        let creation = self.creation.take();
        Some(executor.spawn_blocking(move || {
            let _creation = creation;
            net.release(&id)
        }))
    }
}

impl Drop for PendingAttachment {
    fn drop(&mut self) {
        drop(self.release());
    }
}

fn pod_key(labels: &BTreeMap<String, String>) -> io::Result<String> {
    let get = |k: &str| labels.get(k).map(String::as_str).unwrap_or("");
    let (ns, pod) = (get("krab.io/namespace"), get("krab.io/pod"));
    if ns.is_empty() || pod.is_empty() || ns.contains('/') || pod.contains('/') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "container needs krab.io/namespace and krab.io/pod labels for its pod network",
        ));
    }
    Ok(format!("{ns}/{pod}"))
}

/// Point the bundle's PID namespace at the pod's current holder. The holder pid
/// can change while the container stays created (the holder died and a restart
/// starts a new one), so the path is re-resolved before every youki create.
fn set_pid_namespace(config: &mut Value, path: &Path) -> io::Result<bool> {
    let want = path.display().to_string();
    let namespaces = config
        .pointer_mut("/linux/namespaces")
        .and_then(Value::as_array_mut)
        .ok_or_else(|| io::Error::other("invalid OCI namespaces"))?;
    let pid = namespaces
        .iter_mut()
        .find(|n| n["type"] == "pid")
        .ok_or_else(|| io::Error::other("the bundle has no PID namespace entry"))?;
    if pid["path"].as_str() == Some(want.as_str()) {
        return Ok(false);
    }
    pid["path"] = want.into();
    Ok(true)
}

impl Native {
    pub fn new(root: impl Into<PathBuf>, youki: impl Into<PathBuf>) -> io::Result<Self> {
        Self::new_with(root, youki, None)
    }

    pub fn new_with(
        root: impl Into<PathBuf>,
        youki: impl Into<PathBuf>,
        net_cfg: Option<net::NetConfig>,
    ) -> io::Result<Self> {
        Self::new_with_profile(root, youki, net_cfg, None)
    }

    pub fn new_with_profile(
        root: impl Into<PathBuf>,
        youki: impl Into<PathBuf>,
        net_cfg: Option<net::NetConfig>,
        profile: Option<PathBuf>,
    ) -> io::Result<Self> {
        let profile = profile.as_deref().map(oci::Profile::load).transpose()?;
        let shim = std::env::var_os("KRAB_SHIM")
            .map(PathBuf::from)
            .or_else(|| std::env::current_exe().ok())
            .unwrap_or_else(|| PathBuf::from("krab"));
        Self::open(root.into(), youki.into(), net_cfg, shim, profile)
    }

    fn open(
        root: PathBuf,
        youki: PathBuf,
        net_cfg: Option<net::NetConfig>,
        shim: PathBuf,
        profile: Option<oci::Profile>,
    ) -> io::Result<Self> {
        fs::create_dir_all(&root)?;
        let root = fs::canonicalize(&root)?;
        if !sys::option_safe(&root) {
            return Err(io::Error::other(
                "native root must not contain spaces, ',' or ':'",
            ));
        }
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700))?;
        for d in [
            "blobs",
            "layers",
            "images",
            "containers",
            "logs",
            "volumes",
            "youki",
        ] {
            fs::create_dir_all(root.join(d))?;
        }
        let net = match net_cfg {
            Some(c) => Some(Arc::new(net::Net::open(&root.join("net"), c)?)),
            None => None,
        };
        let me = Self {
            inner: Arc::new(Inner {
                root,
                youki,
                shim,
                adopt: Mutex::new(Vec::new()),
                state: Mutex::new(HashMap::new()),
                execs: Mutex::new(HashMap::new()),
                key_locks: Mutex::new(HashMap::new()),
                image_volume_gc: tokio::sync::Mutex::new(()),
                seq: AtomicU64::new(0),
                net,
                seccomp: profile,
            }),
        };
        me.load()?;
        me.gc_pid_namespaces(None);
        if let Some(n) = &me.inner.net {
            let (live, running, owners) = {
                let g = me.lock();
                (
                    g.keys().cloned().collect(),
                    g.values()
                        .filter(|e| {
                            e.starting || e.meta.state == "running" || e.meta.cleanup_pending
                        })
                        .map(|e| e.meta.id.clone())
                        .collect(),
                    g.iter()
                        .filter_map(|(id, e)| {
                            let uid = e.meta.labels.get("krab.io/uid").filter(|u| !u.is_empty())?;
                            Some((id.clone(), uid.clone()))
                        })
                        .collect(),
                )
            };
            n.restore_owners(&owners)?;
            n.start(&live, &running)?;
            me.rewrite_hosts();
        }
        Ok(me)
    }

    fn ip_of(&self, m: &Meta) -> String {
        if let Some(ip) = &m.host_ip {
            return ip.clone();
        }
        match &self.inner.net {
            Some(n) => pod_key(&m.labels)
                .ok()
                .and_then(|k| n.pod_ip(&k))
                .map(|i| i.to_string())
                .unwrap_or_default(),
            None => POD_IP.into(),
        }
    }

    fn ip6_of(&self, m: &Meta) -> String {
        if m.host_ip.is_some() {
            return String::new();
        }
        match &self.inner.net {
            Some(n) => pod_key(&m.labels)
                .ok()
                .and_then(|k| n.pod_ip6(&k))
                .map(|i| i.to_string())
                .unwrap_or_default(),
            None => String::new(),
        }
    }

    fn info(&self, m: &Meta) -> ContainerInfo {
        let mut i = to_info(m);
        i.ip = self.ip_of(m);
        i.ip6 = self.ip6_of(m);
        i
    }

    async fn net_release(&self, id: &str) -> io::Result<()> {
        if let Some(n) = self.inner.net.clone() {
            let id = id.to_string();
            tokio::task::spawn_blocking(move || n.release(&id))
                .await
                .map_err(io::Error::other)??;
        }
        Ok(())
    }

    fn adopt_pending(&self) {
        let pending = std::mem::take(
            &mut *self
                .inner
                .adopt
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        );
        for (id, epoch, adopt) in pending {
            match adopt {
                Adopt::Starting => self.spawn_launch_recovery(id, epoch, false),
                Adopt::Running(pid) => {
                    tokio::spawn(self.clone().watch(id, epoch, pid));
                }
            }
        }
    }

    pub async fn shutdown_all(&self) {
        if let Err(error) = self.teardown().await {
            eprintln!("krab: teardown: {error}");
        }
    }

    async fn teardown(&self) -> io::Result<()> {
        self.adopt_pending();
        for e in self.lock().values_mut() {
            e.stopping = true;
        }
        let _ = tokio::time::timeout(Duration::from_secs(10), async {
            while self.lock().values().any(|e| e.starting) {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await;
        let ids: Vec<(String, bool)> = {
            self.lock()
                .values()
                .map(|e| (e.meta.id.clone(), e.meta.state == "running"))
                .collect()
        };
        for (id, _) in ids.iter().filter(|(_, running)| *running) {
            let _ = self.youki_status(&["kill", id, "SIGKILL"]).await;
        }
        let mut cleanup_error = None;
        for (id, running) in &ids {
            if *running {
                self.wait_not_running(id, Duration::from_secs(5)).await;
            }
            let (starting, cleanup_pending) = self
                .lock()
                .get(id)
                .map_or((false, false), |e| (e.starting, e.meta.cleanup_pending));
            let result = if starting {
                Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    format!("{id} is still starting"),
                ))
            } else if *running || cleanup_pending {
                self.delete_instance(id).await
            } else {
                let state = self.inner.root.join("youki").join(id).join("state.json");
                match state.try_exists() {
                    Ok(true) => self.delete_instance(id).await,
                    Ok(false) => Ok(()),
                    Err(error) => Err(error),
                }
            };
            if let Err(error) = result {
                eprintln!("krab: preserving network during teardown: {id}: {error}");
                cleanup_error.get_or_insert(error);
            }
        }
        if let Some(error) = cleanup_error {
            return Err(error);
        }
        if let Some(n) = self.inner.net.clone() {
            tokio::task::spawn_blocking(move || n.clean())
                .await
                .map_err(io::Error::other)??;
        }
        Ok(())
    }

    fn load(&self) -> io::Result<()> {
        let Ok(rd) = fs::read_dir(self.inner.root.join("containers")) else {
            return Ok(());
        };
        let mut map = HashMap::new();
        let mut adopt = Vec::new();
        for d in rd.flatten() {
            let Ok(b) = fs::read(d.path().join("meta.json")) else {
                continue;
            };
            let Ok(mut m) = serde_json::from_slice::<Meta>(&b) else {
                continue;
            };
            if !id_ok(&m.id) || d.file_name().to_string_lossy() != m.id {
                continue;
            }
            let epoch = self.inner.seq.fetch_add(1, Ordering::Relaxed);
            let marker = d.path().join(LAUNCH_MARKER);
            let interrupted = marker.try_exists()?;
            let exit = shim::read_exit(&d.path());
            let starting = interrupted && exit.is_none();
            if starting {
                adopt.push((m.id.clone(), epoch, Adopt::Starting));
            } else if let Some(x) = exit
                && (interrupted || m.state == "running" || x.cleanup_pending)
            {
                m.state = "exited".into();
                m.exit_code = x.code;
                m.oom_killed = x.code == 137 && oom_killed(&m.id);
                m.finished_at = x.finished_at;
                m.pid = 0;
                m.cleanup_pending = x.cleanup_pending;
                if self.persist(&m).is_ok() && interrupted {
                    let _ = fs::remove_file(marker);
                }
            } else if m.state == "running"
                && let Some(pid) = self.shim_alive(&d.path())
            {
                adopt.push((m.id.clone(), epoch, Adopt::Running(pid)));
            } else if m.state == "running" {
                m.state = "exited".into();
                m.exit_code = 137;
                m.finished_at = logfile::now_ts();
                m.pid = 0;
                m.cleanup_pending = true;
                if self.persist(&m).is_ok()
                    && let Ok(guard) = try_cleanup_guard(&d.path())
                {
                    let youki = |args: &[&str]| {
                        std::process::Command::new(&self.inner.youki)
                            .arg("--root")
                            .arg(self.inner.root.join("youki"))
                            .args(args)
                            .stdin(Stdio::null())
                            .stdout(Stdio::null())
                            .stderr(Stdio::null())
                            .status()
                    };
                    let _ = youki(&["kill", &m.id, "SIGKILL"]);
                    std::thread::sleep(Duration::from_millis(200));
                    let deleted =
                        self.oci_delete(&d.path(), &m.id, guard)
                            .and_then(|mut command| {
                                command.stdout(Stdio::null()).stderr(Stdio::null()).status()
                            });
                    if deleted.is_ok_and(|status| status.success()) {
                        m.cleanup_pending = false;
                        let _ = self.persist(&m);
                    }
                }
            }
            map.insert(
                m.id.clone(),
                Entry {
                    meta: m,
                    stopping: false,
                    epoch,
                    backoff_ms: 0,
                    launched: None,
                    starting,
                    removing: false,
                },
            );
        }
        *self.lock() = map;
        *self
            .inner
            .adopt
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = adopt;
        Ok(())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Entry>> {
        self.inner
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn execs(&self) -> std::sync::MutexGuard<'_, HashMap<String, ExecState>> {
        self.inner
            .execs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn dir(&self, id: &str) -> PathBuf {
        self.inner.root.join("containers").join(id)
    }

    fn rootfs(&self, id: &str) -> PathBuf {
        self.dir(id).join("bundle/rootfs")
    }

    fn log_path(&self, id: &str) -> PathBuf {
        self.inner.root.join("logs").join(format!("{id}.log"))
    }

    fn persist(&self, m: &Meta) -> io::Result<()> {
        write_atomic(
            &self.dir(&m.id).join("meta.json"),
            &serde_json::to_vec(m).map_err(io::Error::other)?,
        )
    }

    fn bundle_config(&self, id: &str) -> PathBuf {
        self.dir(id).join("bundle/config.json")
    }

    fn read_bundle_config(
        &self,
        id: &str,
        shares: Option<u64>,
        quota: Option<i64>,
        memory_limit: Option<crate::MemoryLimit>,
    ) -> io::Result<Value> {
        let mut config: Value =
            serde_json::from_slice(&fs::read(self.bundle_config(id))?).map_err(io::Error::other)?;
        let resources = config
            .pointer_mut("/linux/resources")
            .and_then(Value::as_object_mut)
            .ok_or_else(|| io::Error::other("invalid OCI resources"))?;
        let cpu = resources
            .entry("cpu")
            .or_insert_with(|| Value::Object(Default::default()))
            .as_object_mut()
            .ok_or_else(|| io::Error::other("invalid OCI CPU resources"))?;
        if let Some(shares) = shares {
            cpu.insert("shares".into(), shares.into());
        }
        let quota = quota.or_else(|| {
            (cpu.contains_key("shares") && !cpu.contains_key("quota"))
                .then_some(crate::cgroup::CPU_UNLIMITED)
        });
        if let Some(quota) = quota {
            cpu.insert("quota".into(), quota.into());
            cpu.insert("period".into(), crate::cgroup::cfs_period_us().into());
        }
        let have_shares = cpu.contains_key("shares");
        match memory_limit {
            Some(crate::MemoryLimit::Bytes(limit)) => {
                resources.insert(
                    "memory".into(),
                    serde_json::json!({"limit": limit, "swap": limit}),
                );
            }
            Some(crate::MemoryLimit::Unlimited) => {
                resources.insert(
                    "memory".into(),
                    serde_json::json!({"limit": -1, "swap": -1}),
                );
            }
            None if have_shares => {
                resources
                    .entry("memory")
                    .or_insert_with(|| serde_json::json!({"limit": -1, "swap": -1}));
            }
            None => {}
        }
        Ok(config)
    }

    fn youki(&self) -> Command {
        let mut c = Command::new(&self.inner.youki);
        c.arg("--root").arg(self.inner.root.join("youki"));
        c.stdin(Stdio::null());
        c
    }

    async fn youki_status(&self, args: &[&str]) -> io::Result<std::process::Output> {
        let mut command = self.youki();
        command.args(args);
        Self::youki_output(command).await
    }

    async fn youki_output(mut command: Command) -> io::Result<std::process::Output> {
        command.kill_on_drop(true);
        tokio::time::timeout(Duration::from_secs(30), command.output())
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "youki timed out"))?
    }

    fn oci_delete(
        &self,
        dir: &Path,
        id: &str,
        guard: fs::File,
    ) -> io::Result<std::process::Command> {
        let mut command = shim::oci_command(
            &self.inner.shim,
            guard,
            dir,
            &self.inner.youki,
            &self.inner.root.join("youki"),
            &["delete", "--force", id],
        )?;
        command.stdin(Stdio::null());
        Ok(command)
    }

    async fn delete_instance(&self, id: &str) -> io::Result<()> {
        let dir = self.dir(id);
        fs::create_dir_all(&dir)?;
        let guard = try_oci_guard(&dir)?;
        if let Some(operation) = shim::active_oci(&dir)? {
            if operation == "run" && (dir.join("init.pid").exists() || dir.join("pid").exists()) {
                let _ = self.youki_status(&["kill", id, "SIGKILL"]).await;
            }
            return Err(shim::oci_active_error());
        }
        let command = Command::from(self.oci_delete(&dir, id, guard)?);
        let output = Self::youki_output(command)
            .await
            .map_err(|e| io::Error::new(e.kind(), format!("youki cleanup for {id}: {e}")))?;
        if output.status.success() {
            return Ok(());
        }
        Err(io::Error::other(format!(
            "youki cleanup for {id} failed ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        )))
    }

    fn clear_cleanup_pending(&self, id: &str) -> io::Result<()> {
        let mut entries = self.lock();
        let entry = entries.get_mut(id).ok_or_else(|| not_found(id))?;
        for file in [LAUNCH_MARKER, "exit"] {
            if let Err(error) = fs::remove_file(self.dir(id).join(file))
                && error.kind() != io::ErrorKind::NotFound
            {
                return Err(error);
            }
        }
        let mut meta = entry.meta.clone();
        meta.cleanup_pending = false;
        self.persist(&meta)?;
        entry.meta = meta;
        Ok(())
    }

    fn pod_cleanup_pending(&self, key: &str, uid: &str) -> bool {
        self.lock().values().any(|entry| {
            (entry.starting || entry.meta.cleanup_pending)
                && entry.meta.labels.get("krab.io/uid").map(String::as_str) == Some(uid)
                && pod_key(&entry.meta.labels).is_ok_and(|pod| pod == key)
        })
    }

    fn gc_pid_namespaces(&self, assigned: Option<&BTreeMap<String, String>>) {
        if let Err(e) = pause::gc(&self.inner.root, assigned, || {
            self.lock()
                .values()
                .filter_map(|e| e.meta.pidns_key.as_deref().map(pause::holder_name))
                .collect()
        }) {
            eprintln!("krab: shared PID namespace cleanup: {e}");
        }
    }

    fn meta(&self, id: &str) -> io::Result<Meta> {
        let g = self.lock();
        g.get(id)
            .map(|e| e.meta.clone())
            .ok_or_else(|| not_found(id))
    }

    fn ensure_managed(&self, id: &str) -> io::Result<Meta> {
        let m = self.meta(id)?;
        if is_managed(&to_info(&m)) {
            Ok(m)
        } else {
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("container {id} is not managed by krab"),
            ))
        }
    }

    fn is_running(&self, id: &str) -> bool {
        self.lock()
            .get(id)
            .is_some_and(|e| e.meta.state == "running")
    }

    fn image_path(&self, image: &str) -> PathBuf {
        self.inner
            .root
            .join("images")
            .join(format!("{}.json", registry::sha256_hex(image.as_bytes())))
    }

    fn load_image(&self, image: &str) -> io::Result<ImageRecord> {
        let b = fs::read(self.image_path(image))
            .map_err(|e| io::Error::new(e.kind(), format!("image {image} is not present: {e}")))?;
        let rec: ImageRecord = serde_json::from_slice(&b).map_err(io::Error::other)?;
        for l in &rec.layers {
            registry::digest_hex(&format!("sha256:{l}"))?;
            if !self.inner.root.join("layers").join(l).is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("image {image}: layer {l} is missing"),
                ));
            }
        }
        Ok(rec)
    }

    async fn save_image_record(&self, record: &ImageRecord) -> io::Result<()> {
        let _gc = self.inner.image_volume_gc.lock().await;
        let path = self.image_path(&record.image);
        match fs::read(&path) {
            Ok(previous)
                if serde_json::from_slice::<ImageRecord>(&previous)
                    .is_ok_and(|old| !old.layers.is_empty() && old.layers != record.layers) =>
            {
                let retired = self
                    .inner
                    .root
                    .join("images")
                    .join(format!("retired-{}.json", registry::sha256_hex(&previous)));
                if !retired.try_exists()? {
                    write_atomic(&retired, &previous)?;
                }
            }
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
        write_atomic(
            &path,
            &serde_json::to_vec(record).map_err(io::Error::other)?,
        )
    }

    fn key_lock(&self, key: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut m = self
            .inner
            .key_locks
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(l) = m.get(key).and_then(std::sync::Weak::upgrade) {
            return l;
        }
        m.retain(|_, w| w.strong_count() > 0);
        let l = Arc::new(tokio::sync::Mutex::new(()));
        m.insert(key.to_string(), Arc::downgrade(&l));
        l
    }

    fn mount_rootfs(&self, id: &str, layers: &[String]) -> io::Result<()> {
        let rootfs = self.rootfs(id);
        if sys::is_mounted(&rootfs) {
            return Ok(());
        }
        let lower: Vec<PathBuf> = layers
            .iter()
            .map(|l| self.inner.root.join("layers").join(l))
            .collect();
        let d = self.dir(id);
        sys::mount_overlay(&lower, &d.join("upper"), &d.join("work"), &rootfs)
    }

    async fn mount_rootfs_guarded(&self, id: &str, layers: &[String]) -> io::Result<()> {
        let _gc = self.inner.image_volume_gc.lock().await;
        self.mount_rootfs(id, layers)
    }

    fn shim_alive(&self, dir: &Path) -> Option<i32> {
        let (pid, start) = shim::read_shim_pid(dir)?;
        if shim::proc_starttime(pid)? != start {
            return None;
        }
        let exe = fs::read_link(format!("/proc/{pid}/exe")).ok()?;
        let comm = fs::read_to_string(format!("/proc/{pid}/comm"))
            .ok()
            .unwrap_or_default();
        let argv = fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
        let want = fs::canonicalize(&self.inner.shim).unwrap_or_else(|_| self.inner.shim.clone());
        shim_identity(
            &exe.to_string_lossy(),
            &want.to_string_lossy(),
            comm.trim(),
            &argv,
        )
        .then_some(pid)
    }

    fn rewrite_hosts(&self) {
        let g = self.lock();
        let ips: HashMap<&str, String> = g
            .values()
            .map(|e| (e.meta.id.as_str(), self.ip_of(&e.meta)))
            .collect();
        let mut all: Vec<(String, String)> = g
            .values()
            .flat_map(|e| {
                let ip = ips[e.meta.id.as_str()].clone();
                e.meta.aliases.iter().map(move |a| (ip.clone(), a.clone()))
            })
            .collect();
        all.sort();
        all.dedup();
        for e in g.values().filter(|e| e.meta.host_ip.is_none()) {
            let _ = fs::write(
                self.dir(&e.meta.id).join("hosts"),
                oci::pod_hosts_with(
                    &e.meta.hostname,
                    e.meta.hostname_domain.as_deref().unwrap_or(""),
                    &ips[e.meta.id.as_str()],
                    &all,
                    &e.meta.host_aliases,
                ),
            );
        }
    }

    fn cleanup_dir(&self, id: &str) {
        let _ = sys::umount(&self.rootfs(id));
        let _ = fs::remove_dir_all(self.dir(id));
    }

    fn launch<'a>(
        &self,
        id: &str,
        expected_epoch: Option<&'a mut u64>,
    ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + 'a>> {
        let me = self.clone();
        let id = id.to_string();
        Box::pin(async move { me.launch_inner(id, expected_epoch).await })
    }

    async fn launch_inner(&self, id: String, expected_epoch: Option<&mut u64>) -> io::Result<()> {
        let automatic = expected_epoch.is_some();
        let (meta, epoch) = {
            // The restart mount must not overlap the image GC's window between its
            // in-use snapshot and the layer deletions: a GC that snapshotted before
            // this entry reached the map could otherwise remove the layers of a rootfs
            // this mount is about to establish. The GC re-checks under this lock in the
            // opposite direction (gc -> state), so taking it before the state lock
            // keeps the one legal order.
            let _gc = self.inner.image_volume_gc.lock().await;
            let mut g = self.lock();
            let e = g.get_mut(&id).ok_or_else(|| not_found(&id))?;
            if e.removing && !automatic {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "container is being removed",
                ));
            }
            if e.removing
                || e.starting
                || e.meta.state == "running"
                || expected_epoch
                    .as_deref()
                    .is_some_and(|&epoch| epoch != e.epoch || e.stopping)
            {
                return Ok(());
            }
            if e.meta.cleanup_pending && automatic {
                return Err(io::Error::other(format!(
                    "container {id} still needs cleanup after losing its shim"
                )));
            }
            if !e.meta.cleanup_pending {
                self.mount_rootfs(&id, &e.meta.layers)?;
            }
            e.starting = true;
            e.epoch = self.inner.seq.fetch_add(1, Ordering::Relaxed);
            if let Some(expected_epoch) = expected_epoch {
                *expected_epoch = e.epoch;
                e.meta.restart_count += 1;
            } else {
                e.stopping = false;
            }
            e.launched = Some(Instant::now());
            (e.meta.clone(), e.epoch)
        };
        let rt = self.clone();
        tokio::spawn(async move {
            let mut guard = rt.starting(&id, epoch);
            guard.automatic = automatic;
            if meta.cleanup_pending {
                rt.delete_instance(&id).await?;
                rt.clear_cleanup_pending(&id)?;
                rt.mount_rootfs_guarded(&id, &meta.layers).await?;
            }
            if !automatic && let Some(n) = rt.inner.net.clone() {
                let key = id.clone();
                tokio::task::spawn_blocking(move || n.resume(&key))
                    .await
                    .map_err(io::Error::other)??;
            }
            rt.run_launch(&meta, guard).await
        })
        .await
        .map_err(io::Error::other)?
    }

    fn starting<'a>(&'a self, id: &'a str, epoch: u64) -> Starting<'a> {
        Starting {
            n: self,
            id,
            epoch,
            automatic: false,
            recovering: false,
        }
    }

    async fn run_launch(&self, meta: &Meta, guard: Starting<'_>) -> io::Result<()> {
        let id = guard.id;
        if let Some(shares) = meta.cpu_shares_override {
            let config = self.read_bundle_config(
                id,
                Some(shares),
                meta.cpu_quota_override,
                meta.memory_limit_override,
            )?;
            write_atomic(
                &self.bundle_config(id),
                &serde_json::to_vec(&config).map_err(io::Error::other)?,
            )?;
        }
        if let Some(key) = &meta.pidns_key {
            // The holder started at create time may be gone by now: resolve the
            // live one and point the bundle at it before youki joins the path.
            let root = self.inner.root.clone();
            let key = key.clone();
            let uid = meta.labels.get("krab.io/uid").cloned().unwrap_or_default();
            let ns = tokio::task::spawn_blocking(move || pause::ensure(&root, &key, &uid))
                .await
                .map_err(io::Error::other)??;
            let mut config: Value = serde_json::from_slice(&fs::read(self.bundle_config(id))?)
                .map_err(io::Error::other)?;
            if set_pid_namespace(&mut config, &ns)? {
                write_atomic(
                    &self.bundle_config(id),
                    &serde_json::to_vec(&config).map_err(io::Error::other)?,
                )?;
            }
        }
        let d = self.dir(id);
        let oci_guard = try_cleanup_guard(&d)?;
        let command = Command::from(self.oci_delete(&d, id, oci_guard)?);
        Self::youki_output(command).await?;
        for f in ["pid", "init.pid", "exit", "shim.pid"] {
            if let Err(error) = fs::remove_file(d.join(f))
                && error.kind() != io::ErrorKind::NotFound
            {
                return Err(error);
            }
        }
        let args = shim::Args {
            youki: self.inner.youki.clone(),
            root: self.inner.root.join("youki"),
            bundle: d.join("bundle"),
            dir: d.clone(),
            log: self.log_path(id),
            log_max: LOG_MAX,
            id: id.into(),
            stdin: meta.stdin,
            tty: meta.tty,
        };
        let mut cmd = Command::new(&self.inner.shim);
        cmd.arg("shim")
            .args(args.to_args())
            .arg("--launch-guard")
            .stdin(Stdio::from(launch_guard(&d)?))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let child = cmd.spawn();
        drop(cmd);
        let mut child = match child {
            Ok(child) => child,
            Err(error) => {
                let _ = fs::remove_file(d.join(LAUNCH_MARKER));
                return Err(error);
            }
        };
        let launcher = tokio::time::timeout(Duration::from_secs(10), child.wait()).await;
        drop(child);
        self.finish_or_recover_launch(guard, launcher.is_err())
            .await
    }

    async fn finish_or_recover_launch(
        &self,
        mut guard: Starting<'_>,
        launcher_timed_out: bool,
    ) -> io::Result<()> {
        let id = guard.id;
        let d = self.dir(id);
        if let Err(error) = wait_shim_publication(&d).await {
            guard.recovering = true;
            self.spawn_launch_recovery(id.into(), guard.epoch, guard.automatic);
            if guard.automatic {
                return Ok(());
            }
            return Err(error);
        }
        let result = self.finish_launch(id, guard.epoch).await;
        if launcher_timed_out && result.is_err() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "krab shim timed out",
            ));
        }
        result
    }

    fn spawn_launch_recovery(&self, id: String, epoch: u64, automatic: bool) {
        tokio::spawn(Self::recover_launch(
            Arc::downgrade(&self.inner),
            id,
            epoch,
            automatic,
        ));
    }

    async fn recover_launch(inner: Weak<Inner>, id: String, epoch: u64, automatic: bool) {
        let mut reported = false;
        while let Some(strong) = inner.upgrade() {
            let runtime = Self { inner: strong };
            match wait_shim_publication(&runtime.dir(&id)).await {
                Ok(()) => {
                    let result = {
                        let _guard = runtime.starting(&id, epoch);
                        runtime.finish_launch(&id, epoch).await
                    };
                    if let Err(error) = result {
                        eprintln!("krab: recovering launch of {id}: {error}");
                        if automatic && let Some(delay) = runtime.next_restart_delay(&id, epoch) {
                            drop(runtime);
                            Self::retry_launch(inner, id, epoch, delay).await;
                        }
                    }
                    return;
                }
                Err(error) if !reported => {
                    eprintln!("krab: retrying recovery of {id}: {error}");
                    reported = true;
                }
                Err(_) => {}
            }
            drop(runtime);
            tokio::time::sleep(SHIM_PUBLICATION_RETRY).await;
        }
    }

    async fn finish_launch(&self, id: &str, epoch: u64) -> io::Result<()> {
        let d = self.dir(id);
        let live_shim = self.shim_alive(&d).is_some();
        let tty = self.meta(id)?.tty;
        let mut pid = 0i64;
        let mut early = None;
        for _ in 0..START_TRIES {
            if let Some(x) = shim::read_exit(&d) {
                early = Some(x);
                break;
            }
            let pid_file = if tty { "init.pid" } else { "pid" };
            if let Ok(s) = fs::read_to_string(d.join(pid_file))
                && let Ok(p) = s.trim().parse::<i64>()
                && p > 0
                && (!tty
                    || shim::oci_state(&self.inner.root.join("youki"), id)
                        .is_some_and(|s| s.status == "running" && s.pid == Some(p)))
            {
                pid = p;
                break;
            }
            if !live_shim {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let shim_pid = match early {
            None if pid > 0 => self.shim_alive(&d),
            _ => None,
        };
        let Some(shim_pid) = shim_pid else {
            let recorded = early.or_else(|| shim::read_exit(&d));
            if recorded.is_none()
                && pid <= 0
                && let Some(sp) = self.shim_alive(&d)
            {
                unsafe {
                    libc::kill(sp, libc::SIGKILL);
                }
                wait_exit(sp, &d).await;
            }
            let x = recorded.or_else(|| shim::read_exit(&d)).unwrap_or_else(|| {
                let was_running = self
                    .lock()
                    .get(id)
                    .is_some_and(|e| e.meta.state == "running");
                let code = if was_running || pid > 0 || d.join("init.pid").exists() {
                    137
                } else {
                    -1
                };
                shim::Exit::new(code, code == 137 || d.join("shim.pid").exists())
            });
            let oom = x.code == 137 && oom_killed(id);
            {
                let mut g = self.lock();
                if let Some(e) = g.get_mut(id).filter(|e| e.epoch == epoch) {
                    e.meta.state = "exited".into();
                    e.meta.exit_code = x.code;
                    e.meta.oom_killed = oom;
                    e.meta.started_at = logfile::now_ts();
                    e.meta.finished_at = x.finished_at;
                    e.meta.pid = 0;
                    e.meta.cleanup_pending = x.cleanup_pending;
                    self.persist(&e.meta)?;
                }
            }
            fs::remove_file(d.join(LAUNCH_MARKER))?;
            if x.cleanup_pending {
                self.delete_instance(id).await?;
                self.clear_cleanup_pending(id)?;
            }
            if (!tty && x.code == 0) || d.join("pid").exists() {
                return Ok(());
            }
            return Err(io::Error::other(format!(
                "container {id} failed to start (exit code {}), see its logs",
                x.code
            )));
        };
        {
            let mut g = self.lock();
            if let Some(e) = g.get_mut(id).filter(|e| e.epoch == epoch) {
                if e.meta.state != "running" {
                    e.meta.started_at = logfile::now_ts();
                }
                e.meta.state = "running".into();
                e.meta.finished_at = String::new();
                e.meta.exit_code = 0;
                e.meta.oom_killed = false;
                e.meta.pid = pid;
                if self.persist(&e.meta).is_ok() {
                    let _ = fs::remove_file(d.join(LAUNCH_MARKER));
                }
            }
        }
        tokio::spawn(self.clone().watch(id.into(), epoch, shim_pid));
        Ok(())
    }

    async fn watch(self, id: String, epoch: u64, shim_pid: i32) {
        let d = self.dir(&id);
        wait_exit(shim_pid, &d).await;
        let x = shim::read_exit(&d).unwrap_or_else(|| shim::Exit::new(137, true));
        let code = x.code;
        let oom = code == 137 && oom_killed(&id);
        let delay = {
            let mut g = self.lock();
            let Some(e) = g.get_mut(&id).filter(|e| e.epoch == epoch) else {
                return;
            };
            e.meta.state = "exited".into();
            e.meta.exit_code = code;
            e.meta.oom_killed = oom;
            e.meta.finished_at = x.finished_at;
            e.meta.pid = 0;
            e.meta.cleanup_pending = x.cleanup_pending;
            let _ = self.persist(&e.meta);
            if x.cleanup_pending {
                return;
            }
            let restart = !e.stopping && e.meta.restart_after(code);
            if !restart {
                None
            } else {
                if e.launched
                    .is_some_and(|t| t.elapsed() >= Duration::from_secs(10))
                {
                    e.backoff_ms = 0;
                }
                Some(e.advance_restart_backoff())
            }
        };
        let Some(delay) = delay else {
            if let Some(n) = self.inner.net.clone() {
                let _ = tokio::task::spawn_blocking(move || {
                    n.suspend_when(&id, || {
                        self.lock()
                            .get(&id)
                            .is_some_and(|e| e.epoch == epoch && !e.removing)
                    })
                })
                .await;
            }
            return;
        };
        let inner = Arc::downgrade(&self.inner);
        drop(self);
        Self::retry_launch(inner, id, epoch, delay).await;
    }

    fn next_restart_delay(&self, id: &str, epoch: u64) -> Option<Duration> {
        let mut entries = self.lock();
        let entry = entries.get_mut(id).filter(|entry| {
            entry.epoch == epoch
                && !entry.stopping
                && !entry.removing
                && !entry.starting
                && !entry.meta.cleanup_pending
        })?;
        Some(entry.advance_restart_backoff())
    }

    async fn retry_launch(inner: Weak<Inner>, id: String, mut epoch: u64, mut delay: Duration) {
        let mut reported = false;
        loop {
            tokio::time::sleep(delay).await;
            let Some(inner) = inner.upgrade() else {
                return;
            };
            let runtime = Self { inner };
            let Err(error) = runtime.launch(&id, Some(&mut epoch)).await else {
                return;
            };
            let Some(next_delay) = runtime.next_restart_delay(&id, epoch) else {
                return;
            };
            delay = next_delay;
            if !reported {
                eprintln!("krab: retrying restart of {id}: {error}");
                reported = true;
            }
        }
    }

    async fn wait_not_running(&self, id: &str, limit: Duration) -> bool {
        let deadline = Instant::now() + limit;
        loop {
            if !self.is_running(id) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    async fn stop_running(&self, id: &str, timeout_secs: u64) -> io::Result<()> {
        if !self.is_running(id) {
            return Ok(());
        }
        let _ = self.youki_status(&["kill", id, "SIGTERM"]).await;
        if self
            .wait_not_running(id, Duration::from_secs(timeout_secs))
            .await
        {
            return Ok(());
        }
        let _ = self.youki_status(&["kill", id, "SIGKILL"]).await;
        if self.wait_not_running(id, Duration::from_secs(10)).await {
            Ok(())
        } else {
            Err(io::Error::other(format!("container {id} did not stop")))
        }
    }

    async fn pull_inner(
        &self,
        image: &str,
        credentials: Option<registry::Credentials>,
        until: Instant,
    ) -> io::Result<()> {
        let r = registry::parse_reference(image)?;
        let reference = r.reference.clone();
        let mut s = Session::new(r, credentials);
        let (mut digest, mut m) = s.manifest(&reference).await?;
        if let Manifest::Index(list) = &m {
            let d = registry::pick_platform(list, registry::host_arch())
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::NotFound,
                        format!("{image}: no linux/{} image", registry::host_arch()),
                    )
                })?
                .digest
                .clone();
            registry::digest_hex(&d)?;
            (digest, m) = s.manifest(&d).await?;
        }
        let Manifest::Image { config, layers } = m else {
            return Err(io::Error::other(format!("{image}: nested image index")));
        };
        let cfg =
            registry::image_config(&s.blob_bytes(&config.digest, registry::MAX_CONFIG).await?)?;
        let mut hexes = Vec::new();
        let mut budget = layer::Limits::default();
        for l in &layers {
            let hex = registry::digest_hex(&l.digest)?.to_string();
            let dst = self.inner.root.join("layers").join(&hex);
            let lowers: Vec<PathBuf> = hexes
                .iter()
                .rev()
                .map(|h: &String| self.inner.root.join("layers").join(h))
                .collect();
            let ll = self.key_lock(&format!("layer:{hex}"));
            let _lg = ll.lock().await;
            if !dst.is_dir() {
                let blob = self.inner.root.join("blobs").join(&hex);
                s.blob_to_file(&l.digest, &blob, registry::MAX_LAYER)
                    .await?;
                budget = tokio::task::spawn_blocking(move || {
                    install_layer(&blob, &dst, budget, &lowers, until)
                })
                .await
                .map_err(io::Error::other)??;
            }
            hexes.push(hex);
        }
        let rec = ImageRecord {
            image: image.to_string(),
            digest,
            config_digest: config.digest,
            layers: hexes,
            config: cfg,
        };
        self.save_image_record(&rec).await
    }

    fn exec_cmd(&self, m: &Meta, cmd: &[String], tty: bool) -> io::Result<Command> {
        if cmd.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "exec: empty command",
            ));
        }
        if m.state != "running" {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("container {} is not running", m.id),
            ));
        }
        let mut c = self.youki();
        c.arg("exec");
        if m.no_new_privs {
            c.arg("--no-new-privs");
        }
        if tty {
            c.arg("--tty");
        }
        c.arg(&m.id).arg("--").args(cmd);
        Ok(c)
    }

    fn seccomp_profile(&self, spec: &ContainerSpec) -> io::Result<Option<&Value>> {
        match (&self.inner.seccomp, spec.seccomp.as_deref()) {
            (Some(p), None | Some("RuntimeDefault")) => Ok(Some(p.value())),
            (Some(_), Some(t @ ("Unconfined" | "Localhost"))) => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("seccompProfile type {t:?} cannot opt out of the operator seccomp profile"),
            )),
            (Some(_), Some(t)) => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("seccompProfile type {t:?} is not supported by the native runtime"),
            )),
            (None, t) => {
                seccomp_supported("the native runtime", t, SUPPORTED_SECCOMP)?;
                Ok(None)
            }
        }
    }
}

fn oom_killed(id: &str) -> bool {
    let Some(cg) = crate::cgroup::native_cgroup_path(id) else {
        return false;
    };
    fs::read_to_string(Path::new(CGROUP_ROOT).join(cg).join("memory.events"))
        .ok()
        .and_then(|t| {
            t.lines()
                .find_map(|l| l.strip_prefix("oom_kill "))
                .and_then(|n| n.trim().parse::<u64>().ok())
        })
        .is_some_and(|n| n > 0)
}

fn to_info(m: &Meta) -> ContainerInfo {
    ContainerInfo {
        id: m.id.clone(),
        name: m.id.clone(),
        image: m.image.clone(),
        image_id: m.image_id.clone(),
        state: m.state.clone(),
        created: m.created,
        labels: m.labels.clone(),
        ports: Vec::new(),
        ip: POD_IP.into(),
        ip6: String::new(),
        started_at: m.started_at.clone(),
        finished_at: m.finished_at.clone(),
        exit_code: m.exit_code,
        oom_killed: m.oom_killed,
        restart_count: m.restart_count,
        tty: m.tty,
        pid: m.pid,
        aliases: None,
    }
}

fn ensure_volume(v: &Path) -> io::Result<()> {
    match fs::create_dir(v) {
        Ok(()) => fs::set_permissions(v, fs::Permissions::from_mode(0o777)),
        Err(e)
            if e.kind() == io::ErrorKind::AlreadyExists
                && fs::symlink_metadata(v).is_ok_and(|m| m.is_dir()) =>
        {
            Ok(())
        }
        Err(e) => Err(e),
    }
}

fn pid_alive(pid: i32) -> bool {
    pid > 0 && unsafe { libc::kill(pid, 0) } == 0
}

#[cfg(target_os = "linux")]
async fn wait_pidfd(pid: i32) -> bool {
    use std::os::fd::{FromRawFd, OwnedFd};
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
    if fd < 0 {
        return io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
    }
    let fd = unsafe { OwnedFd::from_raw_fd(fd as i32) };
    match unsafe {
        tokio::io::unix::AsyncFd::register_with_interest(fd, tokio::io::Interest::READABLE)
    } {
        Ok(a) => a.readable().await.is_ok(),
        Err(_) => false,
    }
}

#[cfg(not(target_os = "linux"))]
async fn wait_pidfd(_pid: i32) -> bool {
    false
}

async fn wait_exit(shim_pid: i32, dir: &Path) {
    if wait_pidfd(shim_pid).await {
        return;
    }
    loop {
        if shim::read_exit(dir).is_some() || !pid_alive(shim_pid) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

fn host_resolv() -> String {
    fs::read_to_string("/etc/resolv.conf").unwrap_or_default()
}

const SUPPORTED_SECCOMP: &[&str] = &["Unconfined"];

#[cfg(any(test, target_os = "linux"))]
fn mounted_image_layers(mountinfo: &str) -> impl Iterator<Item = Vec<String>> + '_ {
    mountinfo
        .lines()
        .filter_map(|line| {
            let (_, fs) = line.split_once(" - ")?;
            let mut fields = fs.split_ascii_whitespace();
            if fields.next()? != "overlay" {
                return None;
            }
            fields
                .nth(1)?
                .split(',')
                .find_map(|option| option.strip_prefix("lowerdir="))
        })
        .map(|dirs| {
            dirs.rsplit(':')
                .filter_map(|dir| {
                    let (parent, digest) = dir.rsplit_once('/')?;
                    (parent.ends_with("/layers")
                        && registry::digest_hex(&format!("sha256:{digest}")).is_ok())
                    .then(|| digest.to_string())
                })
                .collect::<Vec<_>>()
        })
        .filter(|layers| !layers.is_empty())
}

impl Native {
    async fn mount_cached_image_volume(&self, image: &str, target: &Path) -> io::Result<()> {
        let _gc = self.inner.image_volume_gc.lock().await;
        if sys::is_mounted(target) {
            return Ok(());
        }
        let record = self.load_image(image)?;
        let mut lower: Vec<_> = record
            .layers
            .iter()
            .map(|layer| self.inner.root.join("layers").join(layer))
            .collect();
        if lower.len() == 1 {
            let empty = self.inner.root.join("image-volume-empty-lower");
            fs::create_dir_all(&empty)?;
            lower.insert(0, empty);
        }
        sys::mount_readonly_overlay(&lower, target)
    }

    fn gc_images_blocking(&self, low: u64, high: u64) -> io::Result<usize> {
        let root = self.inner.root.clone();
        let free = || crate::host::disk_free_percent(&root.to_string_lossy());
        if free().is_none_or(|f| f >= low) {
            return Ok(0);
        }
        let _volumes = self.inner.image_volume_gc.blocking_lock();
        let (used_imgs, in_use): (_, BTreeSet<Vec<String>>) = {
            let g = self.lock();
            (
                g.values().map(|e| self.image_path(&e.meta.image)).collect(),
                g.values().map(|e| e.meta.layers.clone()).collect(),
            )
        };
        #[cfg(target_os = "linux")]
        let in_use = mounted_image_layers(&fs::read_to_string("/proc/self/mountinfo")?)
            .chain(in_use)
            .collect();
        Self::collect_unused_images(&root, used_imgs, in_use, || {
            free().is_none_or(|f| f >= high)
        })
    }

    fn sweep_abandoned_blob_temps(root: &Path) -> usize {
        let Ok(blobs) = fs::read_dir(root.join("blobs")) else {
            return 0;
        };
        let mut swept = 0;
        for ent in blobs.flatten() {
            let path = ent.path();
            let Some((stem, pid)) = path
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| n.split_once(".tmp"))
            else {
                continue;
            };
            let Ok(owner) = pid.parse::<u32>() else {
                continue;
            };
            if owner == std::process::id()
                || registry::digest_hex(&format!("sha256:{stem}")).is_err()
            {
                continue;
            }
            let Ok(mtime) = ent.metadata().and_then(|m| m.modified()) else {
                continue;
            };
            match mtime.elapsed() {
                Ok(age) if age >= Duration::from_secs(IMAGE_GC_MIN_AGE) => {}
                _ => continue,
            }
            if fs::remove_file(&path).is_ok() {
                swept += 1;
            }
        }
        swept
    }

    fn collect_unused_images(
        root: &Path,
        used_imgs: BTreeSet<PathBuf>,
        in_use: BTreeSet<Vec<String>>,
        enough_free_space: impl Fn() -> bool,
    ) -> io::Result<usize> {
        let swept = Self::sweep_abandoned_blob_temps(root);
        let mut used_layers: BTreeSet<_> = in_use.iter().flatten().cloned().collect();
        let mut recs: Vec<(SystemTime, PathBuf, ImageRecord)> = Vec::new();
        for ent in fs::read_dir(root.join("images"))?.flatten() {
            let path = ent.path();
            let Ok(b) = fs::read(&path) else { continue };
            let Ok(rec) = serde_json::from_slice::<ImageRecord>(&b) else {
                continue;
            };
            let mtime = ent
                .metadata()
                .and_then(|m| m.modified())
                .unwrap_or(UNIX_EPOCH);
            let fresh = mtime
                .elapsed()
                .is_ok_and(|a| a < Duration::from_secs(IMAGE_GC_MIN_AGE));
            if used_imgs.contains(&path) || fresh || in_use.contains(&rec.layers) {
                used_layers.extend(rec.layers.iter().cloned());
            } else {
                recs.push((mtime, path, rec));
            }
        }
        recs.sort_by_key(|r| r.0);
        let mut removed = 0;
        let mut remaining: Vec<_> = recs.iter().collect();
        for (_, path, rec) in &recs {
            if enough_free_space() {
                break;
            }
            if fs::remove_file(path).is_err() {
                continue;
            }
            removed += 1;
            remaining.retain(|r| r.1 != *path);
            let keep: BTreeSet<&String> = used_layers
                .iter()
                .chain(remaining.iter().flat_map(|r| r.2.layers.iter()))
                .collect();
            for l in &rec.layers {
                if !keep.contains(l) && registry::digest_hex(&format!("sha256:{l}")).is_ok() {
                    let _ = fs::remove_dir_all(root.join("layers").join(l));
                }
            }
        }
        Ok(removed + swept)
    }
}

impl Runtime for Native {
    async fn gc_images(&self, low: u64, high: u64) -> io::Result<usize> {
        let me = self.clone();
        tokio::task::spawn_blocking(move || me.gc_images_blocking(low, high))
            .await
            .map_err(io::Error::other)?
    }

    fn name(&self) -> &str {
        "native"
    }

    async fn list(&self) -> io::Result<Vec<ContainerInfo>> {
        self.adopt_pending();
        Ok(self.lock().values().map(|e| self.info(&e.meta)).collect())
    }

    async fn inspect(&self, info: &mut ContainerInfo) -> io::Result<()> {
        self.adopt_pending();
        let m = self
            .meta(&info.id)
            .or_else(|_| self.meta(info.name.trim_start_matches('/')))?;
        *info = self.info(&m);
        Ok(())
    }

    fn startup_resources_verified(&self, info: &ContainerInfo) -> bool {
        if !cfg!(target_os = "linux") || info.state != "running" || info.pid <= 0 {
            return false;
        }
        let Some(cgroup) = crate::cgroup::native_cgroup_path(&info.id) else {
            return false;
        };
        let entries = self.lock();
        let Some(entry) = entries.get(&info.id).filter(|entry| {
            !entry.removing
                && entry.meta.state == "running"
                && entry.meta.pid == info.pid
                && entry.meta.started_at == info.started_at
        }) else {
            return false;
        };
        let Ok(oci) = self.read_bundle_config(
            &entry.meta.id,
            entry.meta.cpu_shares_override,
            entry.meta.cpu_quota_override,
            entry.meta.memory_limit_override,
        ) else {
            return false;
        };
        let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        page_size > 0
            && crate::cgroup::matches_startup_resources(
                &Path::new(CGROUP_ROOT).join(cgroup),
                &oci["linux"]["resources"],
                page_size as u64,
            )
    }

    fn update_container_resources(
        &self,
        info: &mut ContainerInfo,
        update: ContainerResourceUpdate,
    ) -> io::Result<()> {
        if !cfg!(target_os = "linux")
            || !(2..=262_144).contains(&update.shares)
            || update.cpu_quota.is_some_and(|quota| quota < 1000)
        {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "CPU resize requires valid resources on Linux cgroup v2",
            ));
        }
        let cgroup =
            crate::cgroup::native_cgroup_path(&info.id).ok_or_else(|| not_found(&info.id))?;
        let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        if page_size <= 0 {
            return Err(io::Error::last_os_error());
        }
        let mut entries = self.lock();
        let entry = entries
            .get_mut(&info.id)
            .filter(|entry| {
                !entry.starting
                    && !entry.stopping
                    && !entry.removing
                    && entry.meta.state == "running"
                    && entry.meta.pid > 0
                    && entry.meta.pid == info.pid
                    && entry.meta.started_at == info.started_at
                    && entry.meta.labels.get("krab.io/uid") == info.labels.get("krab.io/uid")
                    && entry
                        .meta
                        .labels
                        .get(MANAGED_LABEL)
                        .is_some_and(|label| label == "true")
                    && entry.meta.labels.get(STARTUP_RESOURCES_LABEL)
                        == info.labels.get(STARTUP_RESOURCES_LABEL)
            })
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "container changed before CPU request update",
                )
            })?;
        let mut updated = entry.meta.clone();
        updated.cpu_shares_override = Some(update.shares);
        updated.cpu_quota_override = update.cpu_quota.or(updated.cpu_quota_override);
        updated.memory_limit_override = update.memory_limit.or(updated.memory_limit_override);
        let config = self.read_bundle_config(
            &info.id,
            updated.cpu_shares_override,
            updated.cpu_quota_override,
            updated.memory_limit_override,
        )?;
        updated
            .labels
            .insert(STARTUP_RESOURCES_LABEL.into(), update.resources);
        updated
            .labels
            .insert(CONTAINER_SPEC_HASH_LABEL.into(), update.spec_hash);
        crate::cgroup::update_resources(
            &Path::new(CGROUP_ROOT).join(cgroup),
            &config["linux"]["resources"],
            page_size as u64,
            update.cpu_quota.is_some(),
            update.memory_limit.is_some(),
            || self.persist(&updated),
        )?;
        info.labels = updated.labels.clone();
        entry.meta = updated;
        Ok(())
    }

    fn realign_cpu_shares(&self, info: &mut ContainerInfo, shares: u64) -> io::Result<()> {
        if !cfg!(target_os = "linux") {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "CPU request update requires Linux cgroup v2",
            ));
        }
        let Some(cgroup) = crate::cgroup::native_cgroup_path(&info.id) else {
            return Err(not_found(&info.id));
        };
        let entries = self.lock();
        let entry = entries
            .get(&info.id)
            .filter(|entry| {
                !entry.starting
                    && !entry.stopping
                    && !entry.removing
                    && entry.meta.state == "running"
                    && entry.meta.pid > 0
                    && entry.meta.pid == info.pid
                    && entry.meta.started_at == info.started_at
                    && entry.meta.labels.get("krab.io/uid") == info.labels.get("krab.io/uid")
                    && entry
                        .meta
                        .labels
                        .get(MANAGED_LABEL)
                        .is_some_and(|label| label == "true")
                    && entry.meta.labels.get(STARTUP_RESOURCES_LABEL)
                        == info.labels.get(STARTUP_RESOURCES_LABEL)
            })
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "container changed before CPU weight realign",
                )
            })?;
        let config = self.read_bundle_config(
            &info.id,
            Some(shares),
            entry.meta.cpu_quota_override,
            entry.meta.memory_limit_override,
        )?;
        let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        if page_size <= 0 {
            return Err(io::Error::other("could not read the page size"));
        }
        crate::cgroup::realign_startup_resources(
            &Path::new(CGROUP_ROOT).join(cgroup),
            &config["linux"]["resources"],
            page_size as u64,
        )
    }

    async fn logs(
        &self,
        info: &ContainerInfo,
        opts: &LogOpts,
    ) -> io::Result<mpsc::Receiver<Bytes>> {
        let m = self.meta(&info.id)?;
        let path = self.log_path(&m.id);
        let opts = opts.clone();
        let me = self.clone();
        let (tx, rx) = mpsc::channel(8);
        tokio::spawn(async move {
            let mut render =
                Render::new(opts.timestamps, opts.since_seconds.map(logfile::since_ts));
            let cur = tokio::fs::read(&path).await.unwrap_or_default();
            let mut ino = tokio::fs::metadata(&path).await.map(|m| m.ino()).ok();
            let initial: Vec<u8> = match opts.tail {
                Some(n) => {
                    let t = logfile::tail_lines(&cur, n);
                    if t.len() == cur.len() {
                        let mut all = tokio::fs::read(logfile::rotated(&path))
                            .await
                            .unwrap_or_default();
                        all.extend_from_slice(&cur);
                        logfile::tail_lines(&all, n).to_vec()
                    } else {
                        t.to_vec()
                    }
                }
                None => {
                    let mut all = tokio::fs::read(logfile::rotated(&path))
                        .await
                        .unwrap_or_default();
                    all.extend_from_slice(&cur);
                    all
                }
            };
            let send_lines = |data: &[u8], render: &mut Render| -> Vec<Bytes> {
                let mut chunks = Vec::new();
                let mut out = Vec::new();
                for line in data.split(|b| *b == b'\n').filter(|l| !l.is_empty()) {
                    if let Some(r) = logfile::parse(line)
                        && render.accept(&r)
                    {
                        render.render(&r, &mut out);
                        if out.len() >= 32 * 1024 {
                            chunks.push(Bytes::from(std::mem::take(&mut out)));
                        }
                    }
                }
                if !out.is_empty() {
                    chunks.push(Bytes::from(out));
                }
                chunks
            };
            for c in send_lines(&initial, &mut render) {
                if tx.send(c).await.is_err() {
                    return;
                }
            }
            drop(initial);
            if !opts.follow {
                return;
            }
            let mut pos = cur.len() as u64;
            drop(cur);
            loop {
                tokio::time::sleep(Duration::from_millis(250)).await;
                if tx.is_closed() {
                    return;
                }
                let running = me.is_running(&m.id);
                let Ok(md) = tokio::fs::metadata(&path).await else {
                    if !running {
                        return;
                    }
                    continue;
                };
                if Some(md.ino()) != ino || md.len() < pos {
                    ino = Some(md.ino());
                    pos = 0;
                }
                if md.len() > pos {
                    let Ok(mut f) = tokio::fs::File::open(&path).await else {
                        continue;
                    };
                    use tokio::io::AsyncSeekExt;
                    if f.seek(io::SeekFrom::Start(pos)).await.is_err() {
                        continue;
                    }
                    let want = (md.len() - pos).min(1 << 20) as usize;
                    let mut buf = vec![0u8; want];
                    let Ok(n) = f.read(&mut buf).await else {
                        continue;
                    };
                    buf.truncate(n);
                    let Some(last) = buf.iter().rposition(|b| *b == b'\n') else {
                        continue;
                    };
                    pos += last as u64 + 1;
                    for c in send_lines(&buf[..=last], &mut render) {
                        if tx.send(c).await.is_err() {
                            return;
                        }
                    }
                    continue;
                }
                if !running {
                    return;
                }
            }
        });
        Ok(rx)
    }

    async fn pull_image(
        &self,
        image: &str,
        credentials: Option<registry::Credentials>,
    ) -> io::Result<()> {
        let lock = self.key_lock(&format!("image:{image}"));
        let _g = lock.lock().await;
        let until = Instant::now() + registry::PULL_DEADLINE;
        tokio::time::timeout(
            registry::PULL_DEADLINE,
            self.pull_inner(image, credentials, until),
        )
        .await
        .map_err(|_| {
            io::Error::new(
                io::ErrorKind::TimedOut,
                format!(
                    "{image}: pull exceeded {}s",
                    registry::PULL_DEADLINE.as_secs()
                ),
            )
        })?
    }

    async fn mount_image_volume(
        &self,
        image: &str,
        policy: crate::ImageVolumePull,
        credentials: Option<registry::Credentials>,
        target: &Path,
    ) -> io::Result<()> {
        use crate::ImageVolumePull;
        if !cfg!(target_os = "linux") {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "image volumes require Linux",
            ));
        }
        if sys::is_mounted(target) {
            return Ok(());
        }
        if policy != ImageVolumePull::Always {
            match self.mount_cached_image_volume(image, target).await {
                Err(error)
                    if policy == ImageVolumePull::IfNotPresent
                        && error.kind() == io::ErrorKind::NotFound => {}
                result => return result,
            }
        }
        self.pull_image(image, credentials).await?;
        self.mount_cached_image_volume(image, target).await
    }

    async fn create_container(&self, spec: &ContainerSpec) -> io::Result<String> {
        if !spec.name.starts_with(NAME_PREFIX)
            || spec.labels.get(MANAGED_LABEL).map(String::as_str) != Some("true")
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "container spec is not krab-managed",
            ));
        }
        let seccomp = self.seccomp_profile(spec)?;
        let id = spec.name.clone();
        if !id_ok(&id) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("bad container name {id:?}"),
            ));
        }
        let creation = self.key_lock(&id).lock_owned().await;
        if self.lock().contains_key(&id) {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("container {id} already exists"),
            ));
        }
        let cg = format!(
            "/{}",
            crate::cgroup::native_cgroup_path(&id).unwrap_or_default()
        );
        let pod_net = self
            .inner
            .net
            .clone()
            .filter(|_| spec.host_network.is_none());
        let pod_key = (pod_net.is_some() || spec.share_process_namespace)
            .then(|| pod_key(&spec.labels))
            .transpose()?;
        let uid = spec.labels.get("krab.io/uid").cloned().unwrap_or_default();
        self.load_image(&spec.image)?;
        let pending = PendingAttachment {
            net: None,
            id: id.clone(),
            creation: Some(creation),
        };
        let (attach, mut pending) = match (pod_net, &pod_key) {
            (Some(n), Some(key)) => {
                let (k, u) = (key.clone(), uid.clone());
                let ports = spec.ports.clone();
                tokio::task::spawn_blocking(move || {
                    let mut pending = pending;
                    let attach = n.attach(&k, &pending.id, &u, &ports)?;
                    pending.net = Some((n, tokio::runtime::Handle::current()));
                    Ok::<_, io::Error>((Some(attach), pending))
                })
                .await
                .map_err(io::Error::other)??
            }
            _ => (None, pending),
        };
        let d = self.dir(&id);
        self.cleanup_dir(&id);
        let gc = self.inner.image_volume_gc.lock().await;
        let rec = self.load_image(&spec.image);
        let clean_on_error = rec.is_ok();
        let res = rec.and_then(|rec| {
            for sub in ["bundle/rootfs", "upper", "work"] {
                fs::create_dir_all(d.join(sub))?;
            }
            fs::set_permissions(d.join("bundle"), fs::Permissions::from_mode(0o700))?;
            self.mount_rootfs(&id, &rec.layers)?;
            drop(gc);
            let rootfs = self.rootfs(&id);
            let mut process = oci::merge(spec, &rec.config)?;
            let rd = |p| {
                layer::read_in_root(&rootfs, p, 1 << 20)
                    .map(|b| String::from_utf8_lossy(&b).into_owned())
                    .unwrap_or_default()
            };
            let passwd = rd("etc/passwd");
            let mut user = oci::resolve_user(&process.user, &passwd, &rd("etc/group"))?;
            user.extra.extend(spec.extra_gids.iter().copied());
            oci::set_home(&mut process.env, user.uid, &passwd);
            for m in &spec.mounts {
                if let Mount::Volume { name, .. } = m
                    && crate::policy::data_key_ok(name)
                    && !name.starts_with('.')
                {
                    ensure_volume(&self.inner.root.join("volumes").join(name))?;
                }
            }
            let hostname = match &spec.host_network {
                Some(_) => fs::read_to_string("/proc/sys/kernel/hostname")
                    .unwrap_or_default()
                    .trim()
                    .to_string(),
                None => spec.hostname.clone().unwrap_or_default(),
            };
            fs::write(d.join("hostname"), format!("{hostname}\n"))?;
            let resolv_text = match spec.dns_mode {
                DnsMode::Custom => {
                    oci::resolv_custom(&spec.dns_nameservers, &spec.dns_search, &spec.dns_options)
                }
                DnsMode::Host => oci::resolv_conf(
                    &host_resolv(),
                    &spec.dns_search,
                    &spec.dns_options,
                    &spec.dns_nameservers,
                ),
                DnsMode::Cluster => match &self.inner.net {
                    Some(n) => oci::resolv_conf(
                        &net::pod_resolv_with(
                            n.dns().map(|v4| (v4, n.dns6())),
                            &host_resolv(),
                            &fs::read_to_string("/run/systemd/resolve/resolv.conf")
                                .unwrap_or_default(),
                            |ip| n.may_reach(ip),
                        ),
                        &spec.dns_search,
                        &spec.dns_options,
                        &spec.dns_nameservers,
                    ),
                    None => oci::resolv_conf(
                        &host_resolv(),
                        &spec.dns_search,
                        &spec.dns_options,
                        &spec.dns_nameservers,
                    ),
                },
            };
            fs::write(d.join("resolv.conf"), resolv_text)?;
            let own_ip = spec
                .host_network
                .clone()
                .or_else(|| attach.as_ref().map(|a| a.ip.to_string()))
                .unwrap_or_else(|| POD_IP.into());
            for e in process.env.iter_mut() {
                if e.contains(crate::POD_IP_TOKEN) {
                    *e = e.replace(crate::POD_IP_TOKEN, &own_ip);
                }
            }
            let hosts = match &spec.host_network {
                Some(_) => oci::host_network_hosts(
                    &fs::read_to_string("/etc/hosts").unwrap_or_default(),
                    &spec.host_aliases,
                ),
                None => oci::pod_hosts_with(
                    &hostname,
                    spec.hostname_domain.as_deref().unwrap_or(""),
                    &own_ip,
                    &[],
                    &spec.host_aliases,
                ),
            };
            fs::write(d.join("hosts"), hosts)?;
            let pidns = match &pod_key {
                Some(k) if spec.share_process_namespace => {
                    Some(pause::ensure(&self.inner.root, k, &uid)?)
                }
                _ => None,
            };
            let b = oci::Bundle {
                cgroups_path: &cg,
                hosts: &d.join("hosts"),
                resolv: &d.join("resolv.conf"),
                hostname_file: &d.join("hostname"),
                volume_root: &self.inner.root.join("volumes"),
                netns: attach.as_ref().map(|a| a.netns.as_path()),
                pidns: pidns.as_deref(),
                seccomp,
            };
            let cfg = oci::config_json(spec, &process, &user, &b)?;
            fs::write(
                d.join("bundle/config.json"),
                serde_json::to_vec_pretty(&cfg).map_err(io::Error::other)?,
            )?;
            let m = Meta {
                id: id.clone(),
                image: spec.image.clone(),
                image_id: rec.config_digest.clone(),
                labels: spec.labels.clone(),
                created: now_secs(),
                state: "created".into(),
                started_at: "0001-01-01T00:00:00Z".into(),
                finished_at: "0001-01-01T00:00:00Z".into(),
                tty: spec.tty,
                stdin: spec.stdin,
                restart: match spec.restart {
                    crate::RestartPolicy::Always => "Always",
                    crate::RestartPolicy::OnFailure => "OnFailure",
                    crate::RestartPolicy::Never => "Never",
                }
                .into(),
                aliases: spec.aliases.clone(),
                host_aliases: spec.host_aliases.clone(),
                host_ip: spec.host_network.clone(),
                hostname,
                hostname_domain: spec.hostname_domain.clone(),
                no_new_privs: !spec.allow_privilege_escalation,
                layers: rec.layers.clone(),
                pidns_key: pod_key.filter(|_| spec.share_process_namespace),
                ..Default::default()
            };
            self.persist(&m)?;
            Ok(m)
        });
        let m = match res {
            Ok(m) => m,
            Err(e) => {
                if clean_on_error {
                    self.cleanup_dir(&id);
                    if pending.net.is_none() {
                        pending.net = self
                            .inner
                            .net
                            .clone()
                            .map(|net| (net, tokio::runtime::Handle::current()));
                    }
                }
                if let Some(release) = pending.release() {
                    let _ = release.await;
                }
                return Err(e);
            }
        };
        self.lock().insert(
            id.clone(),
            Entry {
                meta: m,
                stopping: false,
                epoch: self.inner.seq.fetch_add(1, Ordering::Relaxed),
                backoff_ms: 0,
                launched: None,
                starting: false,
                removing: false,
            },
        );
        pending.net = None;
        self.rewrite_hosts();
        Ok(id)
    }

    async fn start(&self, id: &str) -> io::Result<()> {
        self.adopt_pending();
        self.ensure_managed(id)?;
        self.launch(id, None).await
    }

    async fn stop(&self, id: &str, timeout_secs: u64) -> io::Result<()> {
        self.adopt_pending();
        self.ensure_managed(id)?;
        let wait_started = Instant::now();
        let startup_wait = Duration::from_secs(timeout_secs.max(1));
        let cleanup_pending = loop {
            {
                let mut entries = self.lock();
                let entry = entries.get_mut(id).ok_or_else(|| not_found(id))?;
                if entry.removing {
                    return Err(io::Error::new(
                        io::ErrorKind::WouldBlock,
                        "container cleanup is in progress",
                    ));
                }
                entry.stopping = true;
                if !entry.starting {
                    entry.removing = entry.meta.cleanup_pending;
                    break entry.meta.cleanup_pending;
                }
            }
            if wait_started.elapsed() >= startup_wait {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "container is still starting",
                ));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        };
        if !cleanup_pending {
            return self.stop_running(id, timeout_secs).await;
        }
        let rt = self.clone();
        let id = id.to_string();
        tokio::spawn(async move {
            let result = async {
                rt.delete_instance(&id).await?;
                rt.clear_cleanup_pending(&id)
            }
            .await;
            if let Some(entry) = rt.lock().get_mut(&id) {
                entry.removing = false;
            }
            result
        })
        .await
        .map_err(io::Error::other)?
    }

    async fn remove(&self, id: &str, force: bool) -> io::Result<()> {
        self.adopt_pending();
        self.ensure_managed(id)?;
        {
            let mut entries = self.lock();
            let entry = entries.get_mut(id).ok_or_else(|| not_found(id))?;
            if entry.starting || entry.removing {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "container lifecycle operation is in progress",
                ));
            }
            if entry.meta.state == "running" && !force {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("container {id} is running"),
                ));
            }
            entry.removing = true;
            entry.stopping = true;
        }
        let rt = self.clone();
        let id = id.to_string();
        tokio::spawn(async move {
            let result = async {
                rt.stop_running(&id, 0).await?;
                rt.delete_instance(&id).await?;
                rt.net_release(&id).await?;
                rt.cleanup_dir(&id);
                let log = rt.log_path(&id);
                let _ = fs::remove_file(logfile::rotated(&log));
                let _ = fs::remove_file(&log);
                if let Some(cg) = crate::cgroup::native_cgroup_path(&id) {
                    let p = Path::new(CGROUP_ROOT).join(cg);
                    let _ = fs::remove_dir(&p);
                    if let Some(parent) = p.parent() {
                        let _ = fs::remove_dir(parent);
                    }
                }
                Ok(())
            }
            .await;
            if result.is_ok() {
                rt.lock().remove(&id);
                rt.rewrite_hosts();
            } else if let Some(entry) = rt.lock().get_mut(&id) {
                entry.removing = false;
            }
            result
        })
        .await
        .map_err(io::Error::other)?
    }

    async fn net_forget(&self, key: &str, uid: &str) {
        let rt = self.clone();
        let (key, uid) = (key.to_string(), uid.to_string());
        if let Err(e) = tokio::task::spawn_blocking(move || {
            let pending = rt.pod_cleanup_pending(&key, &uid);
            if let Err(e) = pause::release(&rt.inner.root, &key, &uid, pending) {
                eprintln!("krab: shared PID namespace cleanup for {key}: {e}");
            }
            if !pending
                && let Some(n) = &rt.inner.net
                && let Err(e) = n.forget(&key, &uid)
            {
                eprintln!("krab: pod network cleanup for {key}: {e}");
            }
        })
        .await
        {
            eprintln!("krab: pod cleanup task: {e}");
        }
    }

    async fn net_reconcile(&self, assigned: BTreeMap<String, String>) {
        let rt = self.clone();
        if let Err(e) = tokio::task::spawn_blocking(move || {
            rt.gc_pid_namespaces(Some(&assigned));
            if let Some(n) = &rt.inner.net
                && let Err(e) = n.reconcile(&assigned)
            {
                eprintln!("krab: pod network reconciliation: {e}");
            }
        })
        .await
        {
            eprintln!("krab: pod reconciliation task: {e}");
        }
    }

    async fn set_node_sources(&self, ips: Vec<std::net::Ipv4Addr>) -> io::Result<()> {
        let Some(n) = self.inner.net.clone() else {
            return Ok(());
        };
        let set: std::collections::BTreeSet<std::net::Ipv4Addr> = ips.into_iter().collect();
        tokio::task::spawn_blocking(move || n.set_node_sources(set))
            .await
            .map_err(|e| io::Error::other(format!("node sources task: {e}")))?
    }

    async fn pod_dial(
        &self,
        info: &ContainerInfo,
        port: u16,
    ) -> io::Result<Box<dyn crate::Duplex>> {
        let (network, direct_ip) = {
            let entries = self.lock();
            let meta = &entries
                .get(&info.id)
                .filter(|e| !e.removing && e.meta.labels == info.labels)
                .ok_or_else(|| not_found(&info.id))?
                .meta;
            match (&self.inner.net, &meta.host_ip) {
                (Some(n), None) => {
                    let key = pod_key(&meta.labels)?;
                    let uid = meta.labels.get("krab.io/uid").cloned().unwrap_or_default();
                    (Some((n.clone(), key, uid)), String::new())
                }
                (_, Some(ip)) => (None, ip.clone()),
                (None, None) => (None, POD_IP.to_string()),
            }
        };
        if let Some((net, key, uid)) = network {
            let s = net.dial(key, info.id.clone(), uid, port).await?;
            return Ok(Box::new(s));
        }
        if direct_ip.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "container has no pod IP",
            ));
        }
        let s = tokio::net::TcpStream::connect((direct_ip.as_str(), port)).await?;
        Ok(Box::new(s) as Box<dyn crate::Duplex>)
    }

    async fn ensure_network(&self, _name: &str) -> io::Result<()> {
        Ok(())
    }

    async fn remove_network(&self, _name: &str) -> io::Result<()> {
        Ok(())
    }

    async fn connect_network(
        &self,
        container: &str,
        _network: &str,
        aliases: &[String],
    ) -> io::Result<()> {
        self.ensure_managed(container)?;
        {
            let mut g = self.lock();
            if let Some(e) = g.get_mut(container) {
                e.meta.aliases = aliases.to_vec();
                let _ = self.persist(&e.meta);
            }
        }
        self.rewrite_hosts();
        Ok(())
    }

    async fn disconnect_network(&self, container: &str, _network: &str) -> io::Result<()> {
        self.ensure_managed(container).map(|_| ())
    }

    fn local_volume_path(&self, name: &str) -> io::Result<Option<PathBuf>> {
        if !name.starts_with("krab_") || !crate::policy::data_key_ok(name) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid volume name",
            ));
        }
        let path = self.inner.root.join("volumes").join(name);
        ensure_volume(&path)?;
        Ok(Some(path))
    }

    async fn remove_volume(&self, name: &str) -> io::Result<()> {
        if !name.starts_with("krab") || !crate::policy::data_key_ok(name) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("{name} is not managed by krab"),
            ));
        }
        match fs::remove_dir_all(self.inner.root.join("volumes").join(name)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }

    async fn exec_run(&self, id: &str, cmd: &[String]) -> io::Result<(i64, Vec<u8>)> {
        let m = self.ensure_managed(id)?;
        let mut c = self.exec_cmd(&m, cmd, false)?;
        c.kill_on_drop(true);
        let out = c.output().await?;
        let mut buf = out.stdout;
        buf.extend_from_slice(&out.stderr);
        buf.truncate(64 * 1024);
        Ok((exit_code(&out.status), buf))
    }

    async fn exec_stream(&self, id: &str, opts: &ExecOpts) -> io::Result<ExecHandle> {
        let m = self.ensure_managed(id)?;
        let mut c = self.exec_cmd(&m, &opts.cmd, opts.tty)?;
        c.stdin(if opts.stdin {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
        let mut child = c.spawn()?;
        let exec_id = format!(
            "exec-{}-{}",
            std::process::id(),
            self.inner.seq.fetch_add(1, Ordering::Relaxed)
        );
        let (otx, orx) = mpsc::channel::<Bytes>(16);
        let (etx, erx) = mpsc::channel::<Bytes>(16);
        type Sink = Box<dyn tokio::io::AsyncWrite + Unpin + Send>;
        let stdin = child.stdin.take().map(|i| Box::new(i) as Sink);
        if let Some(o) = child.stdout.take() {
            tokio::spawn(pump_chan(o, otx));
        }
        if let Some(e) = child.stderr.take() {
            tokio::spawn(pump_chan(e, etx));
        }
        {
            let mut ex = self.execs();
            if ex.len() > 256 {
                ex.retain(|_, s| s.code.is_none());
            }
            ex.insert(exec_id.clone(), ExecState { code: None });
        }
        let me = self.clone();
        let eid = exec_id.clone();
        tokio::spawn(async move {
            let code = child.wait().await.map(|s| exit_code(&s)).unwrap_or(-1);
            if let Some(s) = me.execs().get_mut(&eid) {
                s.code = Some(code);
            }
        });
        Ok(ExecHandle {
            exec_id,
            stdout: orx,
            stderr: erx,
            stdin,
            hold: None,
        })
    }

    async fn exec_resize(&self, exec_id: &str, _width: u32, _height: u32) -> io::Result<()> {
        if self.execs().contains_key(exec_id) {
            Ok(())
        } else {
            Err(not_found(exec_id))
        }
    }

    async fn shutdown(&self) {
        self.shutdown_all().await
    }

    async fn try_shutdown(&self) -> io::Result<()> {
        self.teardown().await
    }

    async fn exec_exit_code(&self, exec_id: &str) -> io::Result<i64> {
        let mut ex = self.execs();
        match ex.get(exec_id).map(|s| s.code) {
            Some(Some(c)) => {
                ex.remove(exec_id);
                Ok(c)
            }
            Some(None) => Err(io::Error::other("exec is still running")),
            None => Err(not_found(exec_id)),
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn image_gc_retains_lower_layers_of_mounted_overlays() {
        let a = "a".repeat(64);
        let b = "b".repeat(64);
        let foreign = "c".repeat(64);
        let info = format!(
            "1 0 0:1 / /volume rw - overlay overlay ro,lowerdir=/store/layers/{b}:/store/layers/{a}:/other/{foreign}\n\
             2 0 0:2 / /tmp rw - tmpfs tmpfs rw,lowerdir=/store/layers/{foreign}\n"
        );
        let mounts: BTreeSet<_> = mounted_image_layers(&info).collect();
        assert!(mounts.contains(&vec![a.clone(), b]));
        assert!(!mounts.contains(&vec![a]));
        assert!(!mounts.contains(&vec![foreign]));
    }

    use super::*;

    #[test]
    fn pid_namespace_entry_follows_the_current_holder() {
        let mut cfg =
            serde_json::json!({"linux": {"namespaces": [{"type": "pid"}, {"type": "mount"}]}});
        assert!(set_pid_namespace(&mut cfg, Path::new("/proc/7/ns/pid")).unwrap());
        assert_eq!(cfg["linux"]["namespaces"][0]["path"], "/proc/7/ns/pid");
        assert!(!set_pid_namespace(&mut cfg, Path::new("/proc/7/ns/pid")).unwrap());
        assert!(set_pid_namespace(&mut cfg, Path::new("/proc/9/ns/pid")).unwrap());
        assert_eq!(cfg["linux"]["namespaces"][0]["path"], "/proc/9/ns/pid");
        assert_eq!(cfg["linux"]["namespaces"][1]["type"], "mount");
        let mut no_pid = serde_json::json!({"linux": {"namespaces": [{"type": "mount"}]}});
        assert!(set_pid_namespace(&mut no_pid, Path::new("/proc/7/ns/pid")).is_err());
    }

    #[test]
    fn metas_from_before_shared_pid_load_unshared() {
        let m: Meta = serde_json::from_str(
            r#"{"id":"x","image":"i","image_id":"i","labels":{},"created":0,"state":"created",
                "started_at":"","finished_at":"","exit_code":0,"restart_count":0,"tty":false,
                "stdin":false,"pid":0,"restart":"Never","aliases":[],"hostname":"",
                "no_new_privs":false,"layers":[]}"#,
        )
        .unwrap();
        assert_eq!(m.pidns_key, None);
    }

    #[test]
    fn image_gc_can_reclaim_a_volume_after_unmount() {
        let dir = root("image-gc-volume");
        let images = dir.join("images");
        let layer = "a".repeat(64);
        let layer_dir = dir.join("layers").join(&layer);
        fs::create_dir_all(&images).unwrap();
        fs::create_dir_all(&layer_dir).unwrap();
        let record = ImageRecord {
            layers: vec![layer],
            ..Default::default()
        };
        let image = images.join("volume.json");
        fs::write(&image, serde_json::to_vec(&record).unwrap()).unwrap();
        fs::File::open(&image)
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_secs(86_400))
            .unwrap();
        let collect = |mounts| {
            Native::collect_unused_images(&dir, BTreeSet::new(), mounts, || false).unwrap()
        };
        assert_eq!(collect(BTreeSet::from([record.layers])), 0);
        assert!(image.exists() && layer_dir.exists());
        assert_eq!(collect(BTreeSet::new()), 1);
        assert!(!image.exists() && !layer_dir.exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn image_gc_sweeps_abandoned_blob_temp_files() {
        let dir = root("image-gc-blob-temps");
        let blobs = dir.join("blobs");
        fs::create_dir_all(dir.join("images")).unwrap();
        fs::create_dir_all(&blobs).unwrap();
        let hex = "c".repeat(64);
        let foreign = std::process::id() + 1;
        let abandoned = blobs.join(format!("{hex}.tmp{foreign}"));
        let in_flight = blobs.join(format!("{hex}.tmp{}", std::process::id()));
        let recent = blobs.join(format!("{}d.tmp{foreign}", &hex[..63]));
        let bad_stem = blobs.join(format!("{}z.tmp{foreign}", &hex[..63]));
        let future = blobs.join(format!("{}e.tmp{foreign}", &hex[..63]));
        let blob = blobs.join(&hex);
        for p in [&abandoned, &in_flight, &recent, &bad_stem, &future, &blob] {
            fs::write(p, b"x").unwrap();
        }
        for p in [&abandoned, &in_flight, &bad_stem] {
            fs::File::open(p)
                .unwrap()
                .set_modified(UNIX_EPOCH + Duration::from_secs(86_400))
                .unwrap();
        }
        fs::File::open(&future)
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_secs(4_102_444_800))
            .unwrap();
        let removed =
            Native::collect_unused_images(&dir, BTreeSet::new(), BTreeSet::new(), || false)
                .unwrap();
        assert_eq!(removed, 1);
        assert!(!abandoned.exists());
        assert!(in_flight.exists());
        assert!(recent.exists());
        assert!(bad_stem.exists());
        assert!(future.exists());
        assert!(blob.exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn retagged_image_layers_remain_collectable_after_the_last_mount() {
        let dir = root("image-gc-retag");
        let runtime = Native::new(&dir, "/nonexistent/youki").unwrap();
        let old_layer = "a".repeat(64);
        let new_layer = "b".repeat(64);
        let old_dir = dir.join("layers").join(&old_layer);
        let new_dir = dir.join("layers").join(&new_layer);
        fs::create_dir(&old_dir).unwrap();
        fs::create_dir(&new_dir).unwrap();
        let mut record = ImageRecord {
            image: "fixture:latest".into(),
            layers: vec![old_layer.clone()],
            ..Default::default()
        };
        runtime.save_image_record(&record).await.unwrap();
        record.layers = vec![new_layer];
        runtime.save_image_record(&record).await.unwrap();
        assert_eq!(runtime.load_image(&record.image).unwrap(), record);
        let retired = fs::read_dir(dir.join("images"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| {
                path.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("retired-")
            })
            .unwrap();
        fs::File::open(&retired)
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_secs(86_400))
            .unwrap();
        let collect = |mounts| {
            Native::collect_unused_images(&dir, BTreeSet::new(), mounts, || false).unwrap()
        };
        assert_eq!(collect(BTreeSet::from([vec![old_layer]])), 0);
        assert!(old_dir.exists());
        assert_eq!(collect(BTreeSet::new()), 1);
        assert!(!old_dir.exists() && new_dir.exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn queued_image_gc_leaves_the_mount_lock_available() {
        let dir = root("image-gc-queued");
        let runtime = Native::new(&dir, "/nonexistent/youki").unwrap();
        let executor = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        executor.block_on(async {
            let (started, running) = tokio::sync::oneshot::channel();
            let (release, wait) = std::sync::mpsc::channel::<()>();
            let blocker = tokio::task::spawn_blocking(move || {
                let _ = started.send(());
                let _ = wait.recv();
            });
            running.await.unwrap();
            let mut gc = std::pin::pin!(runtime.gc_images(0, 0));
            let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
            assert!(gc.as_mut().poll(&mut cx).is_pending());
            assert!(runtime.inner.image_volume_gc.try_lock().is_ok());
            drop(release);
            blocker.await.unwrap();
            assert_eq!(gc.await.unwrap(), 0);
        });
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn cancelling_running_image_gc_keeps_the_mount_lock_until_cleanup_finishes() {
        let dir = root("image-gc-cancel");
        let runtime = Native::new(&dir, "/nonexistent/youki").unwrap();
        let (started, running) = tokio::sync::oneshot::channel();
        let (release, wait) = std::sync::mpsc::channel::<()>();
        let locked = runtime.clone();
        let blocker = std::thread::spawn(move || {
            let _state = locked.lock();
            let _ = started.send(());
            let _ = wait.recv();
        });
        running.await.unwrap();
        let mut gc = Box::pin(runtime.gc_images(101, 101));
        let entered = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                tokio::select! {
                    result = &mut gc => panic!("image GC finished before reading state: {result:?}"),
                    () = tokio::time::sleep(Duration::from_millis(5)) => {
                        if runtime.inner.image_volume_gc.try_lock().is_err() {
                            break;
                        }
                    }
                }
            }
        }).await;
        assert!(entered.is_ok(), "image GC must acquire the mount lock");
        drop(gc);
        assert!(runtime.inner.image_volume_gc.try_lock().is_err());
        drop(release);
        blocker.join().unwrap();
        let _guard =
            tokio::time::timeout(Duration::from_secs(5), runtime.inner.image_volume_gc.lock())
                .await
                .expect("image GC must release the mount lock after completing");
        fs::remove_dir_all(dir).unwrap();
    }

    fn network_with_reserved_member(dir: &Path, id: &str) -> Arc<net::Net> {
        let net_dir = dir.join("net");
        fs::create_dir(&net_dir).unwrap();
        let state = serde_json::json!({
            "subnet": "10.20.0.0/24",
            "pods": {
                "default/pending": {"ip": "10.20.0.2", "uid": "previous", "members": [id]}
            }
        });
        fs::write(net_dir.join("ipam.json"), state.to_string()).unwrap();
        let cfg = net::NetConfig::new("krab0", "10.20.0.0/24").unwrap();
        Arc::new(
            net::Net::open_with_tools(
                &net_dir,
                cfg,
                "/nonexistent/ip".into(),
                "/nonexistent/nft".into(),
            )
            .unwrap(),
        )
    }

    #[test]
    fn queued_network_attachment_does_not_delay_an_unrelated_restart() {
        let dir = root("image-gc-network");
        let mut runtime = Native::new(&dir, "/nonexistent/youki").unwrap();
        let id = "krab_default_pending_c";
        let net = network_with_reserved_member(&dir, id);
        Arc::get_mut(&mut runtime.inner).unwrap().net = Some(net);
        let unrelated = "krab_default_unrelated_c";
        runtime.lock().insert(
            unrelated.into(),
            Entry {
                meta: Meta {
                    id: unrelated.into(),
                    state: "exited".into(),
                    layers: vec!["a".repeat(64)],
                    ..Default::default()
                },
                stopping: false,
                epoch: 0,
                backoff_ms: 0,
                launched: None,
                starting: false,
                removing: false,
            },
        );
        let spec = ContainerSpec {
            name: id.into(),
            image: "fixture:latest".into(),
            labels: [
                (MANAGED_LABEL.into(), "true".into()),
                ("krab.io/namespace".into(), "default".into()),
                ("krab.io/pod".into(), "pending".into()),
                ("krab.io/uid".into(), "replacement".into()),
            ]
            .into(),
            ..Default::default()
        };
        let executor = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        executor.block_on(async {
            runtime
                .save_image_record(&ImageRecord {
                    image: spec.image.clone(),
                    ..Default::default()
                })
                .await
                .unwrap();
            let (started, running) = tokio::sync::oneshot::channel();
            let (release, wait) = std::sync::mpsc::channel::<()>();
            let blocker = tokio::task::spawn_blocking(move || {
                let _ = started.send(());
                let _ = wait.recv();
            });
            running.await.unwrap();
            let mut create = std::pin::pin!(runtime.create_container(&spec));
            let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
            assert!(create.as_mut().poll(&mut cx).is_pending());
            let mut epoch = 0;
            let restart = tokio::time::timeout(
                Duration::from_secs(2),
                runtime.launch(unrelated, Some(&mut epoch)),
            )
            .await
            .expect("an unrelated restart must reach its mount while networking is queued");
            assert!(restart.is_err(), "the fixture has no rootfs");
            drop(release);
            blocker.await.unwrap();
            let error = create.await.unwrap_err();
            assert!(error.to_string().contains("previous pod still owns"));
        });
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn dropping_pending_attachment_releases_the_member_before_reusing_the_name() {
        let dir = root("image-gc-network-cancel");
        let runtime = Native::new(&dir, "/nonexistent/youki").unwrap();
        let id = "krab_default_pending_c";
        let name_lock = runtime.key_lock(id);
        let attachment = PendingAttachment {
            net: Some((
                network_with_reserved_member(&dir, id),
                tokio::runtime::Handle::current(),
            )),
            id: id.into(),
            creation: Some(Arc::clone(&name_lock).lock_owned().await),
        };
        drop(attachment);
        let _creation = tokio::time::timeout(Duration::from_secs(5), name_lock.lock())
            .await
            .expect("the cleanup must release the name lock");
        let state: serde_json::Value =
            serde_json::from_slice(&fs::read(dir.join("net/ipam.json")).unwrap()).unwrap();
        assert_eq!(
            state["pods"]["default/pending"]["members"],
            serde_json::json!([])
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn cancelling_failed_host_network_creation_keeps_the_name_until_network_cleanup() {
        let dir = root("image-gc-host-network-cancel");
        let mut runtime = Native::new(&dir, "/nonexistent/youki").unwrap();
        let id = "krab_default_pending_c";
        let net = network_with_reserved_member(&dir, id);
        Arc::get_mut(&mut runtime.inner).unwrap().net = Some(net);
        let spec = ContainerSpec {
            name: id.into(),
            image: "fixture:latest".into(),
            host_network: Some("192.0.2.1".into()),
            labels: [(MANAGED_LABEL.into(), "true".into())].into(),
            ..Default::default()
        };
        let executor = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        executor.block_on(async {
            runtime
                .save_image_record(&ImageRecord {
                    image: spec.image.clone(),
                    ..Default::default()
                })
                .await
                .unwrap();
            let (started, running) = tokio::sync::oneshot::channel();
            let (release, wait) = std::sync::mpsc::channel::<()>();
            let blocker = tokio::task::spawn_blocking(move || {
                let _ = started.send(());
                let _ = wait.recv();
            });
            running.await.unwrap();
            let mut create = Box::pin(runtime.create_container(&spec));
            let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
            let waiting_for_cleanup = create.as_mut().poll(&mut cx).is_pending();
            drop(create);
            let name_lock = runtime.key_lock(id);
            let name_reserved = name_lock.try_lock().is_err();
            drop(release);
            blocker.await.unwrap();
            let _creation = tokio::time::timeout(Duration::from_secs(5), name_lock.lock())
                .await
                .expect("network cleanup must release the name lock");

            assert!(
                waiting_for_cleanup,
                "failed creation must queue network cleanup"
            );
            assert!(
                name_reserved,
                "network cleanup must keep the name after cancellation"
            );
            let state: serde_json::Value =
                serde_json::from_slice(&fs::read(dir.join("net/ipam.json")).unwrap()).unwrap();
            assert_eq!(
                state["pods"]["default/pending"]["members"],
                serde_json::json!([])
            );
        });
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn stale_cleanup_precedes_the_image_gc_lock_for_mounting() {
        let dir = root("image-gc-mount-lock");
        let runtime = Native::new(&dir, "/nonexistent/youki").unwrap();
        fs::create_dir(dir.join("layers").join("a".repeat(64).as_str())).unwrap();
        runtime
            .save_image_record(&ImageRecord {
                image: "fixture:latest".into(),
                layers: vec!["a".repeat(64)],
                ..Default::default()
            })
            .await
            .unwrap();
        let gc = runtime.inner.image_volume_gc.lock().await;
        let spec = ContainerSpec {
            name: "krab_default_p_c".into(),
            image: "fixture:latest".into(),
            labels: [(MANAGED_LABEL.into(), "true".into())].into(),
            ..Default::default()
        };
        let stale = runtime.dir(&spec.name).join("upper/old-file");
        fs::create_dir_all(stale.parent().unwrap()).unwrap();
        fs::write(&stale, "old payload").unwrap();
        let mut create = std::pin::pin!(runtime.create_container(&spec));
        assert!(
            tokio::time::timeout(Duration::from_millis(100), create.as_mut())
                .await
                .is_err(),
            "create_container mounted the rootfs while image GC held the lock"
        );
        assert!(
            !stale.exists(),
            "stale container cleanup must finish before waiting for image GC"
        );
        assert!(runtime.key_lock(&spec.name).try_lock().is_err());
        drop(gc);
        let result = tokio::time::timeout(Duration::from_secs(10), create)
            .await
            .expect("create_container must resume once image GC releases the lock");
        let _ = fs::remove_dir_all(dir);
        assert!(
            result.is_err(),
            "the overlay mount must fail without privileges"
        );
    }

    #[test]
    fn rootfs_restart_mount_waits_for_the_image_gc_lock() {
        let dir = root("image-gc-restart-lock");
        let runtime = Native::new(&dir, "/nonexistent/youki").unwrap();
        let id = "krab_default_p_c";
        fs::create_dir(dir.join("layers").join("a".repeat(64).as_str())).unwrap();
        for part in ["rootfs", "upper", "work"] {
            fs::create_dir_all(runtime.dir(id).join(part)).unwrap();
        }
        runtime.lock().insert(
            id.into(),
            Entry {
                meta: Meta {
                    id: id.into(),
                    image: "fixture:latest".into(),
                    layers: vec!["a".repeat(64)],
                    state: "exited".into(),
                    ..Default::default()
                },
                stopping: false,
                epoch: 0,
                backoff_ms: 0,
                launched: None,
                starting: false,
                removing: false,
            },
        );
        let gc = runtime.inner.image_volume_gc.blocking_lock();
        let (polled, progress) = std::sync::mpsc::channel();
        let (result, completed) = std::sync::mpsc::channel();
        let restarter = runtime.clone();
        let restart = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let mut expected_epoch = 0;
            let outcome = rt.block_on(async {
                let mut launch = restarter.launch(id, Some(&mut expected_epoch));
                tokio::select! {
                    biased;
                    outcome = &mut launch => outcome,
                    () = tokio::time::sleep(Duration::from_millis(50)) => {
                        polled.send(()).unwrap();
                        launch.await
                    }
                }
            });
            result.send(outcome).unwrap();
        });
        let progressed = progress.recv_timeout(Duration::from_secs(5)).is_ok();
        let blocked = progressed
            && matches!(
                completed.recv_timeout(Duration::from_millis(100)),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            );
        drop(gc);
        restart.join().unwrap();
        let _ = fs::remove_dir_all(dir);
        assert!(progressed, "restart blocked the async executor");
        assert!(blocked, "restart bypassed the image GC lock");
        assert!(
            completed.recv().unwrap().is_err(),
            "the overlay mount must fail without privileges"
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore]
    async fn cached_image_volume_mounts_read_only_without_execution() {
        use crate::ImageVolumePull;

        let dir = root("image-volume-mount");
        let runtime = Native::new(&dir, "/nonexistent/youki").unwrap();
        let image = "unused.invalid/krab-volume:fixture";
        let target = dir.join("mount");
        fs::create_dir(&target).unwrap();
        let missing = runtime
            .mount_image_volume(image, ImageVolumePull::Never, None, &target)
            .await
            .unwrap_err();
        assert_eq!(missing.kind(), io::ErrorKind::NotFound);
        assert!(!sys::is_mounted(&target));

        let layer = "a".repeat(64);
        let layer_dir = dir.join("layers").join(&layer);
        fs::create_dir(&layer_dir).unwrap();
        fs::write(layer_dir.join("data"), b"fixture").unwrap();
        fs::copy("/bin/true", layer_dir.join("program")).unwrap();
        let record = ImageRecord {
            layers: vec![layer],
            ..Default::default()
        };
        fs::write(
            runtime.image_path(image),
            serde_json::to_vec(&record).unwrap(),
        )
        .unwrap();

        runtime
            .mount_image_volume(image, ImageVolumePull::IfNotPresent, None, &target)
            .await
            .unwrap();
        assert_eq!(fs::read(target.join("data")).unwrap(), b"fixture");
        assert_eq!(
            fs::write(target.join("write"), b"must be read only")
                .unwrap_err()
                .raw_os_error(),
            Some(libc::EROFS),
        );
        assert_eq!(
            std::process::Command::new(target.join("program"))
                .status()
                .unwrap_err()
                .kind(),
            io::ErrorKind::PermissionDenied,
        );
        sys::umount(&target).unwrap();
        runtime
            .mount_image_volume(image, ImageVolumePull::Never, None, &target)
            .await
            .unwrap();
        assert_eq!(fs::read(target.join("data")).unwrap(), b"fixture");
        sys::umount(&target).unwrap();
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn existing_kubelet_containers_leave_restarts_to_the_worker() {
        let mut meta = Meta {
            restart: "OnFailure".into(),
            ..Default::default()
        };
        assert!(meta.restart_after(1));
        assert!(!meta.restart_after(0));
        meta.restart = "Always".into();
        assert!(meta.restart_after(0));
        meta.labels.extend([
            (MANAGED_LABEL.into(), "true".into()),
            ("krab.io/uid".into(), "uid".into()),
            ("krab.io/node".into(), "node".into()),
            ("krab.io/container".into(), "main".into()),
        ]);
        assert!(!meta.restart_after(0));
        assert!(!meta.restart_after(1));
    }

    fn root(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("krab-native-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn ids_and_cgroups() {
        assert!(id_ok("krab_default_web_nginx"));
        assert!(!id_ok("krab_default_web"));
        assert!(!id_ok("other_default_web_nginx"));
        assert!(!id_ok("krab_default_we/b_nginx"));
        assert_eq!(
            crate::cgroup::native_cgroup_path("krab_default_web_nginx").as_deref(),
            Some("krab/default_web/nginx")
        );
    }

    #[tokio::test]
    async fn create_rejects_unsupported_seccomp() {
        let r = root("seccomp");
        let n = Native::new(&r, "/nonexistent/youki").unwrap();
        let mut labels = BTreeMap::new();
        labels.insert(MANAGED_LABEL.to_string(), "true".to_string());
        let base = ContainerSpec {
            name: "krab_default_p_c".into(),
            image: "busybox:1.37".into(),
            labels,
            ..Default::default()
        };
        for t in ["RuntimeDefault", "Localhost"] {
            let mut spec = base.clone();
            spec.seccomp = Some(t.into());
            assert_eq!(
                n.create_container(&spec).await.unwrap_err().kind(),
                io::ErrorKind::InvalidInput,
                "{t}"
            );
        }
        for t in [None, Some("Unconfined".to_string())] {
            let mut spec = base.clone();
            spec.seccomp = t;
            assert_ne!(
                n.create_container(&spec).await.unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
        }
        let _ = fs::remove_dir_all(&r);
    }

    fn profile_file(tag: &str, body: &str) -> PathBuf {
        let p =
            std::env::temp_dir().join(format!("krab-seccomp-{tag}-{}.json", std::process::id()));
        fs::write(&p, body).unwrap();
        p
    }

    #[tokio::test]
    async fn operator_profile_locks_seccomp_modes() {
        let r = root("seccomp-profile");
        let pf = profile_file(
            "ok",
            r#"{"defaultAction":"SCMP_ACT_ERRNO","syscalls":[{"names":["read","write","exit","exit_group"],"action":"SCMP_ACT_ALLOW"}]}"#,
        );
        let n = Native::new_with_profile(&r, "/nonexistent/youki", None, Some(pf.clone())).unwrap();
        let mut labels = BTreeMap::new();
        labels.insert(MANAGED_LABEL.to_string(), "true".to_string());
        let base = ContainerSpec {
            name: "krab_default_p_c".into(),
            image: "busybox:1.37".into(),
            labels,
            ..Default::default()
        };
        for t in [None, Some("RuntimeDefault".to_string())] {
            let mut spec = base.clone();
            spec.seccomp = t;
            assert_ne!(
                n.create_container(&spec).await.unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
        }
        for t in ["Unconfined", "Localhost"] {
            let mut spec = base.clone();
            spec.seccomp = Some(t.into());
            let e = n.create_container(&spec).await.unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::InvalidInput, "{t}");
            assert!(e.to_string().contains("cannot opt out"), "{e}");
        }
        for t in ["DockerDefault", "runtimeDefault", ""] {
            let mut spec = base.clone();
            spec.seccomp = Some(t.into());
            let e = n.create_container(&spec).await.unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::InvalidInput, "{t}");
            assert!(e.to_string().contains("is not supported"), "{e}");
        }
        let _ = fs::remove_dir_all(&r);
        let _ = fs::remove_file(&pf);
    }

    #[tokio::test]
    async fn bad_profile_fails_startup_before_root() {
        let r = root("seccomp-bad");
        let pf = profile_file("bad", r#"{"defaultAction":"SCMP_ACT_ALLOW"}"#);
        let e = match Native::new_with_profile(&r, "/nonexistent/youki", None, Some(pf.clone())) {
            Ok(_) => panic!("default-allow profile accepted"),
            Err(e) => e,
        };
        assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
        assert!(e.to_string().contains("defaultAction"), "{e}");
        assert!(!r.exists());
        let e = match Native::new_with_profile(
            &r,
            "/nonexistent/youki",
            None,
            Some(pf.with_extension("missing")),
        ) {
            Ok(_) => panic!("missing profile accepted"),
            Err(e) => e,
        };
        assert_eq!(e.kind(), io::ErrorKind::NotFound);
        let _ = fs::remove_file(&pf);
    }

    #[tokio::test]
    async fn launch_restores_resize_overrides_from_checkpoint() {
        let r = root("resize-checkpoint");
        let youki = r.join("missing-youki");
        let n = Native::new(&r, &youki).unwrap();
        let id = "krab_default_resize_app";
        let config_path = n.bundle_config(id);
        fs::create_dir_all(config_path.parent().unwrap()).unwrap();
        fs::write(
            &config_path,
            br#"{
                "linux": {"resources": {
                    "cpu": {"shares": 1024, "quota": 50000, "period": 100000},
                    "memory": {"limit": -1, "swap": -1},
                    "pids": {"limit": 256}
                }}
            }"#,
        )
        .unwrap();
        n.persist(&Meta {
            id: id.into(),
            state: "exited".into(),
            cpu_shares_override: Some(2048),
            cpu_quota_override: Some(75000),
            memory_limit_override: Some(crate::MemoryLimit::Bytes(52428800)),
            ..Default::default()
        })
        .unwrap();
        drop(n);

        let n = Native::open(r.clone(), youki, None, r.join("missing-shim"), None).unwrap();
        let meta = n.meta(id).unwrap();
        let err = n.run_launch(&meta, n.starting(id, 0)).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        let config: Value = serde_json::from_slice(&fs::read(config_path).unwrap()).unwrap();
        assert_eq!(
            config["linux"]["resources"],
            serde_json::json!({
                "cpu": {"shares": 2048, "quota": 75000, "period": 100000},
                "memory": {"limit": 52428800, "swap": 52428800},
                "pids": {"limit": 256}
            }),
        );
        fs::remove_dir_all(r).unwrap();
    }

    #[test]
    fn loads_state_and_lists_managed() {
        let r = root("load");
        let n = Native::new(&r, "/nonexistent/youki").unwrap();
        let id = "krab_default_p_c";
        let mut labels = BTreeMap::new();
        labels.insert(MANAGED_LABEL.to_string(), "true".to_string());
        let m = Meta {
            id: id.into(),
            labels,
            state: "exited".into(),
            exit_code: 3,
            restart_count: 2,
            ..Default::default()
        };
        fs::create_dir_all(n.dir(id)).unwrap();
        n.persist(&m).unwrap();
        fs::create_dir_all(n.dir("bogus")).unwrap();
        fs::write(n.dir("bogus").join("meta.json"), br#"{"id":"../x"}"#).unwrap();
        let n = Native::new(&r, "/nonexistent/youki").unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let list = n.list().await.unwrap();
            assert_eq!(list.len(), 1);
            assert!(is_managed(&list[0]));
            assert_eq!(list[0].exit_code, 3);
            assert_eq!(list[0].ip, POD_IP);
            let mut info = ContainerInfo {
                id: id.into(),
                ..Default::default()
            };
            n.inspect(&mut info).await.unwrap();
            assert_eq!(info.restart_count, 2);
            let mut missing = ContainerInfo {
                id: "krab_x_y_z".into(),
                ..Default::default()
            };
            assert_eq!(
                n.inspect(&mut missing).await.unwrap_err().kind(),
                io::ErrorKind::NotFound
            );
            let spec = ContainerSpec {
                name: "krab_default_q_c".into(),
                image: "busybox:1.37".into(),
                labels: list[0].labels.clone(),
                ..Default::default()
            };
            assert_eq!(
                n.create_container(&spec).await.unwrap_err().kind(),
                io::ErrorKind::NotFound
            );
            let foreign = ContainerSpec {
                name: "other".into(),
                ..spec.clone()
            };
            assert_eq!(
                n.create_container(&foreign).await.unwrap_err().kind(),
                io::ErrorKind::PermissionDenied
            );
            assert!(n.remove_volume("../etc").await.is_err());
            n.connect_network(id, "krab", &["db".into()]).await.unwrap();
            assert!(
                fs::read_to_string(n.dir(id).join("hosts"))
                    .unwrap()
                    .contains("\tdb\n")
            );
            let mut w = logfile::LogWriter::open(&n.log_path(id), 1 << 20).unwrap();
            w.write(0, b"one\ntwo\nthree\n").unwrap();
            let mut rx = n
                .logs(
                    &info,
                    &LogOpts {
                        tail: Some(2),
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
            let mut got = Vec::new();
            while let Some(b) = rx.recv().await {
                got.extend_from_slice(&b);
            }
            assert_eq!(got, b"two\nthree\n");
            assert!(n.exec_run(id, &["true".into()]).await.is_err());
        });
        fs::remove_dir_all(&r).unwrap();
    }

    #[tokio::test]
    async fn reloads_legacy_and_uid_based_native_ids_together() {
        let r = root("load-mixed-ids");
        let legacy = "krab_default_p_c";
        let uid_id = format!("krab_uid__{}_c", "a".repeat(64));
        let ids = [legacy, uid_id.as_str()];
        let n = Native::new(&r, "/nonexistent/youki").unwrap();
        for (index, id) in ids.into_iter().enumerate() {
            let m = Meta {
                id: id.into(),
                labels: [(MANAGED_LABEL.into(), "true".into())].into(),
                state: "exited".into(),
                restart_count: index as u64 + 1,
                ..Default::default()
            };
            fs::create_dir_all(n.dir(id)).unwrap();
            n.persist(&m).unwrap();
        }
        drop(n);
        let n = Native::new(&r, "/nonexistent/youki").unwrap();
        let list = n.list().await.unwrap();
        assert_eq!(list.len(), 2);
        for (index, id) in ids.into_iter().enumerate() {
            let info = list.iter().find(|info| info.id == id).unwrap();
            assert!(is_managed(info));
            assert_eq!(info.restart_count, index as u64 + 1);
        }
        fs::remove_dir_all(&r).unwrap();
    }

    fn managed(n: &Native, id: &str, state: &str) {
        let mut labels = BTreeMap::new();
        labels.insert(MANAGED_LABEL.to_string(), "true".to_string());
        n.lock().insert(
            id.into(),
            Entry {
                meta: Meta {
                    id: id.into(),
                    labels,
                    state: state.into(),
                    layers: vec!["a".repeat(64)],
                    no_new_privs: true,
                    ..Default::default()
                },
                stopping: false,
                epoch: n.inner.seq.fetch_add(1, Ordering::Relaxed),
                backoff_ms: 0,
                launched: None,
                starting: false,
                removing: false,
            },
        );
    }

    #[test]
    fn shim_from_a_previous_install_path_is_still_ours() {
        let argv = b"/opt/old/krab\0shim\0--id\0x\0";
        assert!(shim_identity("/opt/new/krab", "/opt/new/krab", "x", b""));
        assert!(shim_identity(
            "/opt/old/krab (deleted)",
            "/opt/new/krab",
            "krab",
            argv
        ));
        assert!(!shim_identity("/bin/sh", "/opt/new/krab", "sh", argv));
        assert!(!shim_identity(
            "/opt/old/krab",
            "/opt/new/krab",
            "krab",
            b"krab\0agent\0"
        ));
    }

    #[test]
    fn exec_separates_user_command() {
        let r = root("exec");
        let n = Native::new(&r, "/nonexistent/youki").unwrap();
        let id = "krab_default_p_c";
        managed(&n, id, "running");
        let m = n.meta(id).unwrap();
        let c = n
            .exec_cmd(&m, &["--root".into(), "/tmp".into()], true)
            .unwrap();
        let args: Vec<String> = c
            .as_std()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            &args[2..],
            [
                "exec",
                "--no-new-privs",
                "--tty",
                id,
                "--",
                "--root",
                "/tmp"
            ]
        );
        fs::remove_dir_all(&r).unwrap();
    }

    #[test]
    fn concurrent_start_does_not_relaunch() {
        let r = root("race");
        let n = Native::new(&r, "/nonexistent/youki").unwrap();
        let id = "krab_default_p_c";
        managed(&n, id, "exited");
        let epoch = n.lock()[id].epoch;
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            n.lock().get_mut(id).unwrap().starting = true;
            n.start(id).await.unwrap();
            n.launch(id, None).await.unwrap();
            assert_eq!(n.lock()[id].epoch, epoch);
            n.lock().get_mut(id).unwrap().starting = false;
            let mut stale_epoch = epoch.wrapping_add(1);
            n.launch(id, Some(&mut stale_epoch)).await.unwrap();
            n.lock().get_mut(id).unwrap().stopping = true;
            let mut expected_epoch = epoch;
            n.launch(id, Some(&mut expected_epoch)).await.unwrap();
            let got = {
                let g = n.lock();
                (g[id].epoch, g[id].meta.restart_count)
            };
            assert_eq!(got, (epoch, 0));
            n.lock().get_mut(id).unwrap().meta.state = "running".into();
            n.start(id).await.unwrap();
            n.launch(id, None).await.unwrap();
            assert_eq!(n.lock()[id].epoch, epoch);
            n.lock().get_mut(id).unwrap().meta.state = "exited".into();
            assert!(n.start(id).await.is_err());
            let e = &n.lock()[id];
            assert_eq!((e.epoch, e.starting), (epoch, false));
        });
        fs::remove_dir_all(&r).unwrap();
    }

    #[tokio::test]
    async fn stop_waits_for_a_pending_start() {
        let r = root("stop-starting");
        let n = Native::new(&r, "/nonexistent/youki").unwrap();
        let id = "krab_default_p_c";
        managed(&n, id, "created");
        n.lock().get_mut(id).unwrap().starting = true;
        let mut stop = std::pin::pin!(n.stop(id, 1));
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(stop.as_mut().poll(&mut cx).is_pending());
        assert!(n.lock()[id].stopping);

        n.lock().get_mut(id).unwrap().starting = false;
        stop.await.unwrap();
        fs::remove_dir_all(&r).unwrap();
    }

    #[tokio::test]
    async fn stale_restart_does_not_run_on_a_reused_id() {
        let r = root("stale-restart");
        let n = Native::new(&r, net::which("true").unwrap()).unwrap();
        let id = "krab_default_p_c";
        managed(&n, id, "exited");
        let mut previous = n.lock()[id].epoch;
        n.remove(id, true).await.unwrap();
        managed(&n, id, "exited");
        let replacement = n.lock()[id].epoch;

        assert_ne!(previous, replacement);
        n.launch(id, Some(&mut previous)).await.unwrap();
        assert_eq!(n.lock()[id].epoch, replacement);
        assert_eq!(n.meta(id).unwrap().restart_count, 0);
        fs::remove_dir_all(&r).unwrap();
    }

    #[test]
    fn removal_keeps_the_container_id_unavailable() {
        let r = root("removing");
        let n = Native::new(&r, net::which("true").unwrap()).unwrap();
        let id = "krab_default_p_c";
        managed(&n, id, "exited");
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            n.lock().get_mut(id).unwrap().removing = true;
            assert_eq!(
                n.start(id).await.unwrap_err().kind(),
                io::ErrorKind::WouldBlock
            );
            assert_eq!(
                n.remove(id, true).await.unwrap_err().kind(),
                io::ErrorKind::WouldBlock
            );
            assert!(n.lock().contains_key(id));
            n.lock().get_mut(id).unwrap().removing = false;
            n.remove(id, true).await.unwrap();
            assert!(!n.lock().contains_key(id));
        });
        fs::remove_dir_all(&r).unwrap();
    }

    #[tokio::test]
    async fn failed_removal_cancels_a_scheduled_restart() {
        let r = root("failed-removal-restart");
        let n = Native::new(&r, net::which("true").unwrap()).unwrap();
        let id = "krab_default_p_c";
        managed(&n, id, "exited");
        let mut expected_epoch = n.lock()[id].epoch;
        let dir = n.dir(id);
        fs::create_dir_all(&dir).unwrap();
        let guard = try_oci_guard(&dir).unwrap();

        let error = n.remove(id, true).await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
        guard.unlock().unwrap();
        drop(guard);

        n.launch(id, Some(&mut expected_epoch)).await.unwrap();
        let meta = n.meta(id).unwrap();
        assert_eq!((meta.state.as_str(), meta.restart_count), ("exited", 0));

        n.remove(id, true).await.unwrap();
        assert!(!n.lock().contains_key(id));
        assert!(!dir.exists());
        fs::remove_dir_all(&r).unwrap();
    }

    #[test]
    fn empty_dir_is_world_writable() {
        let r = root("vol");
        fs::create_dir_all(&r).unwrap();
        let v = r.join("krab_u_e");
        ensure_volume(&v).unwrap();
        assert_eq!(fs::metadata(&v).unwrap().mode() & 0o7777, 0o777);
        fs::set_permissions(&v, fs::Permissions::from_mode(0o700)).unwrap();
        ensure_volume(&v).unwrap();
        assert_eq!(fs::metadata(&v).unwrap().mode() & 0o7777, 0o700);
        fs::write(r.join("file"), b"").unwrap();
        assert!(ensure_volume(&r.join("file")).is_err());
        fs::remove_dir_all(&r).unwrap();
    }

    #[test]
    fn key_locks_are_per_key() {
        let r = root("locks");
        let n = Native::new(&r, "/nonexistent/youki").unwrap();
        let a = n.key_lock("image:a");
        assert!(Arc::ptr_eq(&a, &n.key_lock("image:a")));
        let b = n.key_lock("image:b");
        assert!(!Arc::ptr_eq(&a, &b));
        let _ga = a.try_lock().unwrap();
        assert!(b.try_lock().is_ok());
        assert!(n.key_lock("image:a").try_lock().is_err());
        drop(b);
        n.key_lock("image:c");
        assert!(!n.inner.key_locks.lock().unwrap().contains_key("image:b"));
        fs::remove_dir_all(&r).unwrap();
    }

    #[test]
    fn install_layer_budget_deadline_and_blob_cleanup() {
        let r = root("install");
        fs::create_dir_all(&r).unwrap();
        let mut b = tar::Builder::new(Vec::new());
        let mut h = tar::Header::new_gnu();
        h.set_path("f").unwrap();
        h.set_size(3);
        h.set_mode(0o644);
        h.set_cksum();
        b.append(&h, &b"abc"[..]).unwrap();
        let data = b.into_inner().unwrap();
        let blob = r.join("blob");
        fs::write(&blob, &data).unwrap();
        let late = Instant::now() - Duration::from_secs(1);
        let err =
            install_layer(&blob, &r.join("l0"), layer::Limits::default(), &[], late).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(blob.exists() && !r.join("l0").exists());
        let small = layer::Limits {
            max_bytes: 2,
            max_entries: 10,
        };
        let until = Instant::now() + Duration::from_secs(60);
        assert!(install_layer(&blob, &r.join("l0"), small, &[], until).is_err());
        assert!(blob.exists());
        let left =
            install_layer(&blob, &r.join("l1"), layer::Limits::default(), &[], until).unwrap();
        assert_eq!(fs::read(r.join("l1/f")).unwrap(), b"abc");
        assert!(!blob.exists());
        assert_eq!(
            (left.max_bytes, left.max_entries),
            (
                layer::Limits::default().max_bytes - 3,
                layer::Limits::default().max_entries - 1
            )
        );
        fs::remove_dir_all(&r).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn running_containers_are_adopted_after_restart() {
        let r = root("adopt");
        let n = Native::new(&r, "/nonexistent/youki").unwrap();
        let mut labels = BTreeMap::new();
        labels.insert(MANAGED_LABEL.to_string(), "true".to_string());
        let mk = |id: &str| {
            let m = Meta {
                id: id.into(),
                labels: labels.clone(),
                state: "running".into(),
                restart_count: 4,
                pid: 42,
                ..Default::default()
            };
            fs::create_dir_all(n.dir(id)).unwrap();
            n.persist(&m).unwrap();
        };
        let (live, done, lost) = ("krab_d_p_live", "krab_d_p_done", "krab_d_p_lost");
        for id in [live, done, lost] {
            mk(id);
        }
        let sleep = net::which("sleep").unwrap();
        let mut shim = std::process::Command::new(&sleep)
            .arg("30")
            .spawn()
            .unwrap();
        let sp = shim.id() as i32;
        let start = shim::proc_starttime(sp).unwrap();
        fs::write(n.dir(live).join("shim.pid"), format!("{sp} {start}")).unwrap();
        fs::write(n.dir(lost).join("shim.pid"), format!("{sp} {}", start + 1)).unwrap();
        fs::write(
            n.dir(done).join("exit"),
            br#"{"code":3,"finished_at":"2026-11-30T00:00:00Z"}"#,
        )
        .unwrap();
        drop(n);
        let n = Native::open(
            fs::canonicalize(&r).unwrap(),
            "/nonexistent/youki".into(),
            None,
            fs::canonicalize(&sleep).unwrap(),
            None,
        )
        .unwrap();
        assert_eq!(n.shim_alive(&n.dir(live)), Some(sp));
        let other = Native::new(r.join("other"), "/nonexistent/youki").unwrap();
        assert_eq!(other.shim_alive(&n.dir(live)), None);
        let get = |n: &Native, id: &str| n.meta(id).unwrap();
        assert_eq!(get(&n, live).state, "running");
        assert_eq!(get(&n, live).restart_count, 4);
        assert_eq!(get(&n, live).pid, 42);
        assert_eq!(
            (get(&n, done).state.as_str(), get(&n, done).exit_code),
            ("exited", 3)
        );
        assert_eq!(
            (get(&n, lost).state.as_str(), get(&n, lost).exit_code),
            ("exited", 137)
        );
        assert!(get(&n, lost).cleanup_pending);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            n.list().await.unwrap();
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert_eq!(get(&n, live).state, "running");
            n.lock().get_mut(live).unwrap().stopping = true;
            fs::write(
                n.dir(live).join("exit"),
                br#"{"code":5,"finished_at":"2026-11-30T00:00:01Z"}"#,
            )
            .unwrap();
            shim.kill().unwrap();
            shim.wait().unwrap();
            assert!(n.wait_not_running(live, Duration::from_secs(5)).await);
            let m = get(&n, live);
            assert_eq!(
                (m.exit_code, m.restart_count, m.finished_at.as_str()),
                (5, 4, "2026-11-30T00:00:01Z")
            );
        });
        fs::remove_dir_all(&r).unwrap();
    }

    #[tokio::test]
    async fn teardown_forces_deletion_after_status_wait_but_respects_the_oci_guard() {
        let r = root("teardown-oci");
        fs::create_dir_all(&r).unwrap();
        let youki = r.join("youki-fixture");
        fs::write(
            &youki,
            r#"#!/bin/sh
if [ "$3" = delete ]; then
    touch "${0%/*}/deleted-$5"
fi
"#,
        )
        .unwrap();
        fs::set_permissions(&youki, fs::Permissions::from_mode(0o700)).unwrap();
        let n = Native::new(&r, &youki).unwrap();
        let (running, pending) = ("krab_default_p_running", "krab_default_p_pending");
        managed(&n, running, "created");
        managed(&n, pending, "exited");
        n.lock().get_mut(running).unwrap().starting = true;
        n.lock().get_mut(pending).unwrap().meta.cleanup_pending = true;
        fs::create_dir_all(n.dir(running)).unwrap();
        fs::create_dir_all(n.dir(pending)).unwrap();
        let lock = fs::File::create(n.dir(pending).join(shim::OCI_LOCK)).unwrap();
        lock.lock().unwrap();

        let launch = n.clone();
        let finish = tokio::spawn(async move {
            while !launch.lock()[running].stopping {
                tokio::task::yield_now().await;
            }
            let mut entries = launch.lock();
            let entry = entries.get_mut(running).unwrap();
            entry.meta.state = "running".into();
            entry.starting = false;
        });
        let error = n.try_shutdown().await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
        finish.await.unwrap();

        assert!(r.join(format!("deleted-{running}")).exists());
        assert!(!r.join(format!("deleted-{pending}")).exists());
        assert!(n.meta(pending).unwrap().cleanup_pending);
        drop(lock);
        fs::remove_dir_all(r).unwrap();
    }

    #[tokio::test]
    async fn teardown_deletes_oci_state_left_by_an_exited_container() {
        let r = root("teardown-exited-oci");
        let oci_only = "krab_default_p_init";
        let already_clean = "krab_default_p_clean";
        let oci_dir = r.join("youki").join(oci_only);
        fs::create_dir_all(&oci_dir).unwrap();
        fs::write(oci_dir.join("state.json"), r#"{"status":"stopped"}"#).unwrap();
        let youki = r.join("youki-fixture");
        fs::write(
            &youki,
            r#"#!/bin/sh
set -eu
[ "$3" = delete ] && [ "$4" = --force ]
rm "$2/$5/state.json"
"#,
        )
        .unwrap();
        fs::set_permissions(&youki, fs::Permissions::from_mode(0o700)).unwrap();
        let n = Native::new(&r, &youki).unwrap();
        managed(&n, oci_only, "exited");
        managed(&n, already_clean, "exited");

        n.try_shutdown().await.unwrap();
        assert!(!oci_dir.join("state.json").exists());
        n.try_shutdown().await.unwrap();
        fs::remove_dir_all(&r).unwrap();
    }

    #[tokio::test]
    async fn losing_a_running_shim_keeps_cleanup_pending_across_restarts() {
        let r = root("lost-running-shim");
        let open = |youki| Native::new(&r, net::which(youki).unwrap()).unwrap();
        let id = "krab_default_p_c";
        let n = open("false");
        managed(&n, id, "running");
        let mut meta = n.meta(id).unwrap();
        meta.pid = 42;
        meta.labels
            .insert("krab.io/namespace".into(), "default".into());
        meta.labels.insert("krab.io/pod".into(), "p".into());
        meta.labels.insert("krab.io/uid".into(), "original".into());
        fs::create_dir_all(n.dir(id)).unwrap();
        n.persist(&meta).unwrap();
        let guard = fs::File::create(n.dir(id).join(shim::OCI_LOCK)).unwrap();
        guard.lock().unwrap();
        drop(n);

        let n = open("true");
        let m = n.meta(id).unwrap();
        assert_eq!((m.state.as_str(), m.exit_code, m.pid), ("exited", 137, 0));
        assert!(n.pod_cleanup_pending("default/p", "original"));
        assert_eq!(
            n.stop(id, 0).await.unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        assert_eq!(
            n.remove(id, false).await.unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        assert!(n.dir(id).join("meta.json").exists());
        drop(n);

        let n = open("true");
        assert!(n.meta(id).unwrap().cleanup_pending);
        assert!(n.pod_cleanup_pending("default/p", "original"));
        guard.unlock().unwrap();
        drop(guard);
        n.stop(id, 0).await.unwrap();
        assert!(!n.pod_cleanup_pending("default/p", "original"));
        assert!(!open("false").meta(id).unwrap().cleanup_pending);
        fs::remove_dir_all(&r).unwrap();
    }

    #[cfg(target_os = "linux")]
    const DELETE_TEST_ID: &str = "krab_default_p_c";

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn prelaunch_delete_child() {
        let Some(root) = std::env::var_os("KRAB_TEST_DELETE_ROOT").map(PathBuf::from) else {
            return;
        };
        let n = Native::new(&root, root.join("youki-fixture")).unwrap();
        let meta = n.meta(DELETE_TEST_ID).unwrap();
        let epoch = n.lock()[DELETE_TEST_ID].epoch;
        n.run_launch(&meta, n.starting(DELETE_TEST_ID, epoch))
            .await
            .unwrap();
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn prelaunch_delete_survives_agent_loss_and_blocks_retry() {
        let r = root("prelaunch-delete");
        let youki = r.join("youki-fixture");
        let n = Native::new(&r, &youki).unwrap();
        let id = DELETE_TEST_ID;
        managed(&n, id, "created");
        fs::create_dir_all(n.dir(id)).unwrap();
        n.persist(&n.meta(id).unwrap()).unwrap();
        fs::write(
            &youki,
            r#"#!/bin/sh
set -eu
[ "$3" = delete ]
base=${0%/*}
echo delete >> "$base/calls"
mkdir "$base/deleting" 2>/dev/null || exit 0
for i in $(seq 200); do
    [ -f "$base/release" ] && exit 0
    sleep 0.05
done
exit 1
"#,
        )
        .unwrap();
        fs::set_permissions(&youki, fs::Permissions::from_mode(0o700)).unwrap();
        let mut agent = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "native::tests::prelaunch_delete_child"])
            .env("KRAB_TEST_DELETE_ROOT", &r)
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while !r.join("deleting").exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        agent.kill().await.unwrap();
        drop(n);

        let n = Native::new(&r, &youki).unwrap();
        let dir = n.dir(id);
        assert_eq!(shim::active_oci(&dir).unwrap().as_deref(), Some("delete"));
        assert_eq!(
            n.remove(id, false).await.unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        let meta = n.meta(id).unwrap();
        let epoch = n.lock()[id].epoch;
        assert_eq!(
            n.run_launch(&meta, n.starting(id, epoch))
                .await
                .unwrap_err()
                .kind(),
            io::ErrorKind::WouldBlock
        );
        assert_eq!(fs::read_to_string(r.join("calls")).unwrap(), "delete\n");
        assert!(!dir.join(LAUNCH_MARKER).exists());

        fs::write(r.join("release"), "").unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while shim::active_oci(&dir).unwrap().is_some() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        n.remove(id, false).await.unwrap();
        assert_eq!(
            fs::read_to_string(r.join("calls")).unwrap(),
            "delete\ndelete\n"
        );
        assert!(!dir.exists());
        fs::remove_dir_all(&r).unwrap();
    }

    #[tokio::test]
    async fn interrupted_launch_waits_for_publication_and_keeps_failed_cleanup() {
        let r = root("interrupted-launch");
        let open = |youki| Native::new(&r, net::which(youki).unwrap()).unwrap();
        let n = open("false");
        let id = "krab_default_p_c";
        managed(&n, id, "created");
        let mut meta = n.meta(id).unwrap();
        meta.labels
            .insert("krab.io/namespace".into(), "default".into());
        meta.labels.insert("krab.io/pod".into(), "p".into());
        meta.labels.insert("krab.io/uid".into(), "original".into());
        let d = n.dir(id);
        fs::create_dir_all(&d).unwrap();
        n.persist(&meta).unwrap();
        let guard = launch_guard(&d).unwrap();
        drop(n);

        let n = open("false");
        n.list().await.unwrap();
        assert!(n.pod_cleanup_pending("default/p", "original"));
        assert_eq!(
            n.remove(id, true).await.unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), wait_shim_publication(&d))
                .await
                .unwrap()
                .unwrap_err()
                .kind(),
            io::ErrorKind::TimedOut
        );
        assert!(n.lock()[id].starting);
        assert_eq!(n.meta(id).unwrap().state, "created");
        assert!(d.join(LAUNCH_MARKER).exists());
        fs::write(d.join("init.pid"), "42").unwrap();
        drop(guard);
        tokio::time::timeout(Duration::from_secs(5), async {
            while n.lock()[id].starting {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let meta = n.meta(id).unwrap();
        assert_eq!(
            (meta.state.as_str(), meta.exit_code, meta.pid),
            ("exited", 137, 0)
        );
        assert!(meta.cleanup_pending);
        assert!(n.pod_cleanup_pending("default/p", "original"));
        assert!(!d.join(LAUNCH_MARKER).exists());
        drop(n);

        let n = open("true");
        assert!(n.meta(id).unwrap().cleanup_pending);
        n.stop(id, 0).await.unwrap();
        assert!(!n.pod_cleanup_pending("default/p", "original"));
        fs::remove_dir_all(r).unwrap();
    }

    #[tokio::test]
    async fn interrupted_launch_retries_a_marker_open_error() {
        let r = root("interrupted-launch-marker-error");
        let open = || Native::new(&r, net::which("true").unwrap()).unwrap();
        let id = "krab_default_p_c";
        let n = open();
        managed(&n, id, "created");
        let d = n.dir(id);
        fs::create_dir_all(&d).unwrap();
        n.persist(&n.meta(id).unwrap()).unwrap();
        let marker = d.join(LAUNCH_MARKER);
        fs::create_dir(&marker).unwrap();
        drop(n);

        let n = open();
        n.list().await.unwrap();
        tokio::task::yield_now().await;
        assert_eq!(
            n.remove(id, true).await.unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        fs::remove_dir(&marker).unwrap();
        drop(launch_guard(&d).unwrap());
        tokio::time::timeout(Duration::from_secs(5), async {
            while n.lock()[id].starting {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(n.meta(id).unwrap().state, "exited");
        assert!(!marker.exists());
        n.remove(id, true).await.unwrap();
        fs::remove_dir_all(r).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn interrupted_launch_adopts_a_live_shim() {
        let r = root("adopt-interrupted-launch");
        let sleep = fs::canonicalize(net::which("sleep").unwrap()).unwrap();
        let n = Native::open(
            r.clone(),
            net::which("false").unwrap(),
            None,
            sleep.clone(),
            None,
        )
        .unwrap();
        let id = "krab_default_p_c";
        managed(&n, id, "created");
        let d = n.dir(id);
        fs::create_dir_all(&d).unwrap();
        n.persist(&n.meta(id).unwrap()).unwrap();
        let guard = launch_guard(&d).unwrap();

        let mut shim = Command::new(&sleep)
            .arg("30")
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let pid = shim.id().unwrap() as i32;
        let start = shim::proc_starttime(pid).unwrap();
        fs::write(d.join("shim.pid"), format!("{pid} {start}")).unwrap();
        drop(n);

        let n = Native::open(r.clone(), net::which("false").unwrap(), None, sleep, None).unwrap();
        n.list().await.unwrap();
        assert!(n.lock()[id].starting);
        fs::write(d.join("pid"), "42").unwrap();
        drop(guard);
        tokio::time::timeout(Duration::from_secs(5), async {
            while n.lock()[id].starting {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let meta = n.meta(id).unwrap();
        assert_eq!((meta.state.as_str(), meta.pid), ("running", 42));
        assert!(!d.join(LAUNCH_MARKER).exists());
        fs::write(
            d.join("exit"),
            br#"{"code":0,"finished_at":"2026-12-11T00:00:01Z"}"#,
        )
        .unwrap();
        shim.kill().await.unwrap();
        assert!(n.wait_not_running(id, Duration::from_secs(5)).await);
        assert!(!n.meta(id).unwrap().cleanup_pending);
        fs::remove_dir_all(r).unwrap();
    }

    #[tokio::test]
    async fn failed_recovery_retries_an_automatic_launch() {
        let r = root("automatic-launch-recovery");
        let n = Native::new(&r, net::which("true").unwrap()).unwrap();
        let id = "krab_default_p_c";
        managed(&n, id, "exited");
        let epoch = {
            let mut entries = n.lock();
            let entry = entries.get_mut(id).unwrap();
            entry.starting = true;
            entry.backoff_ms = 100;
            entry.epoch
        };
        let dir = n.dir(id);
        fs::create_dir_all(&dir).unwrap();
        let publication = launch_guard(&dir).unwrap();
        let mut starting = n.starting(id, epoch);
        starting.automatic = true;
        n.finish_or_recover_launch(starting, false).await.unwrap();
        assert!(n.lock()[id].starting);
        assert_eq!(n.lock()[id].backoff_ms, 100);

        publication.unlock().unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while n.lock()[id].backoff_ms < 400 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        n.stop(id, 1).await.unwrap();
        let entry = &n.lock()[id];
        assert!(!entry.starting);
        assert_eq!(entry.epoch, epoch);
        assert_eq!(entry.meta.exit_code, -1);
        assert!(!dir.join(LAUNCH_MARKER).exists());
        fs::remove_dir_all(&r).unwrap();
    }

    #[tokio::test]
    async fn watch_retries_failed_restart_until_stopped() {
        let r = root("watch-restart-failure");
        let n = Native::new(&r, net::which("true").unwrap()).unwrap();
        let id = "krab_default_p_c";
        managed(&n, id, "running");
        let dir = n.dir(id);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("exit"),
            br#"{"code":1,"finished_at":"2026-12-11T00:00:01Z"}"#,
        )
        .unwrap();
        let epoch = n.lock()[id].epoch;
        let watch = tokio::spawn(n.clone().watch(id.into(), epoch, 0));
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                assert!(!watch.is_finished(), "watch stopped after a failed launch");
                if n.lock()[id].backoff_ms >= 400 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();

        n.stop(id, 1).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), watch)
            .await
            .unwrap()
            .unwrap();
        let entry = &n.lock()[id];
        assert_eq!(entry.epoch, epoch);
        assert_eq!(entry.meta.state, "exited");
        assert_eq!(entry.meta.restart_count, 0);
        fs::remove_dir_all(&r).unwrap();
    }

    #[tokio::test]
    async fn watch_keeps_cleanup_pending_when_running_shim_leaves_no_exit() {
        let r = root("watch-lost-shim");
        let n = Native::new(&r, net::which("false").unwrap()).unwrap();
        let id = "krab_default_p_c";
        managed(&n, id, "running");
        fs::create_dir_all(n.dir(id)).unwrap();
        n.persist(&n.meta(id).unwrap()).unwrap();
        let mut shim = Command::new(net::which("sleep").unwrap())
            .arg("30")
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let pid = shim.id().unwrap() as i32;
        let epoch = n.lock()[id].epoch;
        let watch = tokio::spawn(n.clone().watch(id.into(), epoch, pid));
        shim.kill().await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), watch)
            .await
            .unwrap()
            .unwrap();
        assert!(n.meta(id).unwrap().cleanup_pending);
        let reopened = Native::new(&r, net::which("false").unwrap()).unwrap();
        assert!(reopened.meta(id).unwrap().cleanup_pending);
        fs::remove_dir_all(&r).unwrap();
    }

    #[test]
    fn launch_without_pid_or_exit_fails() {
        let r = root("nostart");
        let n = Native::open(
            {
                fs::create_dir_all(&r).unwrap();
                fs::canonicalize(&r).unwrap()
            },
            net::which("true").unwrap(),
            None,
            net::which("true").unwrap(),
            None,
        )
        .unwrap();
        let id = "krab_default_p_c";
        managed(&n, id, "exited");
        fs::create_dir_all(n.dir(id)).unwrap();
        let meta = n.meta(id).unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let epoch = n.lock()[id].epoch;
        let err = rt
            .block_on(n.run_launch(&meta, n.starting(id, epoch)))
            .unwrap_err();
        assert!(err.to_string().contains("failed to start"), "{err}");
        let m = n.meta(id).unwrap();
        assert_eq!((m.state.as_str(), m.exit_code), ("exited", -1));
        fs::remove_dir_all(&r).unwrap();
    }

    #[tokio::test]
    async fn launch_with_pid_but_without_a_shim_records_exit() {
        use std::os::unix::fs::PermissionsExt;

        let r = root("lost-shim");
        fs::create_dir_all(&r).unwrap();
        let r = fs::canonicalize(r).unwrap();
        let shim = r.join("shim");
        fs::write(
            &shim,
            "#!/bin/sh\nwhile [ \"$1\" != --dir ]; do shift; done\nprintf '42\\n' > \"$2/pid\"\n",
        )
        .unwrap();
        fs::set_permissions(&shim, fs::Permissions::from_mode(0o700)).unwrap();
        let delete_log = r.join("delete");
        let youki = r.join("youki-fake");
        fs::write(
            &youki,
            "#!/bin/sh\n[ \"$3\" = delete ] && printf '%s\\n' \"$5\" >> \"${0%/*}/delete\"\n",
        )
        .unwrap();
        fs::set_permissions(&youki, fs::Permissions::from_mode(0o700)).unwrap();
        let n = Native::open(r.clone(), youki, None, shim, None).unwrap();
        let id = "krab_default_p_c";
        managed(&n, id, "created");
        fs::create_dir_all(n.dir(id)).unwrap();
        let epoch = n.lock()[id].epoch;
        n.run_launch(&n.meta(id).unwrap(), n.starting(id, epoch))
            .await
            .unwrap();

        let m = n.meta(id).unwrap();
        assert_eq!((m.state.as_str(), m.exit_code, m.pid), ("exited", 137, 0));
        let persisted: Meta =
            serde_json::from_slice(&fs::read(n.dir(id).join("meta.json")).unwrap()).unwrap();
        assert_eq!(
            (persisted.state.as_str(), persisted.exit_code),
            ("exited", 137)
        );
        assert_eq!(
            fs::read_to_string(delete_log).unwrap(),
            format!("{id}\n{id}\n")
        );
        fs::remove_dir_all(&r).unwrap();
    }

    #[tokio::test]
    async fn failed_oci_start_keeps_cleanup_evidence_when_checkpoint_write_fails() {
        let r = root("oci-start-failure");
        fs::create_dir_all(&r).unwrap();
        let r = fs::canonicalize(r).unwrap();
        let shim = r.join("shim");
        fs::write(
            &shim,
            r#"#!/bin/sh
while [ "$1" != --dir ]; do shift; done
mkdir "$2/meta.tmp"
printf '%s\n' '{"code":1,"finished_at":"2026-12-11T00:00:01Z","cleanup_pending":true}' > "$2/exit"
"#,
        )
        .unwrap();
        fs::set_permissions(&shim, fs::Permissions::from_mode(0o700)).unwrap();
        let youki = r.join("youki-fake");
        fs::write(
            &youki,
            r#"#!/bin/sh
test "$3" = delete && test -f "${0%/*}/allow-delete"
"#,
        )
        .unwrap();
        fs::set_permissions(&youki, fs::Permissions::from_mode(0o700)).unwrap();
        let open = || Native::open(r.clone(), youki.clone(), None, shim.clone(), None).unwrap();
        let n = open();
        let id = "krab_default_p_c";
        managed(&n, id, "created");
        fs::create_dir_all(n.dir(id)).unwrap();
        n.persist(&n.meta(id).unwrap()).unwrap();
        let meta = n.meta(id).unwrap();
        let epoch = n.lock()[id].epoch;
        let error = n
            .run_launch(&meta, n.starting(id, epoch))
            .await
            .unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EISDIR));
        let checkpoint = n.dir(id).join("meta.json");
        let persisted: Meta = serde_json::from_slice(&fs::read(&checkpoint).unwrap()).unwrap();
        assert_eq!(persisted.state, "created");
        assert!(!persisted.cleanup_pending);
        drop(n);

        let n = open();
        let m = n.meta(id).unwrap();
        assert_eq!((m.state.as_str(), m.exit_code), ("exited", 1));
        assert!(m.cleanup_pending);
        assert!(n.stop(id, 0).await.is_err());
        assert!(n.dir(id).join("exit").exists());
        fs::remove_dir(n.dir(id).join("meta.tmp")).unwrap();
        fs::write(r.join("allow-delete"), "").unwrap();
        n.stop(id, 0).await.unwrap();
        assert!(!open().meta(id).unwrap().cleanup_pending);
        fs::remove_dir_all(r).unwrap();
    }

    #[tokio::test]
    async fn startup_cleanup_failure_survives_reopen_and_allows_retry() {
        use std::os::unix::fs::PermissionsExt;

        for recover_with_stop in [true, false] {
            let r = root("startup-cleanup-failure");
            fs::create_dir_all(&r).unwrap();
            let r = fs::canonicalize(r).unwrap();
            let mut child = Command::new(net::which("sleep").unwrap())
                .arg("120")
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            fs::write(r.join("fixture-pid"), child.id().unwrap().to_string()).unwrap();
            let shim = r.join("shim");
            fs::write(
                &shim,
                r#"#!/bin/sh
while [ "$1" != --dir ]; do shift; done
cat "${0%/*}/fixture-pid" > "$2/pid"
touch "${0%/*}/instance-live"
"#,
            )
            .unwrap();
            fs::set_permissions(&shim, fs::Permissions::from_mode(0o700)).unwrap();
            let youki = r.join("youki-fake");
            fs::write(
                &youki,
                r#"#!/bin/sh
base=${0%/*}
printf '%s\n' "$3" >> "$base/calls"
[ "$3" = delete ] || exit 32
[ -f "$base/instance-live" ] || exit 0
if [ -f "$base/hold-delete" ]; then
    touch "$base/delete-started"
    while [ -f "$base/hold-delete" ]; do sleep 0.02; done
fi
if [ -f "$base/reject-delete" ]; then
    echo "fixture cleanup blocked" >&2
    exit 31
fi
/bin/kill -TERM "$(cat "$base/fixture-pid")" && rm "$base/instance-live"
"#,
            )
            .unwrap();
            fs::set_permissions(&youki, fs::Permissions::from_mode(0o700)).unwrap();
            fs::write(r.join("reject-delete"), "").unwrap();

            let open = || Native::open(r.clone(), youki.clone(), None, shim.clone(), None).unwrap();
            let id = "krab_default_p_c";
            let n = open();
            managed(&n, id, "created");
            {
                let mut entries = n.lock();
                let labels = &mut entries.get_mut(id).unwrap().meta.labels;
                labels.insert("krab.io/namespace".into(), "default".into());
                labels.insert("krab.io/pod".into(), "p".into());
                labels.insert("krab.io/uid".into(), "original".into());
            }
            fs::create_dir_all(n.dir(id)).unwrap();
            n.persist(&n.meta(id).unwrap()).unwrap();
            let checkpoint = n.dir(id).join("meta.json");
            assert!(
                !fs::read_to_string(&checkpoint)
                    .unwrap()
                    .contains("cleanup_pending")
            );
            drop(n);
            let n = open();
            let meta = n.meta(id).unwrap();
            assert!(!meta.cleanup_pending);
            let epoch = n.lock()[id].epoch;
            let error = n
                .run_launch(&meta, n.starting(id, epoch))
                .await
                .unwrap_err();
            assert!(error.to_string().contains("fixture cleanup blocked"));
            drop(n);

            let n = open();
            let m = n.meta(id).unwrap();
            assert_eq!((m.state.as_str(), m.exit_code, m.pid), ("exited", 137, 0));
            assert!(m.cleanup_pending);
            assert!(n.pod_cleanup_pending("default/p", "original"));
            assert!(!n.pod_cleanup_pending("default/p", "replacement"));
            let hold_delete = r.join("hold-delete");
            fs::write(&hold_delete, "").unwrap();
            let first_start = {
                let n = n.clone();
                tokio::spawn(async move { n.start(id).await })
            };
            tokio::time::timeout(Duration::from_secs(5), async {
                while !r.join("delete-started").exists() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            let duplicate = n.start(id).await;
            fs::remove_file(hold_delete).unwrap();
            let first_error = first_start.await.unwrap().unwrap_err();
            duplicate.unwrap();
            assert!(first_error.to_string().contains("fixture cleanup blocked"));
            assert!(!n.lock()[id].stopping);
            assert!(
                n.stop(id, 0)
                    .await
                    .unwrap_err()
                    .to_string()
                    .contains("fixture cleanup blocked")
            );
            assert!(
                n.remove(id, false)
                    .await
                    .unwrap_err()
                    .to_string()
                    .contains("fixture cleanup blocked")
            );
            assert!(checkpoint.exists());
            assert!(n.dir(id).join("pid").exists());
            assert!(n.meta(id).unwrap().cleanup_pending);
            assert!(child.try_wait().unwrap().is_none());
            assert_eq!(
                fs::read_to_string(r.join("calls")).unwrap(),
                "delete\ndelete\ndelete\ndelete\ndelete\n"
            );

            fs::remove_file(r.join("reject-delete")).unwrap();
            if recover_with_stop {
                n.stop(id, 0).await.unwrap();
                assert!(checkpoint.exists());
                assert!(!open().meta(id).unwrap().cleanup_pending);
                assert!(!n.pod_cleanup_pending("default/p", "original"));
            }
            n.remove(id, false).await.unwrap();
            tokio::time::timeout(Duration::from_secs(5), child.wait())
                .await
                .unwrap()
                .unwrap();
            assert!(!r.join("instance-live").exists());
            assert!(!n.dir(id).exists());
            assert_eq!(n.meta(id).unwrap_err().kind(), io::ErrorKind::NotFound);
            fs::remove_dir_all(&r).unwrap();
        }
    }

    #[tokio::test]
    async fn reconcile_releases_the_retired_pid_namespace_after_removal() {
        let r = root("retired-pidns");
        let youki = net::which("true").unwrap();
        let open = || Native::open(r.clone(), youki.clone(), None, "krab".into(), None).unwrap();
        let n = open();
        let id = "krab_default_p_c";
        managed(&n, id, "exited");
        {
            let mut entries = n.lock();
            let meta = &mut entries.get_mut(id).unwrap().meta;
            meta.labels
                .insert("krab.io/namespace".into(), "default".into());
            meta.labels.insert("krab.io/pod".into(), "p".into());
            meta.labels.insert("krab.io/uid".into(), "original".into());
            meta.host_ip = Some("192.0.2.1".into());
            meta.cleanup_pending = true;
            meta.pidns_key = Some("default/p".into());
        }
        fs::create_dir_all(n.dir(id)).unwrap();
        n.persist(&n.meta(id).unwrap()).unwrap();

        let holder = pause::holder_dir(&n.inner.root, "default/p");
        fs::create_dir_all(&holder).unwrap();
        fs::write(holder.join("uid"), "original\n").unwrap();
        n.net_forget("default/p", "original").await;
        drop(n);

        let n = open();
        let assigned = BTreeMap::from([("default/p".into(), "original".into())]);
        n.net_reconcile(assigned.clone()).await;
        assert!(holder.exists());
        assert_eq!(
            pause::ensure(&n.inner.root, "default/p", "replacement")
                .unwrap_err()
                .kind(),
            io::ErrorKind::WouldBlock
        );
        n.remove(id, false).await.unwrap();
        n.net_reconcile(assigned).await;
        assert!(!holder.exists());
        fs::remove_dir_all(&r).unwrap();
    }

    #[test]
    #[ignore]
    fn youki_end_to_end() {
        let youki = std::env::var("KRAB_YOUKI").unwrap_or_else(|_| "youki".into());
        let r = root("e2e");
        let n = Native::new(&r, youki).unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            n.pull_image("busybox:1.37", None).await.unwrap();
            let mut labels = BTreeMap::new();
            labels.insert(MANAGED_LABEL.to_string(), "true".to_string());
            let spec = ContainerSpec {
                name: "krab_default_e2e_c".into(),
                image: "busybox:1.37".into(),
                command: vec!["sh".into(), "-c".into(), "echo hello; sleep 30".into()],
                labels,
                hostname: Some("e2e".into()),
                memory_bytes: Some(32 << 20),
                ..Default::default()
            };
            let id = n.create_container(&spec).await.unwrap();
            n.start(&id).await.unwrap();
            let (code, out) = n.exec_run(&id, &["hostname".into()]).await.unwrap();
            assert_eq!((code, String::from_utf8_lossy(&out).trim()), (0, "e2e"));
            tokio::time::sleep(Duration::from_millis(500)).await;
            let info = to_info(&n.meta(&id).unwrap());
            let mut rx = n.logs(&info, &LogOpts::default()).await.unwrap();
            assert_eq!(rx.recv().await.unwrap(), Bytes::from_static(b"hello\n"));
            n.stop(&id, 1).await.unwrap();
            n.remove(&id, true).await.unwrap();
        });
        fs::remove_dir_all(&r).unwrap();
    }
}
