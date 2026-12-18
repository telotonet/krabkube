pub mod cgroup;
pub mod docker;
pub mod host;
pub mod native;
pub mod policy;
pub mod subpath;

use bytes::Bytes;
use std::collections::BTreeMap;
use std::future::Future;
use std::io;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::mpsc;

pub trait Duplex: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> Duplex for T {}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ContainerInfo {
    pub id: String,
    pub name: String,
    pub image: String,
    pub image_id: String,
    pub state: String,
    pub created: i64,
    pub labels: BTreeMap<String, String>,
    pub ports: Vec<(u16, String)>,
    pub ip: String,
    pub ip6: String,
    pub started_at: String,
    pub finished_at: String,
    pub exit_code: i64,
    pub oom_killed: bool,
    pub restart_count: u64,
    pub tty: bool,
    pub pid: i64,
    pub aliases: Option<Vec<String>>,
}

#[derive(Clone, Debug, Default)]
pub struct LogOpts {
    pub tail: Option<usize>,
    pub follow: bool,
    pub timestamps: bool,
    pub since_seconds: Option<u64>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RestartPolicy {
    #[default]
    Always,
    OnFailure,
    Never,
}

impl RestartPolicy {
    pub fn parse(s: &str) -> Self {
        match s {
            "OnFailure" => RestartPolicy::OnFailure,
            "Never" => RestartPolicy::Never,
            _ => RestartPolicy::Always,
        }
    }

