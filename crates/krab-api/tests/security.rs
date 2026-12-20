use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::Request;
use hyper_util::rt::TokioIo;
use krab_api::{App, Authn, Config, new_store, serve};
use krab_runtime::{ContainerInfo, LogOpts, Runtime};
use krab_tls::tokens::StaticTokens;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;

const DOCK_ID: &str = "abcdef0123456789abcdef0123456789";

#[derive(Clone, Default)]
struct Fake {
    extra: Arc<Mutex<Vec<ContainerInfo>>>,
    logged: Arc<Mutex<Vec<String>>>,
}

impl Runtime for Fake {
    fn name(&self) -> &str {
        "fake"
    }

    async fn list(&self) -> io::Result<Vec<ContainerInfo>> {
        let mut out = vec![ContainerInfo {
            id: DOCK_ID.into(),
            name: "dock1".into(),
            image: "busybox".into(),
            state: "running".into(),
            ..Default::default()
        }];
        out.extend(self.extra.lock().unwrap().iter().cloned());
        Ok(out)
    }

    async fn inspect(&self, _: &mut ContainerInfo) -> io::Result<()> {
        Ok(())
    }

    async fn logs(&self, info: &ContainerInfo, _: &LogOpts) -> io::Result<mpsc::Receiver<Bytes>> {
        self.logged.lock().unwrap().push(info.id.clone());
        let (tx, rx) = mpsc::channel(1);
        let _ = tx.send(Bytes::from_static(b"hello\n")).await;
        Ok(rx)
    }
}

async fn start_with(fake: Fake, allow: Vec<PathBuf>, auth: Option<Authn>) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let cfg = Config {
        listen: addr.to_string(),
        poll_interval: Duration::from_millis(50),
        allow_host_paths: Arc::new(allow),
        ..Default::default()
    };
    let store = new_store(&cfg);
    tokio::spawn(serve(App::with_auth(cfg, fake, store, auth), listener));
    addr
}

async fn start_with_caps(caps: Vec<String>) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let cfg = Config {
        listen: addr.to_string(),
        poll_interval: Duration::from_millis(50),
        allow_caps: Arc::new(caps),
        ..Default::default()
    };
    let store = new_store(&cfg);
    tokio::spawn(serve(
        App::with_auth(cfg, Fake::default(), store, None),
        listener,
    ));
    addr
}

async fn start() -> SocketAddr {
    start_with(Fake::default(), Vec::new(), None).await
}

async fn req(
    addr: SocketAddr,
    method: &str,
    path: &str,
    ctype: &str,
    body: &str,
    extra: &[(&str, &str)],
) -> (u16, Value) {
    let stream = TcpStream::connect(addr).await.unwrap();
    let (mut tx, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .unwrap();
    tokio::spawn(conn);
    let mut b = Request::builder()
        .method(method)
        .uri(path)
        .header("host", "x");
    if !ctype.is_empty() {
        b = b.header("content-type", ctype);
    }
    for (k, v) in extra {
        b = b.header(*k, *v);
    }
    let r = tx
        .send_request(b.body(Full::new(Bytes::from(body.to_string()))).unwrap())
        .await
        .unwrap();
    let code = r.status().as_u16();
    let b = r.into_body().collect().await.unwrap().to_bytes();
    let v = serde_json::from_slice(&b)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&b).into_owned()));
    (code, v)
}

async fn call(addr: SocketAddr, method: &str, path: &str, ctype: &str, body: &str) -> (u16, Value) {
    req(addr, method, path, ctype, body, &[]).await
}

async fn alive(addr: SocketAddr) {
    assert_eq!(call(addr, "GET", "/healthz", "", "").await.0, 200);
}

const J: &str = "application/json";
const MP: &str = "application/merge-patch+json";
const JP: &str = "application/json-patch+json";

fn pod(name: &str, spec: Value) -> String {
    json!({"apiVersion": "v1", "kind": "Pod", "metadata": {"name": name}, "spec": spec}).to_string()
}

fn nginx(extra: Value) -> Value {
    let mut c = json!({"name": "c", "image": "nginx"});
    if let (Some(c), Some(e)) = (c.as_object_mut(), extra.as_object()) {
        for (k, v) in e {
            c.insert(k.clone(), v.clone());
        }
    }
    c
}

