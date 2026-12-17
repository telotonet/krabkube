pub mod client;
#[cfg(feature = "csi")]
pub mod csi;
pub mod evict;
pub mod join;
pub mod kubelet_api;
#[cfg(all(feature = "logind", target_os = "linux"))]
pub mod logind;
pub mod mirror;
pub mod netpol;
pub mod node;
pub mod nodeaddrs;
mod pod_certificate;
pub mod projected;
pub mod push;
pub mod services;
pub mod watcher;
pub mod wg;
pub mod yaml;

use client::Client;
use krab_controllers::kubelet::{self, Config};
use krab_controllers::util::{self, Recorder};
use krab_runtime::Runtime;
use krab_store::MemStore;
use std::net::{SocketAddr, ToSocketAddrs, UdpSocket};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

pub struct WireGuard {
    pub cluster_subnet: krab_runtime::native::net::Subnet,
    pub local_subnet: krab_runtime::native::net::Subnet,
    pub cluster6: Option<krab_runtime::native::net::Subnet6>,
    pub local6: Option<krab_runtime::native::net::Subnet6>,
    pub iface: String,
    pub port: u16,
    pub endpoint: Option<String>,
}

pub struct Cluster {
    pub wireguard: Option<WireGuard>,
    pub service_proxy: bool,
    pub network_policy: Option<String>,
    pub dns: Option<std::net::Ipv4Addr>,
    pub dns6: Option<std::net::Ipv6Addr>,
}

#[cfg(all(feature = "csi", target_os = "linux"))]
pub struct CsiDriver {
    pub name: String,
    pub socket: PathBuf,
}

pub struct Options {
    pub kubeconfig: PathBuf,
    pub node_name: String,
    pub node_ip: Option<String>,
    pub volume_root: Option<PathBuf>,
    #[cfg(all(feature = "csi", target_os = "linux"))]
    pub csi: Option<CsiDriver>,
    #[cfg(all(feature = "logind", target_os = "linux"))]
    pub shutdown_grace: Option<Duration>,
    pub network: Option<String>,
    pub allow_host_paths: Vec<PathBuf>,
    pub allow_host_network: bool,
    pub allow_caps: Vec<String>,
    pub allow_privileged: bool,
    pub probe_hosts: Option<krab_runtime::native::net::Subnet>,
    pub kubelet_bind: Option<SocketAddr>,
    pub serving_dir: PathBuf,
    pub client_ca: Option<PathBuf>,
    pub cluster: Option<Cluster>,
    pub cluster_domain: String,
    pub service_aliases: bool,
    pub static_pods: Option<PathBuf>,
    pub rotate_dir: Option<PathBuf>,
    pub teardown_on_exit: bool,
}

fn detect_ip(server: &str) -> Option<String> {
    let addr = server.to_socket_addrs().ok()?.next()?;
    let sock = UdpSocket::bind(if addr.is_ipv6() {
        "[::]:0"
    } else {
        "0.0.0.0:0"
    })
    .ok()?;
    sock.connect(addr).ok()?;
    Some(sock.local_addr().ok()?.ip().to_string())
}

const IMAGE_GC_LOW: u64 = 15;
const IMAGE_GC_HIGH: u64 = 25;

fn assigned_pod_cidrs(node: &serde_json::Value) -> Result<(Option<&str>, Option<&str>), String> {
    let spec = &node["spec"];
    let legacy = match &spec["podCIDR"] {
        serde_json::Value::Null => "",
        serde_json::Value::String(cidr) => cidr.as_str(),
        _ => return Err("node spec.podCIDR must be a string".into()),
    };
    let list = match &spec["podCIDRs"] {
        serde_json::Value::Null => &[][..],
        serde_json::Value::Array(list) if list.len() <= 2 => list.as_slice(),
        _ => return Err("node spec.podCIDRs must hold at most one CIDR per family".into()),
    };
    let Some(primary) = list
        .first()
        .map(|v| v.as_str().ok_or("node primary pod CIDR must be a string"))
        .transpose()?
        .or_else(|| (!legacy.is_empty()).then_some(legacy))
    else {
        return Ok((None, None));
    };
    if !legacy.is_empty() && legacy != primary {
        return Err("node spec.podCIDR disagrees with spec.podCIDRs[0]".into());
    }
    if primary.contains(':') {
        return Err("IPv6-primary pod CIDRs are not supported".into());
    }
    krab_runtime::native::net::Subnet::parse_pod(primary).map_err(|e| e.to_string())?;
    let secondary = list.get(1);
    let network = secondary
        .and_then(serde_json::Value::as_str)
        .and_then(|v| v.split_once('/'))
        .and_then(|(ip, bits)| {
            Some((
                ip.parse::<std::net::Ipv6Addr>().ok()?,
                bits.parse::<u32>().ok()?,
            ))
        });
    if secondary.is_some()
        && !network.is_some_and(|(ip, bits)| {
            bits <= 128
                && ip.to_ipv4_mapped().is_none()
                && u128::from(ip) & u128::MAX.checked_shr(bits).unwrap_or(0) == 0
        })
    {
        return Err("node secondary pod CIDR must be an IPv6 network address".into());
    }
    Ok((Some(primary), secondary.and_then(serde_json::Value::as_str)))
}

