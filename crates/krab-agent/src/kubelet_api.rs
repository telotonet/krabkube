use crate::client::Client;
use hyper::body::Incoming;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use krab_api::kubelet_bridge::{self, Op};
use krab_api::{App, Body, enable_tcp_keepalive};
use krab_controllers::util::{self, s};
use krab_runtime::cgroup::container_usage;
use krab_runtime::host::{FsStats, cpu_busy_ticks, fs_stats, meminfo};
use krab_runtime::{Runtime, is_managed};
use krab_store::MemStore;
use krab_tls::{Identity, b64, csr, der, identity_from_peer, tls};
use rustls_pki_types::CertificateDer;
use rustls_pki_types::pem::PemObject;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;

const CACHE_TTL: Duration = Duration::from_secs(60);
const CACHE_MAX: usize = 256;
const DENIAL_TTL: Duration = Duration::from_secs(120);
const REVIEWS: usize = 8;
const REVIEW_WAIT: Duration = Duration::from_secs(5);
const CGROUP_ROOT: &str = "/sys/fs/cgroup";

pub struct Opts {
    pub bind: SocketAddr,
    pub serving_dir: PathBuf,
    pub client_ca: Option<PathBuf>,
    pub node_name: String,
    pub node_ip: String,
}

struct Ctx<R> {
    app: Arc<App<R>>,
    rt: R,
    store: Arc<MemStore>,
    client: Arc<Client>,
    node: String,
    bind: SocketAddr,
    cache: Mutex<HashMap<String, (Instant, bool)>>,
    tokens: Mutex<HashMap<String, (Instant, Option<Identity>)>>,
    denials: Denials,
    reviews: tokio::sync::Semaphore,
}

fn status(code: u16, reason: &str, msg: &str) -> Response<Body> {
    let body = json!({"apiVersion": "v1", "kind": "Status", "metadata": {}, "status": "Failure", "message": msg, "reason": reason, "code": code});
    Response::builder()
        .status(StatusCode::from_u16(code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR))
        .header("content-type", "application/json")
        .body(Body::full(body.to_string()))
        .unwrap()
}

fn reply(ctype: &str, body: String) -> Response<Body> {
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", ctype)
        .body(Body::full(body))
        .unwrap()
}

fn subresource(path: &str) -> &'static str {
    let first = path.trim_start_matches('/').split('/').next().unwrap_or("");
    match first {
        "stats" => "stats",
        "metrics" => "metrics",
        "logs" => "log",
        "checkpoint" => "checkpoint",
        _ => "proxy",
    }
}

fn verb(m: &Method) -> &'static str {
    match *m {
        Method::GET | Method::HEAD => "get",
        Method::POST => "create",
        Method::PUT => "update",
        Method::PATCH => "patch",
        Method::DELETE => "delete",
        _ => "get",
    }
}

fn request_attributes(path: &str, m: &Method) -> (&'static str, &'static str) {
    (verb(m), subresource(path))
}

fn bearer(req: &Request<Incoming>) -> Option<String> {
    req.headers()
        .get("authorization")?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")
        .map(str::to_string)
}

/// Keep a cache inside CACHE_MAX without wiping live entries: drop the
/// expired ones first, then make room for one new entry by evicting the
/// oldest. A single client rotating fresh keys can evict at most one
/// entry per insert instead of resetting everyone else's cache.
fn bounded<V>(
    m: &mut HashMap<String, V>,
    stamp: impl Fn(&V) -> Instant,
    now: Instant,
    ttl: Duration,
) {
    if m.len() < CACHE_MAX {
        return;
    }
    m.retain(|_, v| {
        now.checked_duration_since(stamp(v))
            .is_some_and(|d| d < ttl)
    });
    if m.len() < CACHE_MAX {
        return;
    }
    if let Some(oldest) = m
        .iter()
        .min_by_key(|(_, v)| stamp(v))
        .map(|(k, _)| k.clone())
    {
        m.remove(&oldest);
    }
}

/// Cache key for a bearer token: its SHA-256 digest, so the cache never
/// retains raw tokens and stays fixed-size per entry.
fn token_key(token: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    ring::digest::digest(&ring::digest::SHA256, token.as_bytes())
        .as_ref()
        .iter()
        .flat_map(|b| {
            [
                HEX[(b >> 4) as usize] as char,
                HEX[(b & 15) as usize] as char,
            ]
        })
        .collect()
}

/// Definitive TokenReview denials, keyed like the identity cache. Kept in
/// its own table so replayed bad tokens cannot evict authenticated ones.
/// Upstream kubelet caches webhook denials for the same duration as its
/// successes (`--authentication-token-webhook-cache-ttl`, default 2m).
/// Transient failures are never recorded here: only a 200/201 review that
/// answered `authenticated: false`.
#[derive(Default)]
struct Denials {
    entries: Mutex<HashMap<String, Instant>>,
}

impl Denials {
    fn denied(&self, key: &str, now: Instant) -> bool {
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(key)
            .is_some_and(|seen| {
                now.checked_duration_since(*seen)
                    .is_some_and(|d| d < DENIAL_TTL)
            })
    }

    fn deny(&self, key: String, now: Instant) {
        let mut m = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        bounded(&mut m, |seen| *seen, now, DENIAL_TTL);
        m.insert(key, now);
    }
}

impl<R: Runtime + Clone> Ctx<R> {
    async fn review_permit(&self) -> Option<tokio::sync::SemaphorePermit<'_>> {
        tokio::time::timeout(REVIEW_WAIT, self.reviews.acquire())
            .await
            .ok()?
            .ok()
    }

    async fn token_identity(&self, token: &str) -> Option<Identity> {
        let key = token_key(token);
        if let Some((t, v)) = self
            .tokens
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
            && t.elapsed() < CACHE_TTL
        {
            return v.clone();
        }
        if self.denials.denied(&key, Instant::now()) {
            return None;
        }
        let _permit = self.review_permit().await?;
        let body = json!({"apiVersion": "authentication.k8s.io/v1", "kind": "TokenReview", "spec": {"token": token}});
        let (code, out) = self
            .client
            .post("/apis/authentication.k8s.io/v1/tokenreviews", &body)
            .await
            .ok()?;
        if !matches!(code, 200 | 201) {
            return None;
        }
        let id = (out["status"]["authenticated"] == true).then(|| Identity {
            user: s(&out, "/status/user/username").to_string(),
            groups: out["status"]["user"]["groups"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|g| g.as_str().map(str::to_string))
                .collect(),
        });
        let Some(id) = id else {
            self.denials.deny(key, Instant::now());
            return None;
        };
        let mut m = self.tokens.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        bounded(&mut m, |(t, _)| *t, now, CACHE_TTL);
        m.insert(key, (now, Some(id.clone())));
        Some(id)
    }

    async fn allowed(&self, id: &Identity, verb: &str, sub: &str) -> bool {
        if id.groups.iter().any(|g| g == "system:masters") {
            return true;
        }
        let key = format!("{}|{}|{verb}|{sub}", id.user, id.groups.join(","));
        if let Some((t, v)) = self
            .cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
            && t.elapsed() < CACHE_TTL
        {
            return *v;
        }
        let Some(_permit) = self.review_permit().await else {
            return false;
        };
        let body = json!({"apiVersion": "authorization.k8s.io/v1", "kind": "SubjectAccessReview", "spec": {
            "user": id.user,
            "groups": id.groups,
            "resourceAttributes": {"verb": verb, "version": "v1", "resource": "nodes", "subresource": sub, "name": self.node}
        }});
        let ok = match self
            .client
            .post("/apis/authorization.k8s.io/v1/subjectaccessreviews", &body)
            .await
        {
            Ok((200 | 201, out)) => out["status"]["allowed"] == true,
            _ => return false,
        };
        let mut m = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        bounded(&mut m, |(t, _)| *t, now, CACHE_TTL);
        m.insert(key, (now, ok));
        ok
    }
}

