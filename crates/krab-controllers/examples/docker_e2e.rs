use krab_controllers::{Config, run_with, util};
use krab_runtime::docker::Docker;
use krab_runtime::{Runtime, is_managed};
use krab_store::MemStore;
use serde_json::json;
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

const NODE: &str = "krab-e2e";

async fn wait_for<F, Fut>(what: &str, secs: u64, mut f: F) -> bool
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let t = Instant::now();
    while t.elapsed() < Duration::from_secs(secs) {
        if f().await {
            println!("ok   {what} ({}s)", t.elapsed().as_secs());
            return true;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    println!("FAIL {what} (timeout {secs}s)");
    false
}

async fn ours(rt: &Docker) -> Vec<krab_runtime::ContainerInfo> {
    rt.list()
        .await
        .unwrap_or_default()
        .into_iter()
        .filter(|c| is_managed(c) && c.labels.get("krab.io/node").map(String::as_str) == Some(NODE))
        .collect()
}

async fn network_exists(sock: &str) -> bool {
    let out = Command::new("curl")
        .args([
            "-s",
            "-o",
            "/dev/null",
            "-w",
            "%{http_code}",
            "--unix-socket",
            sock,
            "http://docker/networks/krab",
        ])
        .output();
    out.map(|o| o.stdout == b"200").unwrap_or(false)
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let sock = std::env::var("DOCKER_SOCK").unwrap_or_else(|_| "/var/run/docker.sock".into());
    if network_exists(&sock).await {
        println!("FAIL network krab already exists, refusing to run");
        std::process::exit(2);
    }
    let rt = Arc::new(Docker::new(sock.clone()));
    let store = MemStore::new(8 << 20, 4096);
    let mut cfg = Config::new(NODE);
    cfg.resync = Duration::from_secs(2);
    cfg.volume_root = std::env::temp_dir().join("krab-e2e-volumes");
    util::create(
        &store,
        "deployments/default/web",
        json!({
            "apiVersion": "apps/v1", "kind": "Deployment",
            "metadata": {"name": "web", "namespace": "default"},
            "spec": {
                "replicas": 2,
                "selector": {"matchLabels": {"app": "krab-e2e-web"}},
                "template": {
                    "metadata": {"labels": {"app": "krab-e2e-web"}},
                    "spec": {"containers": [{
                        "name": "nginx", "image": "nginx:alpine",
                        "ports": [{"name": "http", "containerPort": 80}],
                        "resources": {"limits": {"memory": "64Mi", "cpu": "250m"}},
                        "readinessProbe": {"httpGet": {"path": "/", "port": "http"}, "periodSeconds": 2}
                    }]}
                }
            }
        }),
    );
    util::create(
        &store,
        "services/default/web",
        json!({
            "apiVersion": "v1", "kind": "Service",
            "metadata": {"name": "web", "namespace": "default"},
            "spec": {"selector": {"app": "krab-e2e-web"}, "ports": [{"name": "http", "port": 80, "targetPort": "http"}]}
        }),
    );
    let task = tokio::spawn(run_with(store.clone(), rt.clone(), cfg));
    let mut ok = true;
    ok &= wait_for("deployment 2/2 available", 180, || async {
        util::get(&store, "deployments/default/web")
            .is_some_and(|d| d["status"]["availableReplicas"] == 2)
    })
    .await;
    let running = ours(&rt)
        .await
        .into_iter()
        .filter(|c| c.state == "running")
        .collect::<Vec<_>>();
    println!(
        "containers: {:?}",
        running.iter().map(|c| (&c.name, &c.ip)).collect::<Vec<_>>()
    );
    ok &= running.len() == 2
        && running
            .iter()
            .all(|c| c.name.starts_with("krab_default_web-"));
    ok &= wait_for("endpoints have 2 ready addresses", 30, || async {
        util::get(&store, "endpoints/default/web").is_some_and(|e| {
            e["subsets"][0]["addresses"]
                .as_array()
                .is_some_and(|a| a.len() == 2)
        })
    })
    .await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    if let Some(c) = running.first() {
        for host in ["web", "web.default.svc.cluster.local", "web.default"] {
            let cmd: Vec<String> = ["wget", "-qO-", "-T", "5", &format!("http://{host}/")]
                .iter()
                .map(|s| s.to_string())
                .collect();
            let res = rt.exec_run(&c.id, &cmd).await;
            let pass =
                matches!(&res, Ok((0, out)) if String::from_utf8_lossy(out).contains("nginx"));
            println!(
                "{} exec {} -> http://{host}/",
                if pass { "ok  " } else { "FAIL" },
                c.name
            );
            ok &= pass;
        }
        let env = rt
            .exec_run(
                &c.id,
                &[
                    "sh".into(),
                    "-c".into(),
                    "echo $WEB_SERVICE_HOST:$WEB_SERVICE_PORT".into(),
                ],
            )
            .await;
        let env = env
            .map(|(_, o)| String::from_utf8_lossy(&o).trim().to_string())
            .unwrap_or_default();
        println!(
            "{} env WEB_SERVICE_HOST:PORT={env}",
            if env == "web.default.svc.cluster.local:80" {
                "ok  "
            } else {
                "FAIL"
            }
        );
    }
    let probe = Command::new("docker")
        .args([
            "run",
            "--rm",
            "--network",
            "krab",
            "--label",
            "krab.io/managed=true",
            "--name",
            "krab_e2e_probe",
            "busybox:1.36",
            "wget",
            "-qO-",
            "-T",
            "5",
            "http://web/",
        ])
        .output();
    let pass = probe
        .as_ref()
        .is_ok_and(|o| o.status.success() && String::from_utf8_lossy(&o.stdout).contains("nginx"));
    println!(
        "{} docker run --network krab busybox wget http://web/",
        if pass { "ok  " } else { "FAIL" }
    );
    ok &= pass;
    util::delete(&store, "deployments/default/web");
    ok &= wait_for(
        "no krab_* containers after deleting deployment",
        90,
        || async { ours(&rt).await.is_empty() },
    )
    .await;
    ok &= wait_for("no pods and replicasets left", 30, || async {
        util::list(&store, "pods/").is_empty() && util::list(&store, "replicasets/").is_empty()
    })
    .await;
    ok &= wait_for("network krab removed", 30, || async {
        !network_exists(&sock).await
    })
    .await;
    let events: Vec<String> = util::list(&store, "events/")
        .into_iter()
        .map(|(_, e)| e["reason"].as_str().unwrap_or("").to_string())
        .collect();
    let mut uniq = events.clone();
    uniq.sort();
    uniq.dedup();
    println!("event reasons: {uniq:?}");
    task.abort();
    for c in ours(&rt).await {
        let _ = rt.remove(&c.id, true).await;
    }
    let _ = rt.remove_network("krab").await;
    let _ = std::fs::remove_dir_all(std::env::temp_dir().join("krab-e2e-volumes"));
    println!("{}", if ok { "E2E PASS" } else { "E2E FAIL" });
    std::process::exit(if ok { 0 } else { 1 });
}
