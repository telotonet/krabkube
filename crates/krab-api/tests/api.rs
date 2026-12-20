use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::Request;
use hyper_util::rt::TokioIo;
use krab_api::{App, Config, new_store, serve};
use krab_runtime::{ContainerInfo, LogOpts, Runtime};
use serde_json::{Value, json};
use std::io;
use std::net::SocketAddr;
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;

struct Fake;

impl Runtime for Fake {
    fn name(&self) -> &str {
        "fake"
    }

    async fn list(&self) -> io::Result<Vec<ContainerInfo>> {
        Ok(vec![ContainerInfo {
            id: "abcdef0123456789abcdef0123456789".into(),
            name: "dock1".into(),
            image: "busybox".into(),
            state: "running".into(),
            ..Default::default()
        }])
    }

    async fn inspect(&self, _: &mut ContainerInfo) -> io::Result<()> {
        Ok(())
    }

    async fn logs(&self, _: &ContainerInfo, _: &LogOpts) -> io::Result<mpsc::Receiver<Bytes>> {
        let (tx, rx) = mpsc::channel(1);
        let _ = tx.send(Bytes::from_static(b"hello\n")).await;
        Ok(rx)
    }
}

async fn start(log_bytes: usize) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let cfg = Config {
        listen: addr.to_string(),
        poll_interval: Duration::from_millis(50),
        bookmark_interval: Duration::from_millis(200),
        watch_log_bytes: log_bytes,
        ..Default::default()
    };
    let store = new_store(&cfg);
    let app = App::new(cfg, Fake, store);
    tokio::spawn(serve(app, listener));
    addr
}

type Resp = hyper::Response<hyper::body::Incoming>;

async fn send(
    addr: SocketAddr,
    method: &str,
    path: &str,
    ctype: &str,
    accept: &str,
    body: &str,
) -> Resp {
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
    if !accept.is_empty() {
        b = b.header("accept", accept);
    }
    tx.send_request(b.body(Full::new(Bytes::from(body.to_string()))).unwrap())
        .await
        .unwrap()
}

async fn call(addr: SocketAddr, method: &str, path: &str, ctype: &str, body: &str) -> (u16, Value) {
    let r = send(addr, method, path, ctype, "", body).await;
    let code = r.status().as_u16();
    let b = r.into_body().collect().await.unwrap().to_bytes();
    (code, serde_json::from_slice(&b).unwrap_or(Value::Null))
}

const J: &str = "application/json";

async fn mk_ns(addr: SocketAddr, ns: &str) {
    let (c, _) = call(
        addr,
        "POST",
        "/api/v1/namespaces",
        J,
        &json!({"apiVersion": "v1", "kind": "Namespace", "metadata": {"name": ns}}).to_string(),
    )
    .await;
    assert_eq!(c, 201);
}

fn deployment(name: &str) -> String {
    json!({"apiVersion": "apps/v1", "kind": "Deployment", "metadata": {"name": name, "labels": {"app": name}},
        "spec": {"selector": {"matchLabels": {"app": name}}, "template": {"metadata": {"labels": {"app": name}},
        "spec": {"containers": [{"name": "nginx", "image": "nginx:1.27", "ports": [{"containerPort": 80}]}]}}}})
    .to_string()
}