/// Content type for endpoints that upstream kubelet answers to HEAD with
/// 200 and no body: Go runs the GET handler and the server suppresses the
/// body. Streaming and proxy endpoints keep answering through the GET/POST
/// arms below, which a HEAD never reaches.
fn head_only(segs: &[&str]) -> Option<&'static str> {
    match segs {
        ["metrics"] | ["metrics", "resource"] | ["metrics", "cadvisor"] => {
            Some("text/plain; version=0.0.4")
        }
        ["configz"] | ["stats", "summary"] | ["pods"] => Some("application/json"),
        _ => None,
    }
}

async fn handle<R: Runtime + Clone>(
    cx: Arc<Ctx<R>>,
    req: Request<Incoming>,
    peer: Option<Identity>,
) -> Response<Body> {
    let path = req.uri().path().trim_end_matches('/').to_string();
    if path == "/healthz" {
        return reply("text/plain", "ok".into());
    }
    let id = match peer {
        Some(id) => id,
        None => match bearer(&req) {
            Some(t) => match cx.token_identity(&t).await {
                Some(id) => id,
                None => return status(401, "Unauthorized", "Unauthorized"),
            },
            None => return status(401, "Unauthorized", "Unauthorized"),
        },
    };
    let (v, sub) = request_attributes(&path, req.method());
    if !cx.allowed(&id, v, sub).await {
        return status(
            403,
            "Forbidden",
            &format!("user {} cannot {v} nodes/{sub}", id.user),
        );
    }
    let segs: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
    if req.method() == Method::HEAD {
        return match head_only(&segs) {
            Some(ctype) => reply(ctype, String::new()),
            None => status(404, "NotFound", "page not found"),
        };
    }
    match (req.method().clone(), segs.as_slice()) {
        (Method::GET, ["containerLogs", n, p, c]) => {
            kubelet_bridge::handle(&cx.app, req, n, p, Some(c), Op::Logs).await
        }
        (Method::GET | Method::POST, [op @ ("exec" | "attach"), n, p, c])
        | (Method::GET | Method::POST, [op @ ("exec" | "attach"), n, p, _, c]) => {
            let op = if *op == "exec" { Op::Exec } else { Op::Attach };
            kubelet_bridge::handle(&cx.app, req, n, p, Some(c), op).await
        }
        (Method::GET | Method::POST, ["portForward", n, p])
        | (Method::GET | Method::POST, ["portForward", n, p, _]) => {
            kubelet_bridge::handle(&cx.app, req, n, p, None, Op::PortForward).await
        }
        (Method::GET, ["metrics"] | ["metrics", "resource"]) => reply(
            "text/plain; version=0.0.4",
            resource_metrics(&cx, segs.len() == 2).await,
        ),
        (Method::GET, ["metrics", "cadvisor"]) => {
            reply("text/plain; version=0.0.4", cadvisor_metrics(&cx).await)
        }
        (Method::GET, ["configz"]) => reply(
            "application/json",
            json!({"kubeletconfig": {
                "apiVersion": "kubelet.config.k8s.io/v1beta1",
                "kind": "KubeletConfiguration",
                "address": cx.bind.ip().to_string(),
                "port": cx.bind.port(),
                "readOnlyPort": 0,
                "authentication": {"anonymous": {"enabled": false}, "webhook": {"enabled": true}},
                "authorization": {"mode": "Webhook"}
            }})
            .to_string(),
        ),
        (Method::GET, ["stats", "summary"]) => {
            reply("application/json", stats_summary(&cx).await.to_string())
        }
        (Method::GET, ["pods"]) => {
            let items: Vec<Value> = util::list(&cx.store, "pods/")
                .into_iter()
                .map(|(_, p)| p)
                .collect();
            reply(
                "application/json",
                json!({"apiVersion": "v1", "kind": "PodList", "items": items}).to_string(),
            )
        }
        _ => status(404, "NotFound", "page not found"),
    }
}

struct Sample {
    id: String,
    ns: String,
    pod: String,
    uid: String,
    container: String,
    cpu_usec: u64,
    mem_bytes: u64,
    working_set_bytes: u64,
    started: i64,
}

async fn samples<R: Runtime + Clone>(cx: &Ctx<R>) -> Vec<Sample> {
    let Ok(list) = cx.rt.list().await else {
        return Vec::new();
    };
    let node = Some(&cx.node);
    list.into_iter()
        .filter(|c| is_managed(c) && c.state == "running" && c.labels.get("krab.io/node") == node)
        .filter_map(|c| {
            let u = container_usage(CGROUP_ROOT, &c.id)?;
            let l = |k: &str| c.labels.get(k).cloned().unwrap_or_default();
            Some(Sample {
                id: c.id.clone(),
                ns: l("krab.io/namespace"),
                pod: l("krab.io/pod"),
                uid: l("krab.io/uid"),
                container: l("krab.io/container"),
                cpu_usec: u.cpu_usec,
                mem_bytes: u.mem_bytes,
                working_set_bytes: u.working_set_bytes,
                started: util::parse_rfc3339(&c.started_at).unwrap_or(0),
            })
        })
        .collect()
}

struct NodeUsage {
    cpu_seconds: f64,
    memory_total_bytes: u64,
    memory_working_set_bytes: u64,
}

fn node_usage() -> NodeUsage {
    let (total, avail) = meminfo();
    NodeUsage {
        cpu_seconds: cpu_busy_ticks().unwrap_or(0) as f64 / 100.0,
        memory_total_bytes: total * 1024,
        memory_working_set_bytes: total.saturating_sub(avail) * 1024,
    }
}

fn esc(v: &str) -> String {
    v.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
}

