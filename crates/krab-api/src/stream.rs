use crate::body::Body;
use crate::spdy::{DataReader, Incoming, Session};
use crate::{App, failure, header, not_found_kind, percent_decode, pod_container};
use bytes::Bytes;
use hyper::body::Incoming as IncomingBody;
use hyper::{Request, Response, StatusCode};
use krab_runtime::{ExecHandle, ExecOpts, Runtime};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::mpsc::{self, Receiver};

const V4: &str = "v4.channel.k8s.io";
const PF: &str = "portforward.k8s.io";
const COLLECT_TIMEOUT: Duration = Duration::from_secs(30);

struct Params {
    command: Vec<String>,
    stdin: bool,
    stdout: bool,
    stderr: bool,
    tty: bool,
    ports: Vec<u16>,
    container: Option<String>,
}

impl Params {
    fn parse(raw: Option<&str>) -> Self {
        let mut p = Params {
            command: Vec::new(),
            stdin: false,
            stdout: true,
            stderr: true,
            tty: false,
            ports: Vec::new(),
            container: None,
        };
        for pair in raw.unwrap_or("").split('&').filter(|s| !s.is_empty()) {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            let v = percent_decode(v);
            match k {
                "command" => p.command.push(v),
                "stdin" | "input" => p.stdin = v == "true",
                "stdout" | "output" => p.stdout = v == "true",
                "stderr" | "error" => p.stderr = v == "true",
                "tty" => p.tty = v == "true",
                "ports" => p.ports.extend(v.parse::<u16>().ok()),
                "container" => p.container = Some(v).filter(|c| !c.is_empty()),
                _ => {}
            }
        }
        p
    }

    fn need(&self, resize: bool) -> usize {
        1 + self.stdin as usize
            + self.stdout as usize
            + (!self.tty && self.stderr) as usize
            + (resize && self.tty) as usize
    }
}

pub async fn handle<R: Runtime>(
    app: Arc<App<R>>,
    mut req: Request<IncomingBody>,
    ns: &str,
    name: &str,
    sub: &str,
) -> Response<Body> {
    let up = header(&req, "upgrade").to_string();
    if !up
        .split(',')
        .any(|t| t.trim().eq_ignore_ascii_case("spdy/3.1"))
    {
        return failure(
            400,
            "BadRequest",
            &format!("only SPDY/3.1 upgrades are supported (got \"{up}\")"),
        );
    }
    let p = Params::parse(req.uri().query());
    let Some(obj) = app.store.get(&format!("pods/{ns}/{name}")) else {
        return not_found_kind("Pod", name);
    };
    let v: Value = serde_json::from_slice(&obj).unwrap_or(Value::Null);
    let (info, managed) = match pod_container(&app, &v, p.container.as_deref()).await {
        Ok(x) => x,
        Err(e) => return failure(400, "BadRequest", &e),
    };
    if !managed {
        return failure(
            403,
            "Forbidden",
            &format!("{sub} is only supported for pods managed by krab"),
        );
    }
    let declared: Vec<u16> = v
        .pointer("/spec/containers")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .flat_map(|c| {
            c.get("ports")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
        })
        .filter_map(|p| p.get("containerPort")?.as_u64()?.try_into().ok())
        .collect();
    let (cid, pod_ip) = (info.id, info.ip);
    let upgraded = hyper::upgrade::on(&mut req);
    let proto = if sub == "portforward" { PF } else { V4 };
    let resp = Response::builder()
        .status(StatusCode::SWITCHING_PROTOCOLS)
        .header("upgrade", "SPDY/3.1")
        .header("connection", "Upgrade")
        .header("x-stream-protocol-version", proto)
        .body(Body::full(""))
        .unwrap();
    let (sub, cid) = (sub.to_string(), cid);
    tokio::spawn(async move {
        let Ok(io) = upgraded.await else { return };
        let io = hyper_util::rt::TokioIo::new(io);
        let (sess, accept, dead) = Session::new(io);
        match sub.as_str() {
            "portforward" => {
                portforward(sess.clone(), accept, dead, pod_ip, p.ports, declared).await
            }
            "attach" => attach(sess.clone(), accept, dead).await,
            _ => exec(app, sess.clone(), accept, dead, cid, p).await,
        }
        sess.close().await;
    });
    resp
}

fn success_status() -> Bytes {
    Bytes::from(
        json!({"apiVersion": "v1", "kind": "Status", "metadata": {}, "status": "Success"})
            .to_string(),
    )
}

fn failure_status(reason: &str, message: &str) -> Bytes {
    Bytes::from(
        json!({
            "apiVersion": "v1", "kind": "Status", "metadata": {},
            "status": "Failure", "message": message, "reason": reason, "code": 1,
        })
        .to_string(),
    )
}