#[tokio::test]
async fn panic_paths_return_4xx() {
    let addr = start().await;
    let mut s = TcpStream::connect(addr).await.unwrap();
    s.write_all(b"GET /healthz?x=%a\xc3\xa9 HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut buf = vec![0u8; 512];
    let n = tokio::time::timeout(Duration::from_secs(5), s.read(&mut buf))
        .await
        .unwrap()
        .unwrap();
    assert!(String::from_utf8_lossy(&buf[..n]).starts_with("HTTP/1.1 "));
    alive(addr).await;
    assert_eq!(
        call(addr, "GET", "/api/v1/pods?labelSelector=%aé%", "", "")
            .await
            .0,
        200
    );
    for body in ["[]", "1", "\"x\""] {
        let (c, v) = call(
            addr,
            "POST",
            "/apis/authorization.k8s.io/v1/selfsubjectaccessreviews",
            J,
            body,
        )
        .await;
        assert_eq!((c, &v["status"]["allowed"]), (201, &json!(true)));
    }
    alive(addr).await;
    let cm = "/api/v1/namespaces/default/configmaps";
    assert_eq!(
        call(addr, "POST", cm, J, r#"{"metadata":{"name":"a"}}"#)
            .await
            .0,
        201
    );
    for ops in [
        r#"[{"op":"replace","path":"","value":1}]"#,
        r#"[{"op":"add","path":"","value":[]}]"#,
    ] {
        let (c, _) = call(addr, "PATCH", &format!("{cm}/a"), JP, ops).await;
        assert_eq!(c, 422, "{ops}");
    }
    alive(addr).await;
    let (c, _) = call(
        addr,
        "POST",
        "/api/v1/namespaces/default/services",
        J,
        r#"{"metadata":{"name":"np"},"spec":{"type":"NodePort","ports":["x"]}}"#,
    )
    .await;
    assert_eq!(c, 422);
    alive(addr).await;
    let rs = json!({"metadata": {"name": "r"}, "spec": {"selector": {"matchLabels": {"a": "b"}}, "template": {"metadata": {"labels": {"a": "b"}}, "spec": {"containers": [nginx(json!({}))]}}}}).to_string();
    for (plural, body) in [("replicasets", &rs), ("deployments", &rs)] {
        let base = format!("/apis/apps/v1/namespaces/default/{plural}");
        assert_eq!(call(addr, "POST", &base, J, body).await.0, 201);
        let (c, _) = call(
            addr,
            "PATCH",
            &format!("{base}/r/status"),
            MP,
            r#"{"status":"x"}"#,
        )
        .await;
        assert_eq!(c, 422, "{plural} status");
        let (c, _) = call(addr, "PATCH", &format!("{base}/r"), MP, r#"{"status":"x"}"#).await;
        assert_eq!(c, 200, "{plural} main status is ignored");
        for patch in [
            r#"{"metadata":{"annotations":"x"}}"#,
            r#"{"metadata":{"labels":{"a":1}}}"#,
            r#"{"spec":"x"}"#,
            r#"{"spec":{"selector":{"matchLabels":"x"}}}"#,
            r#"{"spec":{"template":{"metadata":{"labels":"x"}}}}"#,
        ] {
            let (c, _) = call(addr, "PATCH", &format!("{base}/r"), MP, patch).await;
            assert_eq!(c, 422, "{plural} main {patch}");
        }
        let (_, v) = call(addr, "GET", &format!("{base}/r"), "", "").await;
        assert!(v["metadata"]["annotations"].is_null() || v["metadata"]["annotations"].is_object());
        assert!(v["spec"].is_object() && v["status"].is_object());
    }
    let (c, _) = call(
        addr,
        "POST",
        "/apis/coordination.k8s.io/v1/namespaces/kube-node-lease/leases",
        J,
        r#"{"metadata":{"name":"n"},"spec":"x"}"#,
    )
    .await;
    assert_eq!(c, 422);
    alive(addr).await;
}

#[tokio::test]
async fn admission_rejects_host_access() {
    let dir = std::env::temp_dir().join(format!("krab-adm-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("data")).unwrap();
    let addr = start_with(Fake::default(), vec![dir.clone()], None).await;
    let pods = "/api/v1/namespaces/default/pods";
    let c = nginx(json!({}));
    let host =
        |p: &str| json!({"containers": [c], "volumes": [{"name": "h", "hostPath": {"path": p}}]});
    for (name, spec) in [
        ("root", host("/")),
        ("sock", host("/var/run/docker.sock")),
        ("sock2", host(&format!("{}/docker.sock", dir.display()))),
        ("etc", host("/etc")),
        ("escape", host(&format!("{}/data/../../x", dir.display()))),
        (
            "priv",
            json!({"containers": [nginx(json!({"securityContext": {"privileged": true}}))]}),
        ),
        (
            "caps",
            json!({"containers": [nginx(json!({"securityContext": {"capabilities": {"add": ["SYS_ADMIN"]}}}))]}),
        ),
        ("net", json!({"hostNetwork": true, "containers": [c]})),
        ("pid", json!({"hostPID": true, "containers": [c]})),
        ("ipc", json!({"hostIPC": true, "containers": [c]})),
    ] {
        let (code, v) = call(addr, "POST", pods, J, &pod(name, spec)).await;
        assert_eq!(
            (code, v["reason"].as_str()),
            (403, Some("Forbidden")),
            "{name}: {v}"
        );
    }
    let ok = host(&format!("{}/data", dir.display()));
    assert_eq!(call(addr, "POST", pods, J, &pod("ok", ok)).await.0, 201);
    let (code, _) = call(
        addr,
        "PATCH",
        &format!("{pods}/ok"),
        JP,
        r#"[{"op":"replace","path":"/spec/volumes/0/hostPath/path","value":"/"}]"#,
    )
    .await;
    assert_eq!(code, 403);
    let dep = json!({"metadata": {"name": "d"}, "spec": {"selector": {"matchLabels": {"a": "b"}}, "template": {"metadata": {"labels": {"a": "b"}}, "spec": host("/")}}}).to_string();
    let (code, _) = call(
        addr,
        "POST",
        "/apis/apps/v1/namespaces/default/deployments",
        J,
        &dep,
    )
    .await;
    assert_eq!(code, 403);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn admission_allows_only_listed_capabilities() {
    let addr = start_with_caps(vec!["SYS_PTRACE".into()]).await;
    let pods = "/api/v1/namespaces/default/pods";
    let with_caps =
        |list: Value| nginx(json!({"securityContext": {"capabilities": {"add": list}}}));
    assert_eq!(
        call(
            addr,
            "POST",
            pods,
            J,
            &pod(
                "ptrace",
                json!({"containers": [with_caps(json!(["cap_sys_ptrace"]))]})
            )
        )
        .await
        .0,
        201
    );
    let (code, v) = call(
        addr,
        "POST",
        pods,
        J,
        &pod(
            "admin",
            json!({"containers": [with_caps(json!(["SYS_ADMIN"]))]}),
        ),
    )
    .await;
    assert_eq!(
        (code, v["reason"].as_str()),
        (403, Some("Forbidden")),
        "{v}"
    );
    assert!(
        v["message"]
            .as_str()
            .is_some_and(|m| m.contains("SYS_ADMIN") && m.contains("--allow-capability")),
        "{v}"
    );
    let eph = pod(
        "eph",
        json!({"containers": [nginx(json!({}))], "ephemeralContainers": [nginx(json!({
            "name": "dbg",
            "targetContainerName": "c",
            "securityContext": {"capabilities": {"add": ["NET_ADMIN"]}}
        }))]}),
    );
    let (code, v) = call(addr, "POST", pods, J, &eph).await;
    assert_eq!(
        (code, v["reason"].as_str()),
        (403, Some("Forbidden")),
        "{v}"
    );
}

#[tokio::test]
async fn volume_paths_are_validated() {
    let addr = start().await;
    let cms = "/api/v1/namespaces/default/configmaps";
    for key in ["/etc/x", "..", "a/b", "../../x"] {
        let body = json!({"metadata": {"name": "bad"}, "data": {key: "x"}}).to_string();
        assert_eq!(call(addr, "POST", cms, J, &body).await.0, 422, "{key}");
        let secret = json!({"metadata": {"name": "bad"}, "stringData": {key: "x"}}).to_string();
        let (c, _) = call(
            addr,
            "POST",
            "/api/v1/namespaces/default/secrets",
            J,
            &secret,
        )
        .await;
        assert_eq!(c, 422, "secret {key}");
    }
    let pods = "/api/v1/namespaces/default/pods";
    let m = |vm: Value| nginx(json!({"volumeMounts": [vm]}));
    for (name, spec) in [
        (
            "item-abs",
            json!({"containers": [nginx(json!({}))], "volumes": [{"name": "c", "configMap": {"name": "x", "items": [{"key": "k", "path": "/etc/x"}]}}]}),
        ),
        (
            "item-dots",
            json!({"containers": [nginx(json!({}))], "volumes": [{"name": "c", "secret": {"secretName": "x", "items": [{"key": "k", "path": "a/../../x"}]}}]}),
        ),
        (
            "vol-root",
            json!({"containers": [nginx(json!({}))], "volumes": [{"name": "/", "emptyDir": {}}]}),
        ),
        (
            "vol-dots",
            json!({"containers": [nginx(json!({}))], "volumes": [{"name": "../../etc", "configMap": {"name": "x"}}]}),
        ),
        (
            "vol-unknown",
            json!({"containers": [nginx(json!({}))], "volumes": [{"name": "n", "nfs": {"server": "x"}}]}),
        ),
        (
            "mode",
            json!({"containers": [nginx(json!({}))], "volumes": [{"name": "c", "configMap": {"name": "x", "defaultMode": 0o4755}}]}),
        ),
        (
            "subpath-abs",
            json!({"containers": [m(json!({"name": "e", "mountPath": "/m", "subPath": "/etc"}))], "volumes": [{"name": "e", "emptyDir": {}}]}),
        ),
        (
            "subpath-dots",
            json!({"containers": [m(json!({"name": "e", "mountPath": "/m", "subPath": "../x"}))], "volumes": [{"name": "e", "emptyDir": {}}]}),
        ),
        (
            "mount-colon",
            json!({"containers": [m(json!({"name": "e", "mountPath": "/x:z"}))], "volumes": [{"name": "e", "emptyDir": {}}]}),
        ),
        (
            "port",
            json!({"containers": [nginx(json!({"ports": [{"containerPort": 65616}]}))]}),
        ),
    ] {
        let (c, v) = call(addr, "POST", pods, J, &pod(name, spec)).await;
        assert_eq!(c, 422, "{name}: {v}");
    }
    let good = json!({"containers": [m(json!({"name": "c", "mountPath": "/c", "subPath": "a.conf"}))], "volumes": [{"name": "c", "configMap": {"name": "x", "items": [{"key": "a.conf", "path": "sub/a.conf"}]}}]});
    assert_eq!(call(addr, "POST", pods, J, &pod("good", good)).await.0, 201);
}

#[tokio::test]
async fn container_id_is_not_taken_from_user_data() {
    let fake = Fake::default();
    let addr = start_with(fake.clone(), Vec::new(), None).await;
    let pods = "/api/v1/namespaces/default/pods";
    let forged = json!({"apiVersion": "v1", "kind": "Pod", "metadata": {"name": "p", "annotations": {"krab.io/container-id": "victim/archive?path=/etc/shadow&", "krab.io/tty": "true", "krab.io/source": "docker", "keep": "x"}}, "spec": {"containers": [nginx(json!({"ports": [{"containerPort": 80}]}))]}}).to_string();
    let (c, v) = call(addr, "POST", pods, J, &forged).await;
    assert_eq!(c, 201);
    assert_eq!(v["metadata"]["annotations"], json!({"keep": "x"}));
    let (c, v) = call(
        addr,
        "PATCH",
        &format!("{pods}/p"),
        MP,
        r#"{"metadata":{"annotations":{"krab.io/container-id":"victim","krab.io/source":"docker"}}}"#,
    )
    .await;
    assert_eq!(c, 200);
    assert_eq!(v["metadata"]["annotations"], json!({"keep": "x"}));
    let (c, _) = call(
        addr,
        "PATCH",
        &format!("{pods}/p/status"),
        MP,
        r#"{"status":{"podIP":"127.0.0.1","containerStatuses":[{"containerID":"docker://victim"}]}}"#,
    )
    .await;
    assert_eq!(c, 200);
    let (c, v) = call(addr, "GET", &format!("{pods}/p/log"), "", "").await;
    assert_eq!(c, 400, "{v}");
    let (c, _) = req(
        addr,
        "POST",
        &format!("{pods}/p/portforward?ports=22"),
        "",
        "",
        &[("connection", "Upgrade"), ("upgrade", "SPDY/3.1")],
    )
    .await;
    assert_eq!(c, 400);
    assert!(fake.logged.lock().unwrap().is_empty());
    let (_, p) = call(addr, "GET", &format!("{pods}/p"), "", "").await;
    let uid = p["metadata"]["uid"].as_str().unwrap().to_string();
    let labels: BTreeMap<String, String> = [
        ("krab.io/managed", "true"),
        ("krab.io/pod", "p"),
        ("krab.io/namespace", "default"),
        ("krab.io/uid", uid.as_str()),
        ("krab.io/container", "c"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect();
    fake.extra.lock().unwrap().push(ContainerInfo {
        id: "fedcba9876543210".into(),
        name: "krab_default_p_c".into(),
        state: "running".into(),
        labels,
        ..Default::default()
    });
    let (c, _) = call(addr, "GET", &format!("{pods}/p/log"), "", "").await;
    assert_eq!(c, 200);
    let (c, _) = call(
        addr,
        "GET",
        &format!("{pods}/p/log?container=other"),
        "",
        "",
    )
    .await;
    assert_eq!(c, 400);
    for _ in 0..50 {
        if call(addr, "GET", &format!("{pods}/dock1"), "", "").await.0 == 200 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let (c, _) = call(addr, "GET", &format!("{pods}/dock1/log"), "", "").await;
    assert_eq!(c, 200);
    let (c, _) = req(
        addr,
        "POST",
        &format!("{pods}/dock1/exec?command=sh"),
        "",
        "",
        &[("connection", "Upgrade"), ("upgrade", "SPDY/3.1")],
    )
    .await;
    assert_eq!(c, 403);
    assert_eq!(
        *fake.logged.lock().unwrap(),
        vec!["fedcba9876543210".to_string(), DOCK_ID.to_string()]
    );
}

#[tokio::test]
async fn json_patch_amplification_is_bounded() {
    let addr = start().await;
    let cm = "/api/v1/namespaces/default/configmaps";
    let body = json!({"metadata": {"name": "a"}, "data": {"k": "x".repeat(4096)}}).to_string();
    assert_eq!(call(addr, "POST", cm, J, &body).await.0, 201);
    let copies: Vec<Value> = (0..40)
        .map(|i| json!({"op": "copy", "from": "", "path": format!("/c{i}")}))
        .collect();
    let (c, _) = call(
        addr,
        "PATCH",
        &format!("{cm}/a"),
        JP,
        &json!(copies).to_string(),
    )
    .await;
    assert_eq!(c, 422);
    let mut nested = json!("v");
    for _ in 0..60 {
        nested = json!({"a": nested});
    }
    let mut ops = vec![json!({"op": "add", "path": "/x", "value": nested})];
    let mut path = "/x".to_string();
    for _ in 0..60 {
        path.push_str("/a");
    }
    ops.push(json!({"op": "add", "path": path, "value": nested}));
    let (c, _) = call(
        addr,
        "PATCH",
        &format!("{cm}/a"),
        JP,
        &json!(ops).to_string(),
    )
    .await;
    assert_eq!(c, 422);
    let many: Vec<Value> = (0..10_001)
        .map(|_| json!({"op": "test", "path": "/kind", "value": "ConfigMap"}))
        .collect();
    let (c, _) = call(
        addr,
        "PATCH",
        &format!("{cm}/a"),
        JP,
        &json!(many).to_string(),
    )
    .await;
    assert_eq!(c, 422);
    alive(addr).await;
}

#[tokio::test]
async fn non_admin_identities_are_read_only() {
    let tokens =
        StaticTokens::parse("tok-admin,admin,u1,\"system:masters\"\ntok-user,bob,u2,\"dev\"\n")
            .unwrap();
    let auth = Authn {
        static_tokens: tokens,
        signer: None,
    };
    let addr = start_with(Fake::default(), Vec::new(), Some(auth)).await;
    let as_ = |t: &'static str| {
        [(
            "authorization",
            if t == "admin" {
                "Bearer tok-admin"
            } else {
                "Bearer tok-user"
            },
        )]
    };
    let cm = "/api/v1/namespaces/default/configmaps";
    let body = r#"{"metadata":{"name":"a"}}"#;
    assert_eq!(req(addr, "GET", cm, "", "", &[]).await.0, 401);
    assert_eq!(req(addr, "GET", "/metrics", "", "", &[]).await.0, 401);
    assert_eq!(req(addr, "GET", "/healthz", "", "", &[]).await.0, 200);
    assert_eq!(req(addr, "POST", cm, J, body, &as_("user")).await.0, 403);
    assert_eq!(req(addr, "POST", cm, J, body, &as_("admin")).await.0, 201);
    assert_eq!(req(addr, "GET", cm, "", "", &as_("user")).await.0, 200);
    assert_eq!(
        req(
            addr,
            "GET",
            "/api/v1/namespaces/default/secrets",
            "",
            "",
            &as_("user")
        )
        .await
        .0,
        403
    );
    assert_eq!(
        req(addr, "DELETE", &format!("{cm}/a"), "", "", &as_("user"))
            .await
            .0,
        403
    );
    let ssar = "/apis/authorization.k8s.io/v1/selfsubjectaccessreviews";
    let review = |verb: &str, res: &str| {
        json!({"spec": {"resourceAttributes": {"verb": verb, "resource": res}}}).to_string()
    };
    let (c, v) = req(
        addr,
        "POST",
        ssar,
        J,
        &review("create", "pods"),
        &as_("user"),
    )
    .await;
    assert_eq!((c, &v["status"]["allowed"]), (201, &json!(false)));
    let (_, v) = req(addr, "POST", ssar, J, &review("list", "pods"), &as_("user")).await;
    assert_eq!(v["status"]["allowed"], true);
    let (_, v) = req(
        addr,
        "POST",
        ssar,
        J,
        &review("create", "pods"),
        &as_("admin"),
    )
    .await;
    assert_eq!(v["status"]["allowed"], true);
}

#[tokio::test]
async fn extra_segments_after_privileged_subs_are_404() {
    let tokens =
        StaticTokens::parse("tok-admin,admin,u1,\"system:masters\"\ntok-user,bob,u2,\"dev\"\n")
            .unwrap();
    let auth = Authn {
        static_tokens: tokens,
        signer: None,
    };
    let addr = start_with(Fake::default(), Vec::new(), Some(auth)).await;
    let as_ = |t: &'static str| {
        [(
            "authorization",
            if t == "admin" {
                "Bearer tok-admin"
            } else {
                "Bearer tok-user"
            },
        )]
    };
    let up = |t: &str| {
        [
            ("connection", "Upgrade"),
            ("upgrade", "SPDY/3.1"),
            (
                "authorization",
                if t == "admin" {
                    "Bearer tok-admin"
                } else {
                    "Bearer tok-user"
                },
            ),
        ]
    };
    let pods = "/api/v1/namespaces/default/pods";
    let body = pod("p", json!({"containers": [nginx(json!({}))]}));
    assert_eq!(
        req(addr, "POST", pods, J, &body, &as_("admin")).await.0,
        201
    );
    assert_eq!(
        req(
            addr,
            "GET",
            &format!("{pods}/p/status"),
            "",
            "",
            &as_("admin")
        )
        .await
        .0,
        200,
        "three-segment subresources are routed"
    );
    for sub in ["log", "exec", "attach", "portforward"] {
        assert_ne!(
            req(
                addr,
                "GET",
                &format!("{pods}/p/{sub}?container=c"),
                "",
                "",
                &as_("admin")
            )
            .await
            .0,
            404,
            "{sub} must be a routed subresource"
        );
    }
    for sub in ["log", "exec", "attach", "portforward", "proxy"] {
        for tail in ["x", "x/y"] {
            let path = format!("{pods}/p/{sub}/{tail}");
            assert_eq!(
                req(addr, "GET", &path, "", "", &as_("admin")).await.0,
                404,
                "{sub}/{tail} as admin"
            );
            assert_eq!(
                req(addr, "GET", &path, "", "", &as_("user")).await.0,
                404,
                "{sub}/{tail} as reader"
            );
        }
        assert_eq!(
            req(
                addr,
                "GET",
                &format!("{pods}/p/{sub}/x?container=c"),
                "",
                "",
                &up("user")
            )
            .await
            .0,
            404,
            "upgraded {sub}/x as reader"
        );
    }
    assert_eq!(
        req(
            addr,
            "GET",
            &format!("{pods}/p/exec?container=c"),
            "",
            "",
            &as_("user")
        )
        .await
        .0,
        403
    );
    alive(addr).await;
}