async fn resource_metrics<R: Runtime + Clone>(cx: &Ctx<R>, with_timestamps: bool) -> String {
    let ts = if with_timestamps {
        format!(" {}", util::now_secs() * 1000)
    } else {
        String::new()
    };
    let node = node_usage();
    let mut out = format!(
        "# TYPE node_cpu_usage_seconds_total counter\nnode_cpu_usage_seconds_total {}{ts}\n# TYPE node_memory_working_set_bytes gauge\nnode_memory_working_set_bytes {}{ts}\n",
        node.cpu_seconds, node.memory_working_set_bytes
    );
    let list = samples(cx).await;
    let mut pods: HashMap<(String, String), (u64, u64)> = HashMap::new();
    out.push_str("# TYPE container_cpu_usage_seconds_total counter\n");
    for c in &list {
        out.push_str(&format!(
            "container_cpu_usage_seconds_total{{container=\"{}\",namespace=\"{}\",pod=\"{}\"}} {}{ts}\n",
            esc(&c.container),
            esc(&c.ns),
            esc(&c.pod),
            c.cpu_usec as f64 / 1e6
        ));
        let e = pods.entry((c.ns.clone(), c.pod.clone())).or_default();
        e.0 += c.cpu_usec;
        e.1 += c.working_set_bytes;
    }
    out.push_str("# TYPE container_memory_working_set_bytes gauge\n");
    for c in &list {
        out.push_str(&format!(
            "container_memory_working_set_bytes{{container=\"{}\",namespace=\"{}\",pod=\"{}\"}} {}{ts}\n",
            esc(&c.container),
            esc(&c.ns),
            esc(&c.pod),
            c.working_set_bytes
        ));
    }
    out.push_str("# TYPE container_start_time_seconds gauge\n");
    for c in &list {
        out.push_str(&format!(
            "container_start_time_seconds{{container=\"{}\",namespace=\"{}\",pod=\"{}\"}} {}\n",
            esc(&c.container),
            esc(&c.ns),
            esc(&c.pod),
            c.started
        ));
    }
    out.push_str("# TYPE pod_cpu_usage_seconds_total counter\n");
    for ((n, p), (cpu, _)) in &pods {
        out.push_str(&format!(
            "pod_cpu_usage_seconds_total{{namespace=\"{}\",pod=\"{}\"}} {}{ts}\n",
            esc(n),
            esc(p),
            *cpu as f64 / 1e6
        ));
    }
    out.push_str("# TYPE pod_memory_working_set_bytes gauge\n");
    for ((n, p), (_, mem)) in &pods {
        out.push_str(&format!(
            "pod_memory_working_set_bytes{{namespace=\"{}\",pod=\"{}\"}} {mem}{ts}\n",
            esc(n),
            esc(p)
        ));
    }
    out.push_str("# TYPE scrape_error gauge\nscrape_error 0\n");
    out
}

fn node_fs_stats() -> Option<FsStats> {
    ["/var/lib", "/"].iter().find_map(|p| fs_stats(p))
}

fn cadvisor_text(
    list: &[Sample],
    machine_cpus: u64,
    node: &NodeUsage,
    fs: Option<&FsStats>,
) -> String {
    let mut out = format!(
        "# TYPE machine_cpu_cores gauge\nmachine_cpu_cores {machine_cpus}\n# TYPE machine_memory_bytes gauge\nmachine_memory_bytes {}\n",
        node.memory_total_bytes
    );
    out.push_str(&format!(
        "# TYPE container_cpu_usage_seconds_total counter\ncontainer_cpu_usage_seconds_total{{cpu=\"total\",id=\"/\"}} {}\n",
        node.cpu_seconds
    ));
    for c in list {
        out.push_str(&format!(
            "container_cpu_usage_seconds_total{{container=\"{}\",id=\"{}\",namespace=\"{}\",pod=\"{}\"}} {}\n",
            esc(&c.container),
            esc(&c.id),
            esc(&c.ns),
            esc(&c.pod),
            c.cpu_usec as f64 / 1e6
        ));
    }
    out.push_str(&format!(
        "# TYPE container_memory_working_set_bytes gauge\ncontainer_memory_working_set_bytes{{id=\"/\"}} {}\n",
        node.memory_working_set_bytes
    ));
    for c in list {
        out.push_str(&format!(
            "container_memory_working_set_bytes{{container=\"{}\",id=\"{}\",namespace=\"{}\",pod=\"{}\"}} {}\n",
            esc(&c.container),
            esc(&c.id),
            esc(&c.ns),
            esc(&c.pod),
            c.working_set_bytes
        ));
    }
    out.push_str("# TYPE container_memory_usage_bytes gauge\n");
    for c in list {
        out.push_str(&format!(
            "container_memory_usage_bytes{{container=\"{}\",id=\"{}\",namespace=\"{}\",pod=\"{}\"}} {}\n",
            esc(&c.container),
            esc(&c.id),
            esc(&c.ns),
            esc(&c.pod),
            c.mem_bytes
        ));
    }
    out.push_str("# TYPE container_start_time_seconds gauge\n");
    for c in list {
        out.push_str(&format!(
            "container_start_time_seconds{{container=\"{}\",id=\"{}\",namespace=\"{}\",pod=\"{}\"}} {}\n",
            esc(&c.container),
            esc(&c.id),
            esc(&c.ns),
            esc(&c.pod),
            c.started
        ));
    }
    if let Some(st) = fs {
        out.push_str(&format!(
            "# TYPE container_fs_usage_bytes gauge\ncontainer_fs_usage_bytes{{id=\"/\"}} {}\n# TYPE container_fs_limit_bytes gauge\ncontainer_fs_limit_bytes{{id=\"/\"}} {}\n# TYPE container_fs_inodes_total gauge\ncontainer_fs_inodes_total{{id=\"/\"}} {}\n# TYPE container_fs_inodes_free gauge\ncontainer_fs_inodes_free{{id=\"/\"}} {}\n",
            st.used_bytes, st.capacity_bytes, st.inodes, st.inodes_free
        ));
    }
    out.push_str("# TYPE scrape_error gauge\nscrape_error 0\n");
    out
}

async fn cadvisor_metrics<R: Runtime + Clone>(cx: &Ctx<R>) -> String {
    let list = samples(cx).await;
    let machine_cpus = std::thread::available_parallelism()
        .map(|n| n.get() as u64)
        .unwrap_or(1);
    cadvisor_text(&list, machine_cpus, &node_usage(), node_fs_stats().as_ref())
}

fn fs_value(time: &str, st: &FsStats) -> Value {
    json!({
        "time": time,
        "availableBytes": st.available_bytes,
        "capacityBytes": st.capacity_bytes,
        "usedBytes": st.used_bytes,
        "inodesFree": st.inodes_free,
        "inodes": st.inodes,
        "inodesUsed": st.inodes.saturating_sub(st.inodes_free)
    })
}

fn node_fs(time: &str) -> Option<Value> {
    node_fs_stats().map(|st| fs_value(time, &st))
}

async fn stats_summary<R: Runtime + Clone>(cx: &Ctx<R>) -> Value {
    let time = util::now_rfc();
    let usage = node_usage();
    let mut pods: HashMap<(String, String, String), Vec<Value>> = HashMap::new();
    for c in samples(cx).await {
        pods.entry((c.ns, c.pod, c.uid)).or_default().push(json!({
            "name": c.container,
            "startTime": util::rfc3339(c.started),
            "cpu": {"time": time, "usageCoreNanoSeconds": c.cpu_usec * 1000},
            "memory": {"time": time, "workingSetBytes": c.working_set_bytes, "usageBytes": c.mem_bytes}
        }));
    }
    let pods: Vec<Value> = pods
        .into_iter()
        .map(|((n, p, u), cs)| {
            let cpu: u64 = cs
                .iter()
                .map(|c| c["cpu"]["usageCoreNanoSeconds"].as_u64().unwrap_or(0))
                .sum();
            let working_set: u64 = cs
                .iter()
                .map(|c| c["memory"]["workingSetBytes"].as_u64().unwrap_or(0))
                .sum();
            let usage: u64 = cs
                .iter()
                .map(|c| c["memory"]["usageBytes"].as_u64().unwrap_or(0))
                .sum();
            json!({
                "podRef": {"name": p, "namespace": n, "uid": u},
                "cpu": {"time": time, "usageCoreNanoSeconds": cpu},
                "memory": {"time": time, "workingSetBytes": working_set, "usageBytes": usage},
                "containers": cs
            })
        })
        .collect();
    let mut node = json!({
        "nodeName": cx.node,
        "cpu": {"time": time, "usageCoreNanoSeconds": (usage.cpu_seconds * 1e9) as u64},
        "memory": {"time": time, "workingSetBytes": usage.memory_working_set_bytes, "usageBytes": usage.memory_working_set_bytes}
    });
    if let Some(fs) = node_fs(&time) {
        node["fs"] = fs;
    }
    json!({
        "node": node,
        "pods": pods
    })
}