    pub fn docker_name(self) -> &'static str {
        match self {
            RestartPolicy::Always => "unless-stopped",
            RestartPolicy::OnFailure => "on-failure",
            RestartPolicy::Never => "no",
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct ExecOpts {
    pub cmd: Vec<String>,
    pub tty: bool,
    pub stdin: bool,
}

pub struct ExecHandle {
    pub exec_id: String,
    pub stdout: mpsc::Receiver<Bytes>,
    pub stderr: mpsc::Receiver<Bytes>,
    pub stdin: Option<Box<dyn tokio::io::AsyncWrite + Unpin + Send>>,
    pub hold: Option<Box<dyn tokio::io::AsyncWrite + Unpin + Send>>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct PortSpec {
    pub container_port: u16,
    pub protocol: String,
    pub host_port: Option<u16>,
    pub host_ip: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Mount {
    Bind {
        src: String,
        dst: String,
        read_only: bool,
    },
    Volume {
        name: String,
        dst: String,
        read_only: bool,
    },
    Tmpfs {
        dst: String,
    },
    ImageVolume {
        src: String,
        dst: String,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ImageVolumePull {
    Always,
    IfNotPresent,
    Never,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DnsMode {
    #[default]
    Cluster,
    Host,
    Custom,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ContainerSpec {
    pub name: String,
    pub image: String,
    pub command: Vec<String>,
    pub args: Vec<String>,
    pub env: Vec<String>,
    pub working_dir: Option<String>,
    pub ports: Vec<PortSpec>,
    pub labels: BTreeMap<String, String>,
    pub restart: RestartPolicy,
    pub memory_bytes: Option<i64>,
    pub nano_cpus: Option<i64>,
    pub cpu_shares: Option<u64>,
    pub oom_score_adj: i64,
    pub mounts: Vec<Mount>,
    pub hostname: Option<String>,
    pub hostname_domain: Option<String>,
    pub dns_search: Vec<String>,
    pub dns_options: Vec<String>,
    pub dns_mode: DnsMode,
    pub dns_nameservers: Vec<String>,
    pub network: Option<String>,
    pub host_network: Option<String>,
    pub share_process_namespace: bool,
    pub cap_add: Vec<String>,
    pub cap_drop: Vec<String>,
    pub privileged: bool,
    pub aliases: Vec<String>,
    pub host_aliases: Vec<(String, String)>,
    pub sysctls: Vec<(String, String)>,
    pub extra_gids: Vec<u32>,
    pub user: Option<String>,
    pub tty: bool,
    pub stdin: bool,
    pub allow_privilege_escalation: bool,
    pub read_only_root: bool,
    pub seccomp: Option<String>,
}

pub const DEFAULT_CAPS: [&str; 13] = [
    "CHOWN",
    "DAC_OVERRIDE",
    "FSETID",
    "FOWNER",
    "MKNOD",
    "SETGID",
    "SETUID",
    "SETFCAP",
    "SETPCAP",
    "NET_BIND_SERVICE",
    "SYS_CHROOT",
    "KILL",
    "AUDIT_WRITE",
];

pub fn effective_caps(add: &[String], drop: &[String]) -> Vec<String> {
    let all = drop.iter().any(|c| c == "ALL");
    let mut out: Vec<String> = DEFAULT_CAPS
        .iter()
        .filter(|c| !all && !drop.iter().any(|d| d == *c))
        .map(|c| c.to_string())
        .collect();
    for c in add {
        if !out.contains(c) {
            out.push(c.clone());
        }
    }
    out
}

pub const MANAGED_LABEL: &str = "krab.io/managed";
pub const STARTUP_RESOURCES_LABEL: &str = "krab.io/startup-resources";
pub const CONTAINER_SPEC_HASH_LABEL: &str = "krab.io/spec-hash";

pub struct ContainerResourceUpdate {
    pub shares: u64,
    pub cpu_quota: Option<i64>,
    pub memory_limit: Option<MemoryLimit>,
    pub resources: String,
    pub spec_hash: String,
}

#[derive(Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
pub enum MemoryLimit {
    Bytes(u64),
    Unlimited,
}

impl std::fmt::Debug for MemoryLimit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Bytes(bytes) => write!(f, "{bytes}"),
            Self::Unlimited => f.write_str("max"),
        }
    }
}
pub const NAME_PREFIX: &str = "krab_";
const NATIVE_UID_NAME_PREFIX: &str = "uid__";

pub const POD_IP_TOKEN: &str = "\u{1}krab-pod-ip\u{1}";

pub fn container_name(ns: &str, pod: &str, container: &str) -> String {
    format!("{NAME_PREFIX}{ns}_{pod}_{container}")
}

pub fn native_container_name(ns: &str, pod: &str, uid: &str, container: &str) -> String {
    let identity = format!("{ns}\0{pod}\0{uid}");
    let digest = native::registry::sha256_hex(identity.as_bytes());
    format!("{NAME_PREFIX}{NATIVE_UID_NAME_PREFIX}{digest}_{container}")
}

pub fn is_managed(info: &ContainerInfo) -> bool {
    info.name.trim_start_matches('/').starts_with(NAME_PREFIX)
        && info.labels.get(MANAGED_LABEL).map(String::as_str) == Some("true")
}

fn unsupported() -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, "runtime operation unsupported")
}

pub(crate) fn seccomp_supported(
    runtime: &str,
    requested: Option<&str>,
    supported: &[&str],
) -> io::Result<()> {
    if let Some(t) = requested.filter(|t| !supported.contains(t)) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("seccompProfile type {t:?} is not supported by {runtime}"),
        ));
    }
    Ok(())
}

pub trait Runtime: Send + Sync + 'static {
    fn name(&self) -> &str;
    fn list(&self) -> impl Future<Output = io::Result<Vec<ContainerInfo>>> + Send;
    fn inspect(&self, info: &mut ContainerInfo) -> impl Future<Output = io::Result<()>> + Send;
    fn startup_resources_verified(&self, _info: &ContainerInfo) -> bool {
        false
    }
    fn update_container_resources(
        &self,
        _info: &mut ContainerInfo,
        _update: ContainerResourceUpdate,
    ) -> io::Result<()> {
        Err(unsupported())
    }
    fn realign_cpu_shares(&self, _info: &mut ContainerInfo, _shares: u64) -> io::Result<()> {
        Err(unsupported())
    }
    fn logs(
        &self,
        info: &ContainerInfo,
        opts: &LogOpts,
    ) -> impl Future<Output = io::Result<mpsc::Receiver<Bytes>>> + Send;
    fn pull_image(
        &self,
        _image: &str,
        _credentials: Option<crate::native::registry::Credentials>,
    ) -> impl Future<Output = io::Result<()>> + Send {
        async { Err(unsupported()) }
    }
    fn mount_image_volume(
        &self,
        _image: &str,
        _policy: ImageVolumePull,
        _credentials: Option<crate::native::registry::Credentials>,
        _target: &std::path::Path,
    ) -> impl Future<Output = io::Result<()>> + Send {
        async { Err(unsupported()) }
    }
    fn create_container(
        &self,
        _spec: &ContainerSpec,
    ) -> impl Future<Output = io::Result<String>> + Send {
        async { Err(unsupported()) }
    }
    fn disable_auto_restart(
        &self,
        _info: &mut ContainerInfo,
    ) -> impl Future<Output = io::Result<()>> + Send {
        async { Ok(()) }
    }
    fn start(&self, _id: &str) -> impl Future<Output = io::Result<()>> + Send {
        async { Err(unsupported()) }
    }
    fn stop(&self, _id: &str, _timeout_secs: u64) -> impl Future<Output = io::Result<()>> + Send {
        async { Err(unsupported()) }
    }
    fn remove(&self, _id: &str, _force: bool) -> impl Future<Output = io::Result<()>> + Send {
        async { Err(unsupported()) }
    }
    fn net_forget(&self, _key: &str, _uid: &str) -> impl Future<Output = ()> + Send {
        async {}
    }
    fn net_reconcile(
        &self,
        _assigned: BTreeMap<String, String>,
    ) -> impl Future<Output = ()> + Send {
        async {}
    }
    /// Allow NEW connections from these cluster node addresses to pods here.
    /// The native runtime renders them into its forward chain; other
    /// runtimes leave host forwarding to their own backend.
    fn set_node_sources(
        &self,
        _ips: Vec<std::net::Ipv4Addr>,
    ) -> impl Future<Output = io::Result<()>> + Send {
        async { Ok(()) }
    }
    fn pod_dial(
        &self,
        info: &ContainerInfo,
        port: u16,
    ) -> impl Future<Output = io::Result<Box<dyn Duplex>>> + Send {
        let ip = info.ip.clone();
        async move {
            if ip.is_empty() {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, "pod has no IP"));
            }
            let s = tokio::net::TcpStream::connect((ip.as_str(), port)).await?;
            Ok(Box::new(s) as Box<dyn Duplex>)
        }
    }
    fn gc_images(
        &self,
        _low_free_percent: u64,
        _high_free_percent: u64,
    ) -> impl Future<Output = io::Result<usize>> + Send {
        async { Ok(0) }
    }
    fn ensure_network(&self, _name: &str) -> impl Future<Output = io::Result<()>> + Send {
        async { Err(unsupported()) }
    }
    fn remove_network(&self, _name: &str) -> impl Future<Output = io::Result<()>> + Send {
        async { Err(unsupported()) }
    }
    fn connect_network(
        &self,
        _container: &str,
        _network: &str,
        _aliases: &[String],
    ) -> impl Future<Output = io::Result<()>> + Send {
        async { Err(unsupported()) }
    }
    fn disconnect_network(
        &self,
        _container: &str,
        _network: &str,
    ) -> impl Future<Output = io::Result<()>> + Send {
        async { Err(unsupported()) }
    }
    fn remove_volume(&self, _name: &str) -> impl Future<Output = io::Result<()>> + Send {
        async { Err(unsupported()) }
    }
    fn local_volume_path(&self, _name: &str) -> io::Result<Option<std::path::PathBuf>> {
        Ok(None)
    }
    fn exec_run(
        &self,
        _id: &str,
        _cmd: &[String],
    ) -> impl Future<Output = io::Result<(i64, Vec<u8>)>> + Send {
        async { Err(unsupported()) }
    }
    fn exec_stream(
        &self,
        _id: &str,
        _opts: &ExecOpts,
    ) -> impl Future<Output = io::Result<ExecHandle>> + Send {
        async { Err(unsupported()) }
    }
    fn exec_resize(
        &self,
        _exec_id: &str,
        _width: u32,
        _height: u32,
    ) -> impl Future<Output = io::Result<()>> + Send {
        async { Err(unsupported()) }
    }
    fn exec_exit_code(&self, _exec_id: &str) -> impl Future<Output = io::Result<i64>> + Send {
        async { Err(unsupported()) }
    }
    fn shutdown(&self) -> impl Future<Output = ()> + Send {
        async {}
    }
    fn try_shutdown(&self) -> impl Future<Output = io::Result<()>> + Send {
        async {
            self.shutdown().await;
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NATIVE: &[&str] = &["Unconfined"];
    const DOCKER: &[&str] = &["RuntimeDefault"];

    #[test]
    fn seccomp_rejects_unsupported_modes() {
        assert!(seccomp_supported("the native runtime", None, NATIVE).is_ok());
        assert!(seccomp_supported("the native runtime", Some("Unconfined"), NATIVE).is_ok());
        for t in ["RuntimeDefault", "Localhost", "runtimeDefault", ""] {
            let e = seccomp_supported("the native runtime", Some(t), NATIVE).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
            assert!(e.to_string().contains(t));
        }
        assert!(seccomp_supported("docker", Some("RuntimeDefault"), DOCKER).is_ok());
        assert!(seccomp_supported("docker", Some("Localhost"), DOCKER).is_err());
    }
}
