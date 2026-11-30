pub mod client;
pub mod mirror;
pub mod node;
pub mod push;
pub mod yaml;

use client::Client;
use krab_controllers::kubelet::{self, Config};
use krab_controllers::util::{self, Recorder};
use krab_runtime::Runtime;
use krab_store::MemStore;
use std::net::{ToSocketAddrs, UdpSocket};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

pub struct Options {
    pub kubeconfig: PathBuf,
    pub node_name: String,
    pub node_ip: Option<String>,
    pub volume_root: Option<PathBuf>,
    pub network: Option<String>,
    pub allow_host_paths: Vec<PathBuf>,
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

pub async fn run<R: Runtime>(opts: Options, rt: Arc<R>) -> Result<(), String> {
    let client = Arc::new(Client::from_kubeconfig(&opts.kubeconfig)?);
    let ip = opts
        .node_ip
        .clone()
        .or_else(|| detect_ip(&client.authority()))
        .ok_or("cannot detect node ip, pass --node-ip")?;
    let node_obj = loop {
        match node::register(&client, &opts.node_name, &ip, &*rt).await {
            Ok(n) => break n,
            Err(e) => {
                eprintln!("krab-agent: register: {e}");
                tokio::time::sleep(Duration::from_secs(3)).await;
            }
        }
    };
    let store = MemStore::new(4 << 20, 1024);
    util::create(
        &store,
        &format!("nodes/{}", opts.node_name),
        node_obj.clone(),
    );
    let mut cfg = Config::new(opts.node_name.clone());
    if let Some(v) = opts.volume_root {
        cfg.volume_root = v;
    }
    if let Some(n) = opts.network {
        cfg.network = n;
    }
    cfg.allow_host_paths = opts.allow_host_paths;
    let rec = Arc::new(Recorder::new("kubelet"));
    let mut tasks = tokio::task::JoinSet::new();
    tasks.spawn(mirror::run(
        client.clone(),
        store.clone(),
        opts.node_name.clone(),
    ));
    tasks.spawn(push::run(
        client.clone(),
        store.clone(),
        opts.node_name.clone(),
    ));
    tasks.spawn(kubelet::run(store.clone(), rt.clone(), rec, cfg));
    {
        let (c, rt, name) = (client.clone(), rt.clone(), opts.node_name.clone());
        tasks.spawn(async move { node::run(&c, &name, &ip, &*rt, node_obj).await });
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
    rt.shutdown().await;
    res
}