/// Picks the client CA for the kubelet API: the explicit file first, then the
/// extension-apiserver-authentication ConfigMap. When neither answers, nothing
/// is trusted: the cluster CA that verifies the API server may be a different
/// CA whose certificates (serving ones included) must not become client
/// identities with a subject the holder picked. The refresh task installs the
/// CA as soon as a source answers.
async fn initial_client_ca(client: &Client, file: Option<&Path>) -> String {
    client_ca(client, file).await.unwrap_or_default()
}

async fn client_ca(client: &Client, file: Option<&Path>) -> Option<String> {
    if let Some(f) = file {
        return std::fs::read_to_string(f).ok();
    }
    let (code, cm) = client
        .get("/api/v1/namespaces/kube-system/configmaps/extension-apiserver-authentication")
        .await
        .ok()?;
    (code == 200)
        .then(|| s(&cm, "/data/client-ca-file").to_string())
        .filter(|c| !c.is_empty())
}

/// Re-reads the client CA source and rebuilds the TLS acceptor when it
/// rotates, so certificates signed by a revoked CA stop being accepted
/// without an agent restart.
async fn refresh_client_ca(
    client: Arc<Client>,
    file: Option<PathBuf>,
    dir: PathBuf,
    ca: Arc<Mutex<String>>,
    slot: Arc<Mutex<TlsAcceptor>>,
) {
    loop {
        tokio::time::sleep(Duration::from_secs(60)).await;
        let Some(next) = client_ca(&client, file.as_deref())
            .await
            .filter(|c| !c.is_empty())
        else {
            continue;
        };
        let changed = {
            let mut guard = ca.lock().unwrap_or_else(|e| e.into_inner());
            if *guard == next {
                false
            } else {
                *guard = next.clone();
                true
            }
        };
        if !changed {
            continue;
        }
        let certs = std::fs::read_to_string(dir.join("serving.crt")).unwrap_or_default();
        let key = std::fs::read_to_string(dir.join("serving.key")).unwrap_or_default();
        match tls::acceptor_for(&certs, &key, &next) {
            Ok(a) => {
                *slot.lock().unwrap_or_else(|e| e.into_inner()) = a;
                eprintln!("krab-agent: kubelet api client CA rotated, acceptor rebuilt");
            }
            Err(e) => eprintln!("krab-agent: client CA rotation rejected: {e}"),
        }
    }
}

pub fn write_private(path: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let tmp = path.with_extension("tmp");
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)?;
    f.write_all(data)?;
    f.sync_all()?;
    std::fs::rename(&tmp, path)
}

async fn serving_cert(
    client: Arc<Client>,
    dir: PathBuf,
    node: String,
    sans: Vec<String>,
    ca: Arc<Mutex<String>>,
    slot: Arc<Mutex<TlsAcceptor>>,
) {
    serving_cert_with(client, dir, node, sans, ca, slot, csr::serving_request).await;
}

async fn serving_cert_with(
    client: Arc<Client>,
    dir: PathBuf,
    node: String,
    sans: Vec<String>,
    ca: Arc<Mutex<String>>,
    slot: Arc<Mutex<TlsAcceptor>>,
    request: impl Fn(&str, &[String]) -> Result<csr::ServingRequest, krab_tls::Error> + Send,
) {
    let (crt, key) = (dir.join("serving.crt"), dir.join("serving.key"));
    let install = |cert: &str, key_pem: &str| {
        let ca = ca.lock().unwrap_or_else(|e| e.into_inner()).clone();
        match tls::acceptor_for(cert, key_pem, &ca) {
            Ok(a) => {
                *slot.lock().unwrap_or_else(|e| e.into_inner()) = a;
                true
            }
            Err(e) => {
                eprintln!("krab-agent: serving certificate: {e}");
                false
            }
        }
    };
    'renew: loop {
        if let (Ok(c), Ok(k)) = (std::fs::read_to_string(&crt), std::fs::read_to_string(&key))
            && let Some(wait) = CertificateDer::pem_slice_iter(c.as_bytes())
                .next()
                .and_then(Result::ok)
                .and_then(|d| der::validity(d.as_ref()))
                .and_then(|(nb, na)| crate::join::rotation_wait(nb, na, util::now_secs()))
            && install(&c, &k)
        {
            tokio::time::sleep(wait).await;
            continue 'renew;
        }
        loop {
            let req = match (request)(&node, &sans) {
                Ok(req) => req,
                Err(e) => {
                    eprintln!("krab-agent: kubelet-serving request generation: {e}, retrying");
                    tokio::time::sleep(Duration::from_secs(60)).await;
                    continue;
                }
            };
            let name = format!("csr-krab-{node}-{:08x}", util::rand_u64() as u32);
            let body = json!({
                "apiVersion": "certificates.k8s.io/v1",
                "kind": "CertificateSigningRequest",
                "metadata": {"name": name},
                "spec": {
                    "request": b64::encode_std(req.csr_pem.as_bytes()),
                    "signerName": "kubernetes.io/kubelet-serving",
                    "usages": ["digital signature", "key encipherment", "server auth"]
                }
            });
            match client
                .post(
                    "/apis/certificates.k8s.io/v1/certificatesigningrequests",
                    &body,
                )
                .await
            {
                Ok((200 | 201, _)) => eprintln!(
                    "krab-agent: waiting for approval of kubelet-serving certificate request {name}"
                ),
                other => {
                    eprintln!("krab-agent: create certificate request: {other:?}");
                    tokio::time::sleep(Duration::from_secs(30)).await;
                    continue;
                }
            }
            let path = format!("/apis/certificates.k8s.io/v1/certificatesigningrequests/{name}");
            let mut waited = 0u32;
            loop {
                tokio::time::sleep(Duration::from_secs(3)).await;
                waited += 3;
                let Ok((200, csr)) = client.get(&path).await else {
                    continue;
                };
                let cert = s(&csr, "/status/certificate");
                if !cert.is_empty() {
                    if let Some(pem) = util::base64_decode(cert)
                        .and_then(|b| String::from_utf8(b).ok())
                        .filter(|p| install(p, &req.key_pem))
                    {
                        let _ = write_private(&key, req.key_pem.as_bytes());
                        let _ = write_private(&crt, pem.as_bytes());
                        eprintln!("krab-agent: kubelet-serving certificate installed");
                        let _ = client.delete(&path, &json!({})).await;
                        continue 'renew;
                    }
                    break;
                }
                let failed = csr["status"]["conditions"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|c| matches!(s(c, "/type"), "Denied" | "Failed"));
                if failed || waited >= 3600 {
                    break;
                }
            }
            let _ = client.delete(&path, &json!({})).await;
            tokio::time::sleep(Duration::from_secs(60)).await;
        }
    }
}