fn exit_status(code: i64) -> Bytes {
    if code == 0 {
        return success_status();
    }
    Bytes::from(
        json!({
            "apiVersion": "v1", "kind": "Status", "metadata": {},
            "status": "Failure", "message": "", "reason": "NonZeroExitCode",
            "details": {"causes": [{"reason": "ExitCode", "message": code.to_string()}]},
        })
        .to_string(),
    )
}

async fn collect(
    need: usize,
    accept: &mut Receiver<Incoming>,
    dead: &mut Receiver<()>,
    sess: &Session,
) -> Option<HashMap<String, (u32, DataReader)>> {
    let mut got: HashMap<String, (u32, DataReader)> = HashMap::new();
    let deadline = tokio::time::sleep(COLLECT_TIMEOUT);
    tokio::pin!(deadline);
    while got.len() < need {
        tokio::select! {
            inc = accept.recv() => {
                let Some(stream) = inc else { accept.close(); return None };
                sess.reply(stream.id, vec![]).await;
                let t = stream.header("streamtype").unwrap_or("").to_string();
                got.insert(t, (stream.id, DataReader::new(stream.data)));
            }
            _ = dead.recv() => return None,
            _ = &mut deadline => return None,
        }
    }
    Some(got)
}
async fn exec<R: Runtime>(
    app: Arc<App<R>>,
    sess: Session,
    mut accept: Receiver<Incoming>,
    mut dead: Receiver<()>,
    cid: String,
    p: Params,
) {
    let need = p.need(true);
    let Some(mut got) = collect(need, &mut accept, &mut dead, &sess).await else {
        return;
    };
    let err_id = got.get("error").map(|(id, _)| *id);
    let stdin_s = got.remove("stdin");
    let stdout_s = got.remove("stdout");
    let stderr_s = got.remove("stderr");
    let resize_s = got.remove("resize");
    let opts = ExecOpts {
        cmd: p.command,
        tty: p.tty,
        stdin: p.stdin,
    };
    let ExecHandle {
        exec_id,
        stdout: mut dock_out,
        stderr: mut dock_err,
        stdin: mut dock_in,
        hold: _hold,
    } = match app.rt.exec_stream(&cid, &opts).await {
        Ok(h) => h,
        Err(e) => {
            for s in stdin_s.iter().chain(stdout_s.iter()).chain(stderr_s.iter()) {
                sess.fin(s.0).await;
            }
            if let Some(id) = err_id {
                sess.data(
                    id,
                    failure_status("InternalError", &format!("exec failed: {e}")),
                )
                .await;
                sess.fin(id).await;
            }
            return;
        }
    };
    let (fin_tx, mut fin_rx) = mpsc::unbounded_channel::<()>();

    if let Some((oid, _)) = stdout_s {
        let sess = sess.clone();
        let tx = fin_tx.clone();
        tokio::spawn(async move {
            while let Some(b) = dock_out.recv().await {
                sess.data(oid, b).await;
            }
            sess.fin(oid).await;
            drop(tx);
        });
    } else {
        let tx = fin_tx.clone();
        tokio::spawn(async move {
            while dock_out.recv().await.is_some() {}
            drop(tx);
        });
    }
    if let Some((eid, _)) = stderr_s.filter(|_| !p.tty) {
        let sess = sess.clone();
        let tx = fin_tx.clone();
        tokio::spawn(async move {
            while let Some(b) = dock_err.recv().await {
                sess.data(eid, b).await;
            }
            sess.fin(eid).await;
            drop(tx);
        });
    } else {
        let tx = fin_tx.clone();
        tokio::spawn(async move {
            while dock_err.recv().await.is_some() {}
            drop(tx);
        });
    }
    if let Some((_, mut dr)) = stdin_s {
        if let Some(mut si) = dock_in.take() {
            tokio::spawn(async move {
                loop {
                    if dr.is_eof() {
                        let _ = si.shutdown().await;
                        break;
                    }
                    if dr.fill().await.is_err() {
                        break;
                    }
                    if dr.has_data() {
                        let b = dr.take(usize::MAX);
                        if si.write_all(&b).await.is_err() {
                            break;
                        }
                        let _ = si.flush().await;
                    }
                }
            });
        }
    } else if let Some(mut si) = dock_in.take() {
        tokio::spawn(async move {
            let _ = si.shutdown().await;
        });
    }
    if let Some((_, mut dr)) = resize_s {
        let app = app.clone();
        let exec_id = exec_id.clone();
        tokio::spawn(async move {
            let mut buf: Vec<u8> = Vec::new();
            loop {
                if dr.is_eof() {
                    break;
                }
                if dr.fill().await.is_err() {
                    break;
                }
                if !dr.has_data() {
                    continue;
                }
                buf.extend_from_slice(&dr.take(usize::MAX));
                let mut consumed = 0usize;
                {
                    let mut iter = serde_json::Deserializer::from_slice(&buf).into_iter::<Value>();
                    while let Some(Ok(v)) = iter.next() {
                        consumed = iter.byte_offset();
                        let w = v["width"].as_u64().unwrap_or(0) as u32;
                        let h = v["height"].as_u64().unwrap_or(0) as u32;
                        let _ = app.rt.exec_resize(&exec_id, w, h).await;
                    }
                }
                if consumed > 0 {
                    buf.drain(..consumed);
                }
            }
        });
    }

    drop(fin_tx);
    loop {
        tokio::select! {
            v = fin_rx.recv() => if v.is_none() { break },
            _ = dead.recv() => return,
        }
    }

    let mut code = 1i64;
    for _ in 0..10 {
        match app.rt.exec_exit_code(&exec_id).await {
            Ok(c) => {
                code = c;
                break;
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    }
    if let Some(id) = err_id {
        sess.data(id, exit_status(code)).await;
        sess.fin(id).await;
    }
}

async fn attach(sess: Session, mut accept: Receiver<Incoming>, mut dead: Receiver<()>) {
    loop {
        tokio::select! {
            inc = accept.recv() => {
                let Some(inc) = inc else { break };
                let is_err = inc.header("streamtype") == Some("error");
                let id = inc.id;
                drop(inc);
                sess.reply(id, vec![]).await;
                if is_err {
                    sess.data(id, failure_status("NotImplemented", "attach is not supported yet")).await;
                    sess.fin(id).await;
                }
            }
            _ = dead.recv() => break,
        }
    }
}

struct PfPair {
    err: Option<u32>,
    data: Option<(u32, DataReader)>,
    port: u16,
}

async fn portforward(
    sess: Session,
    mut accept: Receiver<Incoming>,
    mut dead: Receiver<()>,
    pod_ip: String,
    ports: Vec<u16>,
    declared: Vec<u16>,
) {
    let mut pairs: HashMap<String, PfPair> = HashMap::new();
    loop {
        tokio::select! {
            inc = accept.recv() => {
                let Some(inc) = inc else { break };
                sess.reply(inc.id, vec![]).await;
                let t = inc.header("streamtype").unwrap_or("").to_string();
                let rid = inc.header("requestid").unwrap_or("0").to_string();
                let port = inc.header("port").and_then(|s| s.parse::<u16>().ok()).unwrap_or(0);
                let pair = pairs.entry(rid).or_insert(PfPair { err: None, data: None, port: 0 });
                if port != 0 {
                    pair.port = port;
                }
                match t.as_str() {
                    "error" => pair.err = Some(inc.id),
                    "data" => pair.data = Some((inc.id, DataReader::new(inc.data))),
                    _ => {}
                }
                let ready = match (pair.err.take(), pair.data.take()) {
                    (Some(e), Some(d))
                        if pair.port != 0 && (ports.is_empty() || ports.contains(&pair.port)) =>
                    {
                        Some((e, d, pair.port))
                    }
                    (e, d) => {
                        pair.err = e;
                        pair.data = d;
                        None
                    }
                };
                if let Some((err_id, (data_id, dr), port)) = ready {
                    tokio::spawn(pf_conn(
                        sess.clone(),
                        err_id,
                        data_id,
                        dr,
                        pod_ip.clone(),
                        port,
                        declared.contains(&port),
                    ));
                }
            }
            _ = dead.recv() => break,
        }
    }
}

async fn pf_conn(
    sess: Session,
    err_id: u32,
    data_id: u32,
    mut dr: DataReader,
    pod_ip: String,
    port: u16,
    declared: bool,
) {
    let finned = Arc::new(AtomicBool::new(false));
    let addr = if !declared {
        Err(std::io::Error::other(
            "port is not declared in the pod spec (containerPort)",
        ))
    } else if pod_ip.is_empty() {
        Err(std::io::Error::other("pod has no IP"))
    } else {
        TcpStream::connect((pod_ip.as_str(), port)).await
    };
    let tcp = match addr {
        Ok(t) => t,
        Err(e) => {
            sess.data(
                err_id,
                format!("error upgrading connection: unable to connect to pod on port {port}: {e}"),
            )
            .await;
            sess.fin(err_id).await;
            sess.rst(data_id).await;
            return;
        }
    };
    sess.fin(err_id).await;
    let (mut tr, mut tw) = tcp.into_split();
    let up_f = finned.clone();
    let up = tokio::spawn(async move {
        let mut buf = vec![0u8; 16 * 1024];
        loop {
            match tr.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if up_f.load(Ordering::SeqCst) {
                        break;
                    }
                    sess.data(data_id, Bytes::copy_from_slice(&buf[..n])).await;
                }
            }
        }
        if !up_f.swap(true, Ordering::SeqCst) {
            sess.fin(data_id).await;
        }
    });
    loop {
        if dr.is_eof() {
            break;
        }
        if dr.fill().await.is_err() {
            break;
        }
        if dr.has_data() {
            let b = dr.take(usize::MAX);
            if tw.write_all(&b).await.is_err() {
                break;
            }
        }
    }
    finned.store(true, Ordering::SeqCst);
    up.abort();
    let _ = tw.shutdown().await;
}