pub async fn wait_pod_cidr(
    kubeconfig: &std::path::Path,
    node_name: &str,
    node_ip: Option<String>,
    runtime: &str,
) -> Result<(String, Option<String>), String> {
    let client = Client::from_kubeconfig(kubeconfig)?;
    let ip = node_ip
        .or_else(|| detect_ip(&client.authority()))
        .ok_or("cannot detect node ip, pass --node-ip")?;
    wait_pod_cidr_with(&client, node_name, &ip, runtime, 60).await
}

async fn wait_pod_cidr_with(
    client: &Client,
    node_name: &str,
    ip: &str,
    runtime: &str,
    attempts: u32,
) -> Result<(String, Option<String>), String> {
    for i in 0..attempts {
        match node::register(client, node_name, ip, 0, &node::runtime_version(runtime)).await {
            Ok(n) => {
                if let (Some(cidr), cidr6) = assigned_pod_cidrs(&n)? {
                    return Ok((cidr.to_string(), cidr6.map(str::to_string)));
                }
            }
            Err(e) => eprintln!("krab-agent: register: {e}"),
        }
        if i + 1 < attempts {
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }
    Err(
        "node has no assigned pod CIDRs (kube-controller-manager needs --allocate-node-cidrs)"
            .into(),
    )
}

pub async fn run<R: Runtime + Clone>(opts: Options, rt: Arc<R>) -> Result<(), String> {
    let client = Arc::new(Client::from_kubeconfig(&opts.kubeconfig)?);
    let ip = opts
        .node_ip
        .clone()
        .or_else(|| detect_ip(&client.authority()))
        .ok_or("cannot detect node ip, pass --node-ip")?;
    let kport = opts.kubelet_bind.map_or(0, |a| a.port());
    let node_obj = loop {
        match node::register(
            &client,
            &opts.node_name,
            &ip,
            kport,
            &node::runtime_version(rt.name()),
        )
        .await
        {
            Ok(n) => break n,
            Err(e) => {
                eprintln!("krab-agent: register: {e}");
                tokio::time::sleep(Duration::from_secs(3)).await;
            }
        }
    };
    let store = MemStore::new(64 << 10, 1024);
    util::create(
        &store,
        &format!("nodes/{}", opts.node_name),
        node_obj.clone(),
    );
    if kport == 0 {
        node::announce_kubelet_api_disabled(&client, &node_obj).await;
    }
    let mut cfg = Config::new(opts.node_name.clone());
    cfg.local_persistent_volumes = false;
    if let Some(v) = opts.volume_root {
        cfg.volume_root = v;
    }
    #[cfg(all(feature = "csi", target_os = "linux"))]
    if let Some(driver) = opts.csi {
        if rt.name() != "native" {
            return Err("CSI requires the native runtime".into());
        }
        cfg.csi = Some(Arc::new(csi::Claims::new(
            client.clone(),
            cfg.volume_root.clone(),
            driver,
        )?));
    }
    if let Some(n) = opts.network {
        cfg.network = n;
    }
    cfg.allow_host_paths = opts.allow_host_paths;
    cfg.allow_host_network = opts.allow_host_network;
    cfg.allow_caps = opts.allow_caps;
    cfg.allow_privileged = opts.allow_privileged;
    cfg.probe_hosts = opts.probe_hosts;
    cfg.cluster_domain = opts.cluster_domain.clone();
    cfg.service_aliases = opts.service_aliases;
    #[cfg(all(feature = "logind", target_os = "linux"))]
    let node_shutdown = match opts.shutdown_grace {
        Some(budget) => Some(logind::start(budget, None).await?),
        None => None,
    };
    #[cfg(all(feature = "logind", target_os = "linux"))]
    if let Some(state) = &node_shutdown {
        cfg.shutdown = Some(state.clone());
    }
    let starting = opts
        .cluster
        .as_ref()
        .and_then(|c| c.network_policy.as_ref())
        .map(|_| {
            let (tx, rx) = tokio::sync::mpsc::channel(16);
            cfg.gate = Some(tx);
            rx
        });
    let rec = Arc::new(Recorder::new("kubelet"));
    let mut tasks = tokio::task::JoinSet::new();
    let (mirror_ready, wait_for_mirror) = tokio::sync::oneshot::channel();
    let proj = projected::Projector::new(client.clone(), cfg.volume_root.clone());
    if cfg!(target_os = "linux") && rt.name() == "native" {
        let client = client.clone();
        let root = cfg.volume_root.clone();
        let projector = proj.clone();
        let node = opts.node_name.clone();
        let node_uid = util::uid(&node_obj).to_string();
        cfg.pod_certificates = Some(Arc::new(move || {
            Box::new(pod_certificate::Mounter::new(
                client.clone(),
                projector.clone(),
                root.clone(),
                node.clone(),
                node_uid.clone(),
            ))
        }));
    }
    tasks.spawn(proj.clone().refresh_loop(store.clone()));
    tasks.spawn(mirror::run(
        client.clone(),
        store.clone(),
        proj,
        opts.node_name.clone(),
        mirror_ready,
    ));
    tasks.spawn(push::run(
        client.clone(),
        store.clone(),
        opts.node_name.clone(),
        opts.static_pods.is_some(),
    ));
    if let Some(dir) = opts.static_pods.clone() {
        tasks.spawn(kubelet::static_pods::scan_loop(
            store.clone(),
            dir,
            opts.node_name.clone(),
        ));
    }
    {
        let store = store.clone();
        let rt = rt.clone();
        tasks.spawn(async move {
            if wait_for_mirror.await.is_ok() {
                kubelet::run(store, rt, rec, cfg).await;
            }
        });
    }
    tasks.spawn(evict::run(store.clone(), opts.node_name.clone()));
    if opts.service_aliases {
        tasks.spawn(services::mirror_endpoints(client.clone(), store.clone()));
    }
    if let Some(dir) = opts.rotate_dir.clone() {
        tasks.spawn(join::rotate_loop(
            opts.kubeconfig.clone(),
            opts.node_name.clone(),
            dir,
        ));
    }
    let (ip_tx, ip_rx) = tokio::sync::watch::channel(ip.clone());
    if opts.node_ip.is_none() {
        let (store, name, authority) = (store.clone(), opts.node_name.clone(), client.authority());
        tasks.spawn(async move {
            node::track_ip(&store, &name, ip_tx, node::ADDRESS_EVERY, move || {
                detect_ip(&authority)
            })
            .await;
        });
    }
    if let Some(cl) = &opts.cluster {
        if let Some(w) = &cl.wireguard {
            let o = wg::Opts {
                cluster_subnet: w.cluster_subnet,
                local_subnet: w.local_subnet,
                cluster6: w.cluster6,
                local6: w.local6,
                iface: w.iface.clone(),
                port: w.port,
                endpoint: w.endpoint.clone(),
                dir: opts.serving_dir.clone(),
                node: opts.node_name.clone(),
                node_ip: ip.clone(),
            };
            let (c, addr) = (client.clone(), ip_rx.clone());
            tasks.spawn(async move {
                if let Err(e) = wg::run(c, o, addr).await {
                    eprintln!("krab-agent: {e}");
                }
            });
        }
        {
            let (c, r) = (client.clone(), rt.clone());
            tasks.spawn(async move {
                if let Err(e) = nodeaddrs::run(c, r).await {
                    eprintln!("krab-agent: {e}");
                }
            });
        }
        if let Some((bridge, starting)) = cl.network_policy.clone().zip(starting) {
            let (c, node) = (client.clone(), opts.node_name.clone());
            let rt = rt.clone();
            tasks.spawn(async move {
                if let Err(e) = netpol::run(c, rt, node, bridge, starting).await {
                    eprintln!("krab-agent: {e}");
                    std::process::exit(1);
                }
            });
        }
        tasks.spawn(services::run(
            client.clone(),
            store.clone(),
            services::Opts {
                proxy: cl.service_proxy,
                dns: cl.dns.map(|ip| (ip, opts.cluster_domain.clone())),
                dns6: cl.dns6,
                node: opts.node_name.clone(),
            },
        ));
    }
    if let Some(bind) = opts.kubelet_bind {
        let app = krab_api::App::new(krab_api::Config::default(), (*rt).clone(), store.clone());
        let kopts = kubelet_api::Opts {
            bind,
            serving_dir: opts.serving_dir.clone(),
            client_ca: opts.client_ca.clone(),
            node_name: opts.node_name.clone(),
            node_ip: ip.clone(),
        };
        let (rt, store, client) = ((*rt).clone(), store.clone(), client.clone());
        tasks.spawn(async move {
            if let Err(e) = kubelet_api::run(app, rt, store, client, kopts).await {
                eprintln!("krab-agent: kubelet api: {e}");
            }
        });
    } else {
        eprintln!(
            "krab-agent: kubelet API is off (--kubelet-listen off): no local kubelet API listener; reporting port 0"
        );
    }
    {
        let (c, store, rt, name) = (
            client.clone(),
            store.clone(),
            rt.clone(),
            opts.node_name.clone(),
        );
        #[cfg(all(feature = "logind", target_os = "linux"))]
        let shutdown = node_shutdown.clone();
        #[cfg(not(all(feature = "logind", target_os = "linux")))]
        let shutdown = None;
        tasks.spawn(async move {
            node::run(
                &c,
                &store,
                &name,
                ip_rx,
                kport,
                &*rt,
                node_obj,
                shutdown,
                node::Cadence::default(),
            )
            .await;
        });
    }
    {
        let rt = rt.clone();
        tasks.spawn(async move {
            let mut tick = tokio::time::interval(std::time::Duration::from_secs(300));
            loop {
                tick.tick().await;
                match rt.gc_images(IMAGE_GC_LOW, IMAGE_GC_HIGH).await {
                    Ok(0) => {}
                    Ok(n) => eprintln!("krab-agent: removed {n} unused image files"),
                    Err(e) => eprintln!("krab-agent: image gc: {e}"),
                }
            }
        });
    }
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .map_err(|e| e.to_string())?;
    let res = tokio::select! {
        _ = tokio::signal::ctrl_c() => Ok(()),
        _ = sigterm.recv() => Ok(()),
        done = tasks.join_next() => Err(match done {
            Some(Err(e)) => format!("task failed: {e}"),
            _ => "task exited unexpectedly".to_string(),
        }),
    };
    tasks.abort_all();
    if !opts.teardown_on_exit {
        return res;
    }
    rt.try_shutdown().await.map_err(|e| match &res {
        Ok(()) => format!("runtime teardown: {e}"),
        Err(cause) => format!("runtime teardown: {e}; agent stopped because {cause}"),
    })?;
    if let Some(cl) = &opts.cluster {
        if let Some(w) = &cl.wireguard {
            wg::teardown(&w.iface, &opts.serving_dir).await;
        }
        if cl.service_proxy {
            services::teardown().await;
        }
    }
    res
}

#[cfg(test)]
mod tests {
    use super::assigned_pod_cidrs;
    use serde_json::json;

    #[test]
    fn pod_cidr_uses_primary_with_legacy_fallback() {
        for spec in [
            json!({"podCIDR": "10.42.1.0/24", "podCIDRs": []}),
            json!({"podCIDRs": ["10.42.1.0/24"]}),
        ] {
            assert_eq!(
                assigned_pod_cidrs(&json!({"spec": spec})).unwrap(),
                (Some("10.42.1.0/24"), None)
            );
        }
        assert_eq!(
            assigned_pod_cidrs(
                &json!({"spec": {"podCIDR": "10.42.1.0/24", "podCIDRs": ["10.42.1.0/24", "fd00:42:1::/64"]}})
            )
            .unwrap(),
            (Some("10.42.1.0/24"), Some("fd00:42:1::/64"))
        );
        assert_eq!(
            assigned_pod_cidrs(&json!({"spec": {}})).unwrap(),
            (None, None)
        );
    }

    #[test]
    fn pod_cidr_rejects_unsupported_and_inconsistent_assignments() {
        for spec in [
            json!({"podCIDR": "10.42.1.0/24", "podCIDRs": ["10.42.2.0/24"]}),
            json!({"podCIDR": false, "podCIDRs": ["10.42.1.0/24"]}),
            json!({"podCIDRs": ["fd00:42:1::/64", "10.42.1.0/24"]}),
            json!({"podCIDRs": ["10.42.1.0/24", "10.42.2.0/24"]}),
            json!({"podCIDRs": ["10.42.1.0/24", "fd00:42:1::1/64"]}),
            json!({"podCIDRs": ["10.42.1.0/24", "fd00:42:1::/129"]}),
        ] {
            assert!(assigned_pod_cidrs(&json!({"spec": spec})).is_err());
        }
    }
}