pub async fn run<R: Runtime + Clone>(
    app: Arc<App<R>>,
    rt: R,
    store: Arc<MemStore>,
    client: Arc<Client>,
    opts: Opts,
) -> Result<(), String> {
    let sans = vec![opts.node_ip.clone(), opts.node_name.clone()];
    let (cert, key) =
        csr::self_signed_serving(&opts.node_name, &sans).map_err(|e| e.to_string())?;
    let ca = initial_client_ca(&client, opts.client_ca.as_deref()).await;
    if let Err(e) = std::fs::create_dir_all(&opts.serving_dir) {
        return Err(format!("serving dir {}: {e}", opts.serving_dir.display()));
    }
    if ca.is_empty() {
        eprintln!(
            "krab-agent: kubelet api client CA unavailable (--client-ca, extension-apiserver-authentication ConfigMap), client certificates are not accepted (bearer tokens only)"
        );
    }
    let acceptor = Arc::new(Mutex::new(
        tls::acceptor_for(&cert, &key, &ca).map_err(|e| e.to_string())?,
    ));
    let ca_slot = Arc::new(Mutex::new(ca));
    tokio::spawn(serving_cert(
        client.clone(),
        opts.serving_dir.clone(),
        opts.node_name.clone(),
        sans,
        ca_slot.clone(),
        acceptor.clone(),
    ));
    tokio::spawn(refresh_client_ca(
        client.clone(),
        opts.client_ca.clone(),
        opts.serving_dir.clone(),
        ca_slot,
        acceptor.clone(),
    ));
    let listener = TcpListener::bind(opts.bind)
        .await
        .map_err(|e| format!("bind {}: {e}", opts.bind))?;
    let bind = listener.local_addr().map_err(|e| e.to_string())?;
    let cx = Arc::new(Ctx {
        app,
        rt,
        store,
        client,
        node: opts.node_name,
        bind,
        cache: Mutex::new(HashMap::new()),
        tokens: Mutex::new(HashMap::new()),
        denials: Denials::default(),
        reviews: tokio::sync::Semaphore::new(REVIEWS),
    });
    let permits = Arc::new(tokio::sync::Semaphore::new(64));
    let per_ip: Arc<Mutex<HashMap<std::net::IpAddr, usize>>> = Arc::new(Mutex::new(HashMap::new()));
    let mut accept_backoff = std::time::Duration::from_millis(50);
    loop {
        let (stream, addr) = match listener.accept().await {
            Ok(v) => {
                accept_backoff = std::time::Duration::from_millis(50);
                v
            }
            Err(e) => {
                eprintln!("krab-agent: kubelet api accept: {e}, retrying in {accept_backoff:?}");
                tokio::time::sleep(accept_backoff).await;
                accept_backoff = (accept_backoff * 2).min(std::time::Duration::from_secs(5));
                continue;
            }
        };
        if let Err(e) = enable_tcp_keepalive(&stream) {
            eprintln!("krab-agent: kubelet api keepalive {addr}: {e}");
        }
        let Ok(permit) = permits.clone().try_acquire_owned() else {
            continue;
        };
        let Some(_slot) = IpSlot::take(&per_ip, addr.ip()) else {
            continue;
        };
        let acceptor = acceptor.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let cx = cx.clone();
        tokio::spawn(async move {
            let (_permit, _slot) = (permit, _slot);
            let Ok(Ok(tls)) =
                tokio::time::timeout(Duration::from_secs(10), acceptor.accept(stream)).await
            else {
                return;
            };
            let peer = identity_from_peer(tls.get_ref().1);
            let svc = hyper::service::service_fn(move |req| {
                let (cx, peer) = (cx.clone(), peer.clone());
                async move { Ok::<_, Infallible>(handle(cx, req, peer).await) }
            });
            let mut b = hyper_util::server::conn::auto::Builder::new(TokioExecutor::new());
            b.http1()
                .timer(TokioTimer::new())
                .header_read_timeout(Duration::from_secs(30));
            let _ = b
                .serve_connection_with_upgrades(TokioIo::new(tls), svc)
                .await;
        });
    }
}

const PER_IP: usize = 16;

struct IpSlot {
    map: Arc<Mutex<HashMap<std::net::IpAddr, usize>>>,
    ip: std::net::IpAddr,
}

impl IpSlot {
    fn take(
        map: &Arc<Mutex<HashMap<std::net::IpAddr, usize>>>,
        ip: std::net::IpAddr,
    ) -> Option<Self> {
        let mut g = map.lock().unwrap_or_else(|e| e.into_inner());
        let n = g.entry(ip).or_insert(0);
        if *n >= PER_IP {
            return None;
        }
        *n += 1;
        Some(Self {
            map: map.clone(),
            ip,
        })
    }
}