#[tokio::test]
async fn discovery_v2_and_legacy() {
    let addr = start(1 << 20).await;
    let acc =
        "application/json;g=apidiscovery.k8s.io;v=v2;as=APIGroupDiscoveryList,application/json";
    let r = send(addr, "GET", "/apis", "", acc, "").await;
    let ct = r.headers()["content-type"].to_str().unwrap().to_string();
    assert!(ct.contains("as=APIGroupDiscoveryList") && ct.contains("v=v2"));
    let v: Value =
        serde_json::from_slice(&r.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(v["kind"], "APIGroupDiscoveryList");
    let apps = v["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["metadata"]["name"] == "apps")
        .unwrap();
    let res = apps["versions"][0]["resources"].as_array().unwrap();
    assert!(
        res.iter()
            .any(|r| r["resource"] == "deployments" && r["shortNames"][0] == "deploy")
    );
    let r = send(addr, "GET", "/api", "", acc, "").await;
    let v: Value =
        serde_json::from_slice(&r.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let core = v["items"][0]["versions"][0]["resources"]
        .as_array()
        .unwrap();
    for name in [
        "pods",
        "services",
        "configmaps",
        "secrets",
        "namespaces",
        "endpoints",
        "serviceaccounts",
        "events",
        "nodes",
    ] {
        assert!(core.iter().any(|r| r["resource"] == name), "{name}");
    }
    let (c, v) = call(addr, "GET", "/apis/apps/v1", "", "").await;
    assert_eq!(c, 200);
    let names: Vec<&str> = v["resources"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"deployments/scale") && names.contains(&"replicasets/status"));
    let (_, v) = call(addr, "GET", "/apis", "", "").await;
    assert_eq!(v["kind"], "APIGroupList");
    let (c, v) = call(addr, "GET", "/apis/coordination.k8s.io/v1", "", "").await;
    assert_eq!(
        (c, v["resources"][0]["name"].as_str()),
        (200, Some("leases"))
    );
    let (c, v) = call(addr, "GET", "/apis/discovery.k8s.io/v1", "", "").await;
    assert_eq!(
        (
            c,
            v["resources"][0]["name"].as_str(),
            v["resources"][0]["kind"].as_str(),
            v["resources"][0]["shortNames"][0].as_str()
        ),
        (
            200,
            Some("endpointslices"),
            Some("EndpointSlice"),
            Some("es")
        )
    );
}

#[tokio::test]
async fn endpointslices_crud_over_api() {
    let addr = start(1 << 20).await;
    mk_ns(addr, "d").await;
    let slice = json!({"apiVersion": "discovery.k8s.io/v1", "kind": "EndpointSlice",
        "metadata": {"name": "web-abcde", "namespace": "d",
            "labels": {"kubernetes.io/service-name": "web"}},
        "addressType": "IPv4",
        "endpoints": [{"addresses": ["10.42.0.7"],
            "conditions": {"ready": true, "serving": true, "terminating": false}}],
        "ports": [{"name": "http", "protocol": "TCP", "port": 8080}]});
    let (c, v) = call(
        addr,
        "POST",
        "/apis/discovery.k8s.io/v1/namespaces/d/endpointslices",
        J,
        &slice.to_string(),
    )
    .await;
    assert_eq!(c, 201, "{v}");
    let (c, v) = call(
        addr,
        "GET",
        "/apis/discovery.k8s.io/v1/namespaces/d/endpointslices/web-abcde",
        "",
        "",
    )
    .await;
    assert_eq!(c, 200);
    assert_eq!(v["addressType"], "IPv4");
    assert_eq!(v["metadata"]["labels"]["kubernetes.io/service-name"], "web");
    let (c, v) = call(
        addr,
        "GET",
        "/apis/discovery.k8s.io/v1/endpointslices",
        "",
        "",
    )
    .await;
    assert_eq!((c, v["items"].as_array().unwrap().len()), (200, 1));
    let (c, _) = call(
        addr,
        "DELETE",
        "/apis/discovery.k8s.io/v1/namespaces/d/endpointslices/web-abcde",
        "",
        "",
    )
    .await;
    assert_eq!(c, 200);
}

#[tokio::test]
async fn create_get_list_update_conflict_delete() {
    let addr = start(1 << 20).await;
    mk_ns(addr, "t1").await;
    let (c, v) = call(
        addr,
        "POST",
        "/api/v1/namespaces",
        J,
        r#"{"metadata":{"name":"t1"}}"#,
    )
    .await;
    assert_eq!((c, v["reason"].as_str()), (409, Some("AlreadyExists")));
    let (c, v) = call(
        addr,
        "POST",
        "/api/v1/namespaces/nope/configmaps",
        J,
        r#"{"metadata":{"name":"a"}}"#,
    )
    .await;
    assert_eq!(
        (c, v["kind"].as_str(), v["reason"].as_str()),
        (404, Some("Status"), Some("NotFound"))
    );
    let (c, v) = call(
        addr,
        "POST",
        "/api/v1/namespaces/t1/configmaps",
        J,
        r#"{"metadata":{"name":"Bad_Name"}}"#,
    )
    .await;
    assert_eq!((c, v["reason"].as_str()), (422, Some("Invalid")));
    let (c, cm) = call(
        addr,
        "POST",
        "/api/v1/namespaces/t1/configmaps",
        J,
        r#"{"apiVersion":"v1","kind":"ConfigMap","metadata":{"name":"cfg"},"data":{"a":"1"}}"#,
    )
    .await;
    assert_eq!(c, 201);
    assert_eq!(cm["metadata"]["uid"].as_str().unwrap().len(), 36);
    assert!(cm["metadata"]["creationTimestamp"].is_string());
    let (c, got) = call(addr, "GET", "/api/v1/namespaces/t1/configmaps/cfg", "", "").await;
    assert_eq!((c, &got["data"]["a"]), (200, &json!("1")));
    let (_, l) = call(addr, "GET", "/api/v1/namespaces/t1/configmaps", "", "").await;
    assert_eq!(l["kind"], "ConfigMapList");
    assert_eq!(l["items"].as_array().unwrap().len(), 1);
    let mut upd = got.clone();
    upd["data"]["a"] = json!("2");
    let (c, after) = call(
        addr,
        "PUT",
        "/api/v1/namespaces/t1/configmaps/cfg",
        J,
        &upd.to_string(),
    )
    .await;
    assert_eq!(c, 200);
    assert_ne!(
        after["metadata"]["resourceVersion"],
        got["metadata"]["resourceVersion"]
    );
    let (c, v) = call(
        addr,
        "PUT",
        "/api/v1/namespaces/t1/configmaps/cfg",
        J,
        &upd.to_string(),
    )
    .await;
    assert_eq!((c, v["reason"].as_str()), (409, Some("Conflict")));
    let (c, _) = call(
        addr,
        "POST",
        "/api/v1/namespaces/t1/configmaps?dryRun=All",
        J,
        r#"{"metadata":{"name":"dry"}}"#,
    )
    .await;
    assert_eq!(c, 201);
    assert_eq!(
        call(addr, "GET", "/api/v1/namespaces/t1/configmaps/dry", "", "")
            .await
            .0,
        404
    );
    let (c, v) = call(
        addr,
        "POST",
        "/api/v1/namespaces/t1/services",
        J,
        r#"{"metadata":{"name":"web"},"spec":{"ports":[{"port":80}]}}"#,
    )
    .await;
    assert_eq!(c, 201);
    assert!(
        v["spec"]["clusterIP"]
            .as_str()
            .unwrap()
            .starts_with("10.96.")
    );
    assert_eq!(v["spec"]["ports"][0]["targetPort"], 80);
    let (c, v) = call(
        addr,
        "DELETE",
        "/api/v1/namespaces/t1/configmaps/cfg",
        J,
        r#"{"kind":"DeleteOptions","apiVersion":"v1","propagationPolicy":"Background"}"#,
    )
    .await;
    assert_eq!((c, v["metadata"]["name"].as_str()), (200, Some("cfg")));
    assert_eq!(
        call(addr, "GET", "/api/v1/namespaces/t1/configmaps/cfg", "", "")
            .await
            .0,
        404
    );
    let (c, v) = call(addr, "DELETE", "/api/v1/namespaces/default", "", "").await;
    assert_eq!((c, v["reason"].as_str()), (403, Some("Forbidden")));
    let (c, _) = call(addr, "DELETE", "/api/v1/nodes/x", "", "").await;
    assert_eq!(c, 405);
}

#[tokio::test]
async fn patch_three_types_and_apply() {
    let addr = start(1 << 20).await;
    mk_ns(addr, "p").await;
    let base = "/apis/apps/v1/namespaces/p/deployments";
    let (c, d) = call(addr, "POST", base, J, &deployment("web")).await;
    assert_eq!(c, 201);
    assert_eq!(d["spec"]["replicas"], 1);
    assert_eq!(d["spec"]["strategy"]["type"], "RollingUpdate");
    assert_eq!(d["spec"]["template"]["spec"]["restartPolicy"], "Always");
    assert_eq!(d["metadata"]["generation"], 1);
    let url = format!("{base}/web");
    let (c, v) = call(
        addr,
        "PATCH",
        &url,
        "application/merge-patch+json",
        r#"{"metadata":{"labels":{"tier":"fe"}}}"#,
    )
    .await;
    assert_eq!((c, &v["metadata"]["labels"]["tier"]), (200, &json!("fe")));
    assert_eq!(v["metadata"]["generation"], 1);
    let (c, v) = call(
        addr,
        "PATCH",
        &url,
        "application/json-patch+json",
        r#"[{"op":"replace","path":"/spec/revisionHistoryLimit","value":3}]"#,
    )
    .await;
    assert_eq!((c, &v["spec"]["revisionHistoryLimit"]), (200, &json!(3)));
    assert_eq!(v["metadata"]["generation"], 2);
    let (c, v) = call(
        addr,
        "PATCH",
        &url,
        "application/strategic-merge-patch+json",
        r#"{"spec":{"template":{"spec":{"containers":[{"name":"sidecar","image":"busybox"}]}}}}"#,
    )
    .await;
    assert_eq!(c, 200);
    assert_eq!(
        v["spec"]["template"]["spec"]["containers"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let (c, v) = call(
        addr,
        "PATCH",
        &url,
        "application/merge-patch+json",
        r#"{"metadata":{"resourceVersion":"1"},"spec":{"replicas":5}}"#,
    )
    .await;
    assert_eq!((c, v["reason"].as_str()), (409, Some("Conflict")));
    let (c, v) = call(
        addr,
        "PATCH",
        &format!("{url}/status"),
        "application/merge-patch+json",
        r#"{"spec":{"replicas":9},"status":{"readyReplicas":1}}"#,
    )
    .await;
    assert_eq!(c, 200);
    assert_eq!(
        (
            v["status"]["readyReplicas"].as_i64(),
            v["spec"]["replicas"].as_i64()
        ),
        (Some(1), Some(1))
    );
    let cm = r#"{"apiVersion":"v1","kind":"ConfigMap","metadata":{"name":"ssa"},"data":{"k":"v"}}"#;
    let (c, v) = call(
        addr,
        "PATCH",
        "/api/v1/namespaces/p/configmaps/ssa?fieldManager=kubectl&force=true",
        "application/apply-patch+yaml",
        cm,
    )
    .await;
    assert_eq!((c, &v["data"]["k"]), (201, &json!("v")));
    let (c, v) = call(
        addr,
        "PATCH",
        "/api/v1/namespaces/p/configmaps/ssa?fieldManager=kubectl&force=true",
        "application/apply-patch+yaml",
        r#"{"apiVersion":"v1","kind":"ConfigMap","metadata":{"name":"ssa"},"data":{"k":"w"}}"#,
    )
    .await;
    assert_eq!((c, &v["data"]["k"]), (200, &json!("w")));
    let (c, _) = call(
        addr,
        "PATCH",
        "/api/v1/namespaces/p/configmaps/ssa?fieldManager=kubectl",
        "application/apply-patch+yaml",
        "kind: ConfigMap\n",
    )
    .await;
    assert_eq!(c, 415);
    let (c, _) = call(addr, "PATCH", &url, "text/plain", "{}").await;
    assert_eq!(c, 415);
}

#[tokio::test]
async fn scale_subresource() {
    let addr = start(1 << 20).await;
    mk_ns(addr, "s").await;
    call(
        addr,
        "POST",
        "/apis/apps/v1/namespaces/s/deployments",
        J,
        &deployment("web"),
    )
    .await;
    let url = "/apis/apps/v1/namespaces/s/deployments/web/scale";
    let (c, sc) = call(addr, "GET", url, "", "").await;
    assert_eq!(
        (c, sc["kind"].as_str(), sc["apiVersion"].as_str()),
        (200, Some("Scale"), Some("autoscaling/v1"))
    );
    assert_eq!(sc["status"]["selector"], "app=web");
    let (c, v) = call(
        addr,
        "PATCH",
        url,
        "application/merge-patch+json",
        r#"{"spec":{"replicas":3}}"#,
    )
    .await;
    assert_eq!((c, &v["spec"]["replicas"]), (200, &json!(3)));
    let (_, d) = call(
        addr,
        "GET",
        "/apis/apps/v1/namespaces/s/deployments/web",
        "",
        "",
    )
    .await;
    assert_eq!(
        (
            d["spec"]["replicas"].as_i64(),
            d["metadata"]["generation"].as_i64()
        ),
        (Some(3), Some(2))
    );
    let mut put = v.clone();
    put["spec"]["replicas"] = json!(0);
    let (c, v) = call(addr, "PUT", url, J, &put.to_string()).await;
    assert_eq!((c, &v["spec"]["replicas"]), (200, &json!(0)));
    let (c, _) = call(addr, "PUT", url, J, &put.to_string()).await;
    assert_eq!(c, 409);
}

async fn read_lines(r: Resp, want: impl Fn(&[Value]) -> bool) -> Vec<Value> {
    let mut body = r.into_body();
    let mut buf = Vec::new();
    let mut out = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !want(&out) {
        let f = tokio::time::timeout_at(deadline, body.frame())
            .await
            .expect("watch timed out");
        let Some(Ok(f)) = f else { break };
        if let Ok(d) = f.into_data() {
            buf.extend_from_slice(&d);
        }
        while let Some(i) = buf.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = buf.drain(..=i).collect();
            out.push(serde_json::from_slice(&line).unwrap());
        }
    }
    out
}

#[tokio::test]
async fn watch_events_bookmarks_and_gone() {
    let addr = start(1 << 20).await;
    mk_ns(addr, "w").await;
    let (_, l) = call(addr, "GET", "/api/v1/namespaces/w/configmaps", "", "").await;
    let rv = l["metadata"]["resourceVersion"]
        .as_str()
        .unwrap()
        .to_string();
    let r = send(addr, "GET", &format!("/api/v1/namespaces/w/configmaps?watch=true&resourceVersion={rv}&allowWatchBookmarks=true"), "", "", "").await;
    call(
        addr,
        "POST",
        "/api/v1/namespaces/w/configmaps",
        J,
        r#"{"metadata":{"name":"a"}}"#,
    )
    .await;
    call(
        addr,
        "PATCH",
        "/api/v1/namespaces/w/configmaps/a",
        "application/merge-patch+json",
        r#"{"data":{"x":"y"}}"#,
    )
    .await;
    call(addr, "DELETE", "/api/v1/namespaces/w/configmaps/a", "", "").await;
    let evs = read_lines(r, |e| {
        e.iter().any(|x| x["type"] == "BOOKMARK") && e.iter().any(|x| x["type"] == "DELETED")
    })
    .await;
    let types: Vec<&str> = evs.iter().map(|e| e["type"].as_str().unwrap()).collect();
    let pos = |t: &str| types.iter().position(|x| *x == t).unwrap();
    assert!(pos("ADDED") < pos("MODIFIED") && pos("MODIFIED") < pos("DELETED"));
    let bm = evs.iter().find(|e| e["type"] == "BOOKMARK").unwrap();
    assert_eq!(bm["object"]["kind"], "ConfigMap");
    assert!(
        bm["object"]["metadata"]["resourceVersion"]
            .as_str()
            .unwrap()
            .parse::<u64>()
            .unwrap()
            > rv.parse().unwrap()
    );
    let addr2 = start(2048).await;
    mk_ns(addr2, "g").await;
    for i in 0..40 {
        call(
            addr2,
            "POST",
            "/api/v1/namespaces/g/configmaps",
            J,
            &format!(r#"{{"metadata":{{"name":"c{i}"}}}}"#),
        )
        .await;
    }
    let r = send(
        addr2,
        "GET",
        "/api/v1/namespaces/g/configmaps?watch=1&resourceVersion=2",
        "",
        "",
        "",
    )
    .await;
    let evs = read_lines(r, |e| !e.is_empty()).await;
    assert_eq!(
        (evs[0]["type"].as_str(), evs[0]["object"]["code"].as_i64()),
        (Some("ERROR"), Some(410))
    );
    let tbl = "application/json;as=Table;v=v1;g=meta.k8s.io,application/json";
    let r = send(
        addr2,
        "GET",
        "/api/v1/namespaces/g/configmaps?limit=30",
        "",
        tbl,
        "",
    )
    .await;
    let v: Value =
        serde_json::from_slice(&r.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(v["kind"], "Table");
    assert_eq!(v["columnDefinitions"][1]["name"], "Data");
    let tok = v["metadata"]["continue"].as_str().unwrap().to_string();
    let (_, p2) = call(
        addr2,
        "GET",
        &format!("/api/v1/namespaces/g/configmaps?limit=30&continue={tok}"),
        "",
        "",
    )
    .await;
    assert_eq!(p2["items"].as_array().unwrap().len(), 10);
    assert!(p2["metadata"].get("continue").is_none());
}

#[tokio::test]
async fn docker_readonly_gc_and_namespace_cascade() {
    let addr = start(1 << 20).await;
    let mut seen = false;
    for _ in 0..50 {
        if call(addr, "GET", "/api/v1/namespaces/default/pods/dock1", "", "")
            .await
            .0
            == 200
        {
            seen = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(seen);
    let (c, v) = call(
        addr,
        "DELETE",
        "/api/v1/namespaces/default/pods/dock1",
        "",
        "",
    )
    .await;
    assert_eq!((c, v["reason"].as_str()), (403, Some("Forbidden")));
    let (c, _) = call(
        addr,
        "PATCH",
        "/api/v1/namespaces/default/pods/dock1",
        "application/merge-patch+json",
        r#"{"metadata":{"labels":{"a":"b"}}}"#,
    )
    .await;
    assert_eq!(c, 403);
    let (c, _) = call(
        addr,
        "POST",
        "/api/v1/namespaces/default/pods",
        J,
        r#"{"metadata":{"name":"dock1"},"spec":{"containers":[{"name":"c","image":"x"}]}}"#,
    )
    .await;
    assert_eq!(c, 409);
    let (c, p) = call(
        addr,
        "POST",
        "/api/v1/namespaces/default/pods",
        J,
        r#"{"metadata":{"name":"mine"},"spec":{"containers":[{"name":"c","image":"nginx"}]}}"#,
    )
    .await;
    assert_eq!(c, 201);
    assert_eq!(p["spec"]["dnsPolicy"], "ClusterFirst");
    assert_eq!(p["spec"]["containers"][0]["imagePullPolicy"], "Always");
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(
        call(addr, "GET", "/api/v1/namespaces/default/pods/mine", "", "")
            .await
            .0,
        200
    );
    call(
        addr,
        "DELETE",
        "/api/v1/namespaces/default/pods/mine",
        "",
        "",
    )
    .await;
    mk_ns(addr, "gc").await;
    let (_, d) = call(
        addr,
        "POST",
        "/apis/apps/v1/namespaces/gc/deployments",
        J,
        &deployment("own"),
    )
    .await;
    let owner = json!([{"apiVersion": "apps/v1", "kind": "Deployment", "name": "own", "uid": d["metadata"]["uid"], "controller": true}]);
    let (c, _) = call(addr, "POST", "/apis/apps/v1/namespaces/gc/replicasets", J, &json!({"metadata": {"name": "own-1", "ownerReferences": owner}, "spec": {"selector": {"matchLabels": {"app": "own"}}, "template": {"metadata": {"labels": {"app": "own"}}, "spec": {"containers": [{"name": "c", "image": "nginx"}]}}}}).to_string()).await;
    assert_eq!(c, 201);
    call(
        addr,
        "POST",
        "/api/v1/namespaces/gc/configmaps",
        J,
        r#"{"metadata":{"name":"keep"}}"#,
    )
    .await;
    call(
        addr,
        "DELETE",
        "/apis/apps/v1/namespaces/gc/deployments/own",
        "",
        "",
    )
    .await;
    let mut gone = false;
    for _ in 0..40 {
        if call(
            addr,
            "GET",
            "/apis/apps/v1/namespaces/gc/replicasets/own-1",
            "",
            "",
        )
        .await
        .0 == 404
        {
            gone = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(gone);
    assert_eq!(
        call(addr, "GET", "/api/v1/namespaces/gc/configmaps/keep", "", "")
            .await
            .0,
        200
    );
    let (c, v) = call(addr, "DELETE", "/api/v1/namespaces/gc", "", "").await;
    assert_eq!(
        (c, v["status"]["phase"].as_str()),
        (200, Some("Terminating"))
    );
    assert_eq!(
        call(addr, "GET", "/api/v1/namespaces/gc/configmaps/keep", "", "")
            .await
            .0,
        404
    );
}

#[tokio::test]
async fn ephemeral_container_names_must_be_dns_labels() {
    let addr = start(1 << 20).await;
    let (c, _) = call(
        addr,
        "POST",
        "/api/v1/namespaces/default/pods",
        J,
        r#"{"metadata":{"name":"p"},"spec":{"containers":[{"name":"c","image":"nginx"}]}}"#,
    )
    .await;
    assert_eq!(c, 201);
    let sub = "/api/v1/namespaces/default/pods/p/ephemeralcontainers";
    let (c, v) = call(
        addr,
        "PUT",
        sub,
        J,
        r#"{"ephemeralContainers":[{"name":"dbg","image":"busybox"}]}"#,
    )
    .await;
    assert_eq!(c, 200);
    assert_eq!(v["spec"]["ephemeralContainers"][0]["name"], "dbg");
    for bad in ["Bad_Name", "a b", "../evil"] {
        let body = json!({"ephemeralContainers": [
            {"name": "dbg", "image": "busybox"},
            {"name": bad, "image": "busybox"}
        ]})
        .to_string();
        let (c, v) = call(addr, "PUT", sub, J, &body).await;
        assert_eq!((c, v["reason"].as_str()), (422, Some("Invalid")), "{bad}");
        let (_, p) = call(addr, "GET", "/api/v1/namespaces/default/pods/p", "", "").await;
        assert_eq!(
            p["spec"]["ephemeralContainers"].as_array().unwrap().len(),
            1,
            "invalid name {bad} was stored"
        );
    }
    let (c, v) = call(
        addr,
        "PUT",
        sub,
        J,
        r#"{"ephemeralContainers":[{"name":"dbg","image":"busybox"},{"name":"dbg2","image":"busybox"}]}"#,
    )
    .await;
    assert_eq!(
        (
            c,
            v["spec"]["ephemeralContainers"].as_array().unwrap().len()
        ),
        (200, 2)
    );
    let (c, v) = call(
        addr,
        "POST",
        "/api/v1/namespaces/default/pods",
        J,
        r#"{"metadata":{"name":"p2"},"spec":{"containers":[{"name":"c","image":"nginx"}],"ephemeralContainers":[{"name":"Bad Name","image":"busybox"}]}}"#,
    )
    .await;
    assert_eq!((c, v["reason"].as_str()), (422, Some("Invalid")));
}