impl Drop for IpSlot {
    fn drop(&mut self) {
        let mut g = self.map.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(n) = g.get_mut(&self.ip) {
            *n -= 1;
            if *n == 0 {
                g.remove(&self.ip);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use krab_api::{Config, new_store};
    use krab_runtime::{ContainerInfo, LogOpts, Runtime};
    use std::io;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use tokio::sync::mpsc;

    #[test]
    fn per_ip_slots_are_limited_and_released() {
        let map = Arc::new(Mutex::new(HashMap::new()));
        let ip: std::net::IpAddr = "10.0.0.1".parse().unwrap();
        let held: Vec<_> = (0..PER_IP)
            .map(|_| IpSlot::take(&map, ip).unwrap())
            .collect();
        assert!(IpSlot::take(&map, ip).is_none());
        assert!(IpSlot::take(&map, "10.0.0.2".parse().unwrap()).is_some());
        drop(held);
        assert!(IpSlot::take(&map, ip).is_some());
    }

    #[test]
    fn streaming_endpoints_authorize_like_kubelet() {
        for p in [
            "/exec/d/p/c",
            "/attach/d/p/c",
            "/portForward/d/p",
            "/run/d/p/c",
        ] {
            assert_eq!(request_attributes(p, &Method::GET), ("get", "proxy"), "{p}");
            assert_eq!(
                request_attributes(p, &Method::POST),
                ("create", "proxy"),
                "{p}"
            );
        }
        assert_eq!(
            request_attributes("/containerLogs/d/p/c", &Method::GET),
            ("get", "proxy")
        );
        assert_eq!(request_attributes("/spec", &Method::GET), ("get", "proxy"));
        assert_eq!(
            request_attributes("/pods", &Method::DELETE),
            ("delete", "proxy")
        );
    }

    #[test]
    fn metrics_endpoints_use_nodes_metrics() {
        for path in ["/metrics", "/metrics/resource", "/metrics/cadvisor"] {
            assert_eq!(request_attributes(path, &Method::GET), ("get", "metrics"));
        }
    }

    fn sample(id: &str, cpu_usec: u64, mem_bytes: u64, working_set_bytes: u64) -> Sample {
        Sample {
            id: id.to_string(),
            ns: "default".into(),
            pod: "web-1".into(),
            uid: "u1".into(),
            container: "app".into(),
            cpu_usec,
            mem_bytes,
            working_set_bytes,
            started: 1700000000,
        }
    }

    const NODE_USAGE: NodeUsage = NodeUsage {
        cpu_seconds: 123.5,
        memory_total_bytes: 34_359_738_368,
        memory_working_set_bytes: 2_147_483_648,
    };

    #[test]
    fn cadvisor_text_reports_machine_containers_and_node_fs() {
        let list = vec![
            sample("c1", 2_500_000, 4096, 3072),
            sample("c2", 1_000_000, 2048, 1024),
        ];
        let fs = FsStats {
            capacity_bytes: 1000,
            available_bytes: 300,
            used_bytes: 500,
            inodes: 40,
            inodes_free: 15,
        };
        let body = cadvisor_text(&list, 8, &NODE_USAGE, Some(&fs));
        assert!(body.contains("machine_cpu_cores 8\n"));
        assert!(body.contains("machine_memory_bytes 34359738368\n"));
        assert!(body.contains(
            "container_cpu_usage_seconds_total{container=\"app\",id=\"c1\",namespace=\"default\",pod=\"web-1\"} 2.5\n"
        ));
        assert!(body.contains(
            "container_memory_working_set_bytes{container=\"app\",id=\"c2\",namespace=\"default\",pod=\"web-1\"} 1024\n"
        ));
        assert!(body.contains(
            "container_memory_usage_bytes{container=\"app\",id=\"c2\",namespace=\"default\",pod=\"web-1\"} 2048\n"
        ));
        assert!(body.contains(
            "container_start_time_seconds{container=\"app\",id=\"c1\",namespace=\"default\",pod=\"web-1\"} 1700000000\n"
        ));
        assert!(body.contains("container_fs_usage_bytes{id=\"/\"} 500\n"));
        assert!(body.contains("container_fs_limit_bytes{id=\"/\"} 1000\n"));
        assert!(body.contains("container_fs_inodes_total{id=\"/\"} 40\n"));
        assert!(body.contains("container_fs_inodes_free{id=\"/\"} 15\n"));
        assert!(body.ends_with("# TYPE scrape_error gauge\nscrape_error 0\n"));
    }

    #[test]
    fn cadvisor_text_without_containers_or_fs_stays_valid() {
        let body = cadvisor_text(&[], 2, &NODE_USAGE, None);
        assert!(body.contains("machine_cpu_cores 2\n"));
        assert!(body.contains("container_cpu_usage_seconds_total{cpu=\"total\",id=\"/\"} 123.5\n"));
        assert!(body.contains("container_memory_working_set_bytes{id=\"/\"} 2147483648\n"));
        assert!(!body.contains("container_cpu_usage_seconds_total{container="));
        assert!(!body.contains("container_fs_"));
        assert!(body.ends_with("scrape_error 0\n"));
    }

    #[test]
    fn cadvisor_text_escapes_label_values() {
        let mut s = sample("id\"1", 0, 0, 0);
        s.pod = "p\\1".into();
        s.ns = "d\r1\nx".into();
        let body = cadvisor_text(&[s], 1, &NODE_USAGE, None);
        let needle = "id=\"id\\\"1\",namespace=\"d\\r1\\nx\",pod=\"p\\\\1\"";
        assert_eq!(body.matches(needle).count(), 4);
        assert!(!body.contains("d\r"), "a raw CR must never reach the wire");
    }

    #[test]
    fn head_only_covers_the_readonly_get_endpoints() {
        for segs in [
            ["metrics"].as_slice(),
            ["metrics", "resource"].as_ref(),
            ["metrics", "cadvisor"].as_ref(),
            ["configz"].as_ref(),
            ["stats", "summary"].as_ref(),
            ["pods"].as_ref(),
        ] {
            assert!(head_only(segs).is_some(), "{segs:?} must answer HEAD");
        }
        for segs in [
            [].as_slice(),
            ["exec", "d", "p", "c"].as_ref(),
            ["containerLogs", "d", "p", "c"].as_ref(),
            ["portForward", "d", "p"].as_ref(),
            ["unknown"].as_ref(),
        ] {
            assert!(head_only(segs).is_none(), "{segs:?} must not answer HEAD");
        }
    }

    #[test]
    fn bounded_evicts_the_oldest_entry_instead_of_clearing() {
        let now = Instant::now();
        let mut m: HashMap<String, (Instant, u32)> = HashMap::new();
        for i in 0..CACHE_MAX {
            m.insert(
                format!("k{i}"),
                (
                    now - Duration::from_millis((CACHE_MAX - i) as u64),
                    i as u32,
                ),
            );
        }
        bounded(&mut m, |(t, _)| *t, now, CACHE_TTL);
        assert_eq!(m.len(), CACHE_MAX - 1);
        assert!(!m.contains_key("k0"), "only the oldest entry is evicted");
        assert!(m.contains_key(&format!("k{}", CACHE_MAX - 1)));
    }

    #[test]
    fn bounded_drops_expired_entries_before_evicting_live_ones() {
        let now = Instant::now();
        let mut m: HashMap<String, (Instant, u32)> = HashMap::new();
        for i in 0..CACHE_MAX {
            let expired = i < CACHE_MAX / 2;
            let stamp = if expired {
                now - CACHE_TTL
            } else {
                now - Duration::from_millis(i as u64)
            };
            m.insert(format!("k{i}"), (stamp, i as u32));
        }
        bounded(&mut m, |(t, _)| *t, now, CACHE_TTL);
        assert_eq!(m.len(), CACHE_MAX / 2);
        assert!(
            m.values().all(|(_, v)| *v >= (CACHE_MAX / 2) as u32),
            "no fresh entry may be evicted while expired ones remain"
        );
    }

    #[test]
    fn token_key_is_a_stable_sha256_hex() {
        assert_eq!(
            token_key("a"),
            "ca978112ca1bbdcafac231b39a23dc4da786eff8147c4e72b9807785afee48bb"
        );
        assert_eq!(token_key("a").len(), 64);
        assert_ne!(token_key("a"), token_key("b"));
        assert!(token_key("x").bytes().all(|b| b.is_ascii_hexdigit()));
    }

    #[tokio::test]
    async fn no_client_ca_source_never_falls_back_to_the_cluster_ca() {
        let (_dir, cx, _api) = ctx().await;
        assert!(
            !cx.client.ca_pem().is_empty(),
            "the fixture must carry a cluster CA, the way a joined node does"
        );
        assert_eq!(initial_client_ca(&cx.client, None).await, "");
    }

    #[tokio::test]
    async fn the_extension_config_map_supplies_the_client_ca() {
        let (dir, cx, api) = ctx().await;
        let other = krab_tls::pki::ensure(&dir.path().join("split"), "split", &[]).unwrap();
        assert_ne!(other.ca_cert_pem, cx.client.ca_pem());
        *api.client_ca.lock().unwrap() = Some(other.ca_cert_pem.clone());
        assert_eq!(initial_client_ca(&cx.client, None).await, other.ca_cert_pem);
    }

    #[tokio::test]
    async fn the_client_ca_file_wins_over_the_config_map() {
        let (dir, cx, api) = ctx().await;
        let other = krab_tls::pki::ensure(&dir.path().join("split"), "split", &[]).unwrap();
        *api.client_ca.lock().unwrap() = Some(other.ca_cert_pem);
        let file = dir.path().join("client-ca.pem");
        std::fs::write(&file, cx.client.ca_pem()).unwrap();
        assert_eq!(
            initial_client_ca(&cx.client, Some(&file)).await,
            std::fs::read_to_string(&file).unwrap()
        );
    }

    #[derive(Clone)]
    struct Rt;

    impl Runtime for Rt {
        fn name(&self) -> &str {
            "fake"
        }
        async fn list(&self) -> io::Result<Vec<ContainerInfo>> {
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
        posts: Arc<AtomicUsize>,
        fail: Arc<AtomicBool>,
        client_ca: Arc<Mutex<Option<String>>>,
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

    async fn handle_token_api(
        api: Api,
        req: hyper::Request<hyper::body::Incoming>,
    ) -> std::io::Result<hyper::Response<http_body_util::Full<bytes::Bytes>>> {
        use http_body_util::BodyExt;
        let is_ca_request = req.method() == hyper::Method::GET
            && req.uri().path()
                == "/api/v1/namespaces/kube-system/configmaps/extension-apiserver-authentication";
        let mut body = Vec::new();
        if let Ok(collected) = req.into_body().collect().await {
            use bytes::Buf;
            let mut buf = collected.aggregate();
            body.resize(buf.remaining(), 0);
            buf.copy_to_slice(&mut body);
        }
        if is_ca_request {
            return match api
                .client_ca
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
            {
                Some(ca) => Ok(json_response(200, &json!({"data": {"client-ca-file": ca}}))),
                None => Ok(json_response(404, &json!({"kind": "Status", "code": 404}))),
            };
        }
        api.posts.fetch_add(1, Ordering::SeqCst);
        if api.fail.load(Ordering::SeqCst) {
            return Ok(json_response(503, &json!({"kind": "Status", "code": 503})));
        }
        let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
        let out = if body["spec"]["token"] == "good" {
            json!({"status": {"authenticated": true, "user": {"username": "alice", "groups": ["dev"]}}})
        } else {
            json!({"status": {"authenticated": false}})
        };
        Ok(json_response(201, &out))
    }

    async fn serve_token_api(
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
                    async move { handle_token_api(api, req).await }
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(io, svc)
                    .await;
            });
        }
    }

    async fn ctx() -> (tempfile::TempDir, Arc<Ctx<Rt>>, Api) {
        let dir = tempfile::tempdir().unwrap();
        let pki = krab_tls::pki::ensure(dir.path(), "agent", &[]).unwrap();
        let acceptor = krab_tls::tls::acceptor(&pki).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let api = Api {
            posts: Arc::new(AtomicUsize::new(0)),
            fail: Arc::new(AtomicBool::new(false)),
            client_ca: Arc::new(Mutex::new(None)),
        };
        tokio::spawn(serve_token_api(listener, acceptor, api.clone()));
        std::fs::write(dir.path().join("ca-test.pem"), pki.ca_cert_pem.as_bytes()).unwrap();
        let kc = format!(
            "apiVersion: v1\nclusters:\n- cluster:\n    certificate-authority: ca-test.pem\n    server: https://127.0.0.1:{}\n  name: k\ncontexts:\n- context:\n    cluster: k\n    user: u\n  name: k\ncurrent-context: k\nkind: Config\nusers:\n- name: u\n  user:\n    token: test\n",
            port
        );
        std::fs::write(dir.path().join("kc"), kc).unwrap();
        let client = Arc::new(Client::from_kubeconfig(&dir.path().join("kc")).unwrap());
        let cfg = Config::default();
        let store = new_store(&cfg);
        let app = App::new(cfg, Rt, store.clone());
        let cx = Arc::new(Ctx {
            app,
            rt: Rt,
            store,
            client,
            node: "n1".into(),
            bind: "127.0.0.1:0".parse().unwrap(),
            cache: Mutex::new(HashMap::new()),
            tokens: Mutex::new(HashMap::new()),
            denials: Denials::default(),
            reviews: tokio::sync::Semaphore::new(REVIEWS),
        });
        (dir, cx, api)
    }

    #[test]
    fn denials_expire_after_the_denial_ttl() {
        let d = Denials::default();
        let key = token_key("bad");
        let base = Instant::now();
        assert!(!d.denied(&key, base));
        d.deny(key.clone(), base);
        assert!(d.denied(&key, base + Duration::from_secs(119)));
        assert!(!d.denied(&key, base + DENIAL_TTL));
        assert!(!d.denied(&token_key("other"), base + Duration::from_secs(119)));
    }

    #[tokio::test]
    async fn a_denied_token_is_reviewed_once_within_the_denial_window() {
        let (_dir, cx, api) = ctx().await;
        assert_eq!(cx.token_identity("bad").await, None);
        assert_eq!(api.posts.load(Ordering::SeqCst), 1);
        assert_eq!(cx.token_identity("bad").await, None);
        assert_eq!(cx.token_identity("bad").await, None);
        assert_eq!(
            api.posts.load(Ordering::SeqCst),
            1,
            "a definitive denial serves the cache, not a new TokenReview"
        );
    }

    #[tokio::test]
    async fn a_failed_review_is_not_remembered() {
        let (_dir, cx, api) = ctx().await;
        api.fail.store(true, Ordering::SeqCst);
        assert_eq!(cx.token_identity("good").await, None);
        assert_eq!(api.posts.load(Ordering::SeqCst), 1);
        api.fail.store(false, Ordering::SeqCst);
        assert_eq!(
            cx.token_identity("good").await.map(|i| i.user),
            Some("alice".into())
        );
        assert_eq!(
            api.posts.load(Ordering::SeqCst),
            2,
            "a transient failure must not turn into a cached denial"
        );
    }

    #[tokio::test]
    async fn replayed_denials_cannot_evict_a_cached_identity() {
        let (_dir, cx, _api) = ctx().await;
        let id = Identity {
            user: "alice".into(),
            groups: vec!["dev".into()],
        };
        cx.tokens
            .lock()
            .unwrap()
            .insert(token_key("good"), (Instant::now(), Some(id.clone())));
        for i in 0..=CACHE_MAX {
            cx.denials.deny(format!("replay-{i}"), Instant::now());
        }
        assert_eq!(
            cx.tokens
                .lock()
                .unwrap()
                .get(&token_key("good"))
                .map(|(_, v)| v.clone()),
            Some(Some(id.clone())),
            "a denial flood must not clear the identity cache"
        );
        assert_eq!(cx.token_identity("good").await, Some(id));
        assert!(
            cx.denials
                .denied(&format!("replay-{CACHE_MAX}"), Instant::now())
        );
        assert!(
            !cx.denials.denied("replay-0", Instant::now()),
            "the denial table bounds its own memory, not the identity cache"
        );
    }

    #[tokio::test]
    async fn an_authenticated_token_keeps_its_cached_identity() {
        let (_dir, cx, api) = ctx().await;
        assert_eq!(
            cx.token_identity("good").await.map(|i| i.user),
            Some("alice".into())
        );
        assert_eq!(
            cx.token_identity("good").await.map(|i| i.user),
            Some("alice".into())
        );
        assert_eq!(api.posts.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn fs_value_carries_the_summary_api_fields() {
        let st = FsStats {
            capacity_bytes: 1000,
            available_bytes: 300,
            used_bytes: 500,
            inodes: 40,
            inodes_free: 15,
        };
        let v = fs_value("t", &st);
        assert_eq!(v["capacityBytes"], 1000);
        assert_eq!(v["availableBytes"], 300);
        assert_eq!(v["usedBytes"], 500);
        assert_eq!(v["inodes"], 40);
        assert_eq!(v["inodesFree"], 15);
        assert_eq!(v["inodesUsed"], 25);
        assert_eq!(v["time"], "t");
    }

    #[test]
    fn node_fs_reports_the_real_node_filesystem() {
        let v = node_fs("t").expect("/ is statvfs-readable");
        assert!(v["capacityBytes"].as_u64().unwrap() > 0);
        assert!(v["availableBytes"].as_u64().unwrap() <= v["capacityBytes"].as_u64().unwrap());
        assert!(v["usedBytes"].as_u64().unwrap() <= v["capacityBytes"].as_u64().unwrap());
        assert_eq!(
            v["inodes"].as_u64().unwrap(),
            v["inodesFree"].as_u64().unwrap() + v["inodesUsed"].as_u64().unwrap()
        );
    }

    #[derive(Clone)]
    struct CsrApi {
        posts: tokio::sync::watch::Sender<usize>,
        deletes: tokio::sync::watch::Sender<usize>,
        cert_pem: Arc<String>,
    }

    async fn handle_csr_api(
        api: CsrApi,
        req: hyper::Request<hyper::body::Incoming>,
    ) -> std::io::Result<hyper::Response<http_body_util::Full<bytes::Bytes>>> {
        use http_body_util::BodyExt;
        let method = req.method().clone();
        let path = req.uri().path().to_string();
        let _ = req.into_body().collect().await;
        let base = "/apis/certificates.k8s.io/v1/certificatesigningrequests";
        if method == Method::POST && path == base {
            api.posts.send_modify(|n| *n += 1);
            return Ok(json_response(201, &json!({})));
        }
        if path.starts_with(&format!("{base}/")) {
            if method == Method::GET {
                return Ok(json_response(
                    200,
                    &json!({"status": {"certificate": b64::encode_std(api.cert_pem.as_bytes())}}),
                ));
            }
            if method == Method::DELETE {
                api.deletes.send_modify(|n| *n += 1);
                return Ok(json_response(200, &json!({})));
            }
        }
        Ok(json_response(404, &json!({"kind": "Status"})))
    }

    async fn serve_csr_api(
        listener: tokio::net::TcpListener,
        acceptor: tokio_rustls::TlsAcceptor,
        api: CsrApi,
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
                    async move { handle_csr_api(api, req).await }
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(io, svc)
                    .await;
            });
        }
    }

    #[tokio::test]
    async fn serving_cert_retries_after_failed_request_generation() {
        let dir = tempfile::tempdir().unwrap();
        let pki = krab_tls::pki::ensure(dir.path(), "agent", &[]).unwrap();
        let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
        let mut params =
            rcgen::CertificateParams::new(vec!["10.0.0.5".to_string(), "n1".to_string()]).unwrap();
        let mut dn = rcgen::DistinguishedName::new();
        dn.push(rcgen::DnType::CommonName, "system:node:n1");
        dn.push(rcgen::DnType::OrganizationName, "system:nodes");
        params.distinguished_name = dn;
        let csr_pem = params.serialize_request(&key).unwrap().pem().unwrap();
        let ca_key =
            rcgen::KeyPair::from_pem(&std::fs::read_to_string(dir.path().join("ca.key")).unwrap())
                .unwrap();
        let mut ca_params = rcgen::CertificateParams::default();
        ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        let cert_pem = params
            .signed_by(&key, &rcgen::Issuer::new(ca_params, ca_key))
            .unwrap()
            .pem();
        let api = CsrApi {
            posts: tokio::sync::watch::channel(0).0,
            deletes: tokio::sync::watch::channel(0).0,
            cert_pem: Arc::new(cert_pem),
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(serve_csr_api(
            listener,
            krab_tls::tls::acceptor(&pki).unwrap(),
            api.clone(),
        ));
        std::fs::write(dir.path().join("ca-test.pem"), pki.ca_cert_pem.as_bytes()).unwrap();
        let kc = format!(
            "apiVersion: v1\nclusters:\n- cluster:\n    certificate-authority: ca-test.pem\n    server: https://127.0.0.1:{}\n  name: k\ncontexts:\n- context:\n    cluster: k\n    user: u\n  name: k\ncurrent-context: k\nkind: Config\nusers:\n- name: u\n  user:\n    token: test\n",
            port
        );
        std::fs::write(dir.path().join("kc"), kc).unwrap();
        let client = Arc::new(Client::from_kubeconfig(&dir.path().join("kc")).unwrap());
        let serving = dir.path().join("serving");
        std::fs::create_dir(&serving).unwrap();
        let parts = Arc::new((key.serialize_pem(), csr_pem));
        let tries = Arc::new(AtomicUsize::new(0));
        let first_failure = Arc::new(tokio::sync::Notify::new());
        let (want, tries2, failed) = (parts.clone(), tries.clone(), first_failure.clone());
        let task = tokio::spawn(serving_cert_with(
            client,
            serving.clone(),
            "n1".into(),
            vec!["10.0.0.5".into(), "n1".into()],
            Arc::new(Mutex::new(pki.ca_cert_pem.clone())),
            Arc::new(Mutex::new(krab_tls::tls::acceptor(&pki).unwrap())),
            move |_node, _sans| {
                if tries2.fetch_add(1, Ordering::SeqCst) == 0 {
                    failed.notify_one();
                    return Err(krab_tls::Error::Token("injected generation failure"));
                }
                Ok(csr::ServingRequest {
                    key_pem: want.0.clone(),
                    csr_pem: want.1.clone(),
                })
            },
        ));
        tokio::time::timeout(Duration::from_secs(5), first_failure.notified())
            .await
            .expect("the first request generation must fail");
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(61)).await;
        tokio::time::resume();

        let mut deletes = api.deletes.subscribe();
        tokio::time::timeout(
            Duration::from_secs(15),
            deletes.wait_for(|count| *count > 0),
        )
        .await
        .expect("the retried request must install the approved certificate and delete the CSR")
        .unwrap();
        task.abort();

        assert_eq!(*api.posts.subscribe().borrow(), 1);
        assert_eq!(tries.load(Ordering::SeqCst), 2);
        assert_eq!(
            std::fs::read_to_string(serving.join("serving.crt")).unwrap(),
            *api.cert_pem
        );
        assert_eq!(
            std::fs::read_to_string(serving.join("serving.key")).unwrap(),
            parts.0
        );
    }
}
