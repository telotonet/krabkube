use crate::body::Body;
use crate::spdy::{DataReader, Incoming, Session};
use crate::{App, failure, header, not_found_kind, percent_decode, pod_container};
use base64::Engine as _;
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use hyper::body::Incoming as IncomingBody;
use hyper::{Request, Response, StatusCode};
use krab_runtime::{ContainerInfo, ExecHandle, ExecOpts, Runtime};
use serde_json::{Value, json};
use sha1::{Digest, Sha1};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc::{self, Receiver};
use tokio::sync::watch;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::{Role, WebSocketConfig};

const V4: &str = "v4.channel.k8s.io";
const PF: &str = "portforward.k8s.io";
const WS_V1: &str = "channel.k8s.io";
const WS_PF_B64: &str = "v4.base64.channel.k8s.io";
const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
const PF_MAX_PORTS: usize = 64;
const PF_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const COLLECT_TIMEOUT: Duration = Duration::from_secs(30);
const WS_MSG_MAX: usize = 1 << 20;
const WS_QUEUE: usize = 32;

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
                "port" | "ports" => {
                    p.ports
                        .extend(v.split(',').filter_map(|x| x.trim().parse::<u16>().ok()));
                }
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
    let spdy = up
        .split(',')
        .any(|t| t.trim().eq_ignore_ascii_case("spdy/3.1"));
    let ws = up
        .split(',')
        .any(|t| t.trim().eq_ignore_ascii_case("websocket"));
    if !spdy && !ws {
        return failure(
            400,
            "BadRequest",
            &format!("only SPDY/3.1 and websocket upgrades are supported (got \"{up}\")"),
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
    let Some(seat) = app.try_seat() else {
        return failure(
            429,
            "TooManyRequests",
            "too many concurrent stream sessions",
        );
    };
    let cid = info.id.clone();
    if ws {
        let pf = sub == "portforward";
        if !pf && sub != "exec" && sub != "attach" {
            return failure(
                400,
                "BadRequest",
                "only exec, attach and portforward upgrades are supported over websockets",
            );
        }
        let (accept, echo, b64) = if pf {
            if p.ports.is_empty() {
                return failure(400, "BadRequest", "query parameter \"ports\" is required");
            }
            if p.ports.contains(&0) || p.ports.len() > PF_MAX_PORTS {
                return failure(400, "BadRequest", "query parameter \"ports\" is invalid");
            }
            match ws_accept_pf(req.headers()) {
                Ok(v) => v,
                Err(e) => return failure(400, "BadRequest", &e),
            }
        } else {
            match ws_accept(req.headers()) {
                Ok(v) => (v, Some(WS_V1.to_string()), false),
                Err(e) => return failure(400, "BadRequest", &e),
            }
        };
        let upgraded = hyper::upgrade::on(&mut req);
        let mut b = Response::builder()
            .status(StatusCode::SWITCHING_PROTOCOLS)
            .header("upgrade", "websocket")
            .header("connection", "Upgrade")
            .header("sec-websocket-accept", accept);
        if let Some(echo) = &echo {
            b = b.header("sec-websocket-protocol", echo);
        }
        let resp = b.body(Body::full("")).unwrap();
        let (sub, cid, pod) = (sub.to_string(), cid, format!("{ns}/{name}"));
        tokio::spawn(async move {
            let Ok(Ok(io)) = tokio::time::timeout(Duration::from_secs(10), upgraded).await else {
                return;
            };
            let _seat = seat;
            if pf {
                ws_portforward(app, io, pod, info, p.ports, b64).await;
            } else {
                ws_session(app, io, sub, cid, p).await;
            }
        });
        return resp;
    }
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
        let Ok(Ok(io)) = tokio::time::timeout(Duration::from_secs(10), upgraded).await else {
            return;
        };
        let _seat = seat;
        let io = hyper_util::rt::TokioIo::new(io);
        let (sess, accept, dead) = Session::new(io);
        match sub.as_str() {
            "portforward" => portforward(sess.clone(), accept, dead, app, info, p.ports).await,
            "attach" => attach(sess.clone(), accept, dead).await,
            _ => exec(app, sess.clone(), accept, dead, cid, p).await,
        }
        sess.close().await;
    });
    resp
}

fn ws_handshake_key(headers: &hyper::HeaderMap) -> Result<String, String> {
    if !header_tokens(headers, "connection")
        .iter()
        .any(|t| t.eq_ignore_ascii_case("upgrade"))
    {
        return Err("Connection must include the Upgrade token".to_string());
    }
    let mut keys = headers.get_all("sec-websocket-key").iter();
    let key = keys
        .next()
        .and_then(|v| v.to_str().ok())
        .filter(|v| !v.is_empty())
        .ok_or_else(|| "missing Sec-WebSocket-Key".to_string())?;
    if keys.next().is_some() {
        return Err("duplicated Sec-WebSocket-Key".to_string());
    }
    if base64::engine::general_purpose::STANDARD
        .decode(key)
        .map_or(true, |b| b.len() != 16)
    {
        return Err("Sec-WebSocket-Key must be base64 of 16 bytes".to_string());
    }
    if headers
        .get("sec-websocket-version")
        .and_then(|v| v.to_str().ok())
        != Some("13")
    {
        return Err("Sec-WebSocket-Version must be 13".to_string());
    }
    Ok(key.to_string())
}

fn ws_reply(key: &str) -> String {
    let mut h = Sha1::new();
    h.update(key.as_bytes());
    h.update(WS_GUID.as_bytes());
    base64::engine::general_purpose::STANDARD.encode(h.finalize())
}

fn ws_accept(headers: &hyper::HeaderMap) -> Result<String, String> {
    let key = ws_handshake_key(headers)?;
    let mut offered = headers
        .get("sec-websocket-protocol")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .split(',')
        .map(str::trim)
        .filter(|p| !p.is_empty());
    if !offered.any(|p| p == WS_V1) {
        return Err(format!("websocket subprotocol \"{WS_V1}\" is required"));
    }
    Ok(ws_reply(&key))
}

fn ws_accept_pf(headers: &hyper::HeaderMap) -> Result<(String, Option<String>, bool), String> {
    let key = ws_handshake_key(headers)?;
    let reply = ws_reply(&key);
    let Some(hv) = headers.get("sec-websocket-protocol") else {
        return Ok((reply, None, false));
    };
    let offered = hv
        .to_str()
        .map_err(|_| "invalid Sec-WebSocket-Protocol header".to_string())?;
    let mut empty = true;
    for p in offered.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        empty = false;
        if p == V4 {
            return Ok((reply, Some(p.to_string()), false));
        }
        if p == WS_PF_B64 {
            return Ok((reply, Some(p.to_string()), true));
        }
    }
    if empty {
        return Ok((reply, None, false));
    }
    Err(format!("websocket subprotocol \"{V4}\" is required"))
}

fn header_tokens(headers: &hyper::HeaderMap, name: &str) -> Vec<String> {
    headers
        .get_all(name)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
        .collect()
}

fn parse_resize(v: &Value) -> Option<(u32, u32)> {
    let pick = |lower: &str, upper: &str| {
        v[lower].as_u64().or_else(|| v[upper].as_u64()).unwrap_or(0) as u32
    };
    let (w, h) = (pick("width", "Width"), pick("height", "Height"));
    (w != 0 && h != 0).then_some((w, h))
}

/// Cap for the SPDY resize channel's leftover buffer. Resize frames are a
/// few dozen bytes of JSON; anything unparsed past this is garbage, not a
/// frame split across chunks.
const RESIZE_BUF_MAX: usize = 1 << 12;

/// Parses whole resize frames out of `buf`, consuming them, and returns the
/// parsed sizes plus `true` when leftover garbage exceeds `RESIZE_BUF_MAX`.
fn drain_resize_frames(buf: &mut Vec<u8>) -> (Vec<(u32, u32)>, bool) {
    let mut consumed = 0usize;
    let mut sizes = Vec::new();
    {
        let mut iter = serde_json::Deserializer::from_slice(buf).into_iter::<Value>();
        while let Some(Ok(v)) = iter.next() {
            consumed = iter.byte_offset();
            if let Some(wh) = parse_resize(&v) {
                sizes.push(wh);
            }
        }
    }
    if consumed > 0 {
        buf.drain(..consumed);
    }
    let over = buf.len() > RESIZE_BUF_MAX;
    (sizes, over)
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
    // exec reads no more streams: release queued unaccepted Incomings so
    // their buffered data goes now instead of with the session.
    while accept.try_recv().is_ok() {}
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
                let (sizes, over) = drain_resize_frames(&mut buf);
                if over {
                    break;
                }
                for (w, h) in sizes {
                    let _ = app.rt.exec_resize(&exec_id, w, h).await;
                }
            }
        });
    }

    drop(fin_tx);
    loop {
        tokio::select! {
            v = fin_rx.recv() => if v.is_none() { break },
            _ = dead.recv() => return,
            inc = accept.recv() => match inc {
                Some(_) => {},
                None => return,
            },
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

enum Out {
    Data(Bytes),
    Close,
}

enum In {
    Stdin(Bytes),
    Resize(u32, u32),
    Dead,
}

fn channel_frame(ch: u8, body: Bytes) -> Bytes {
    let mut v = Vec::with_capacity(body.len() + 1);
    v.push(ch);
    v.extend_from_slice(&body);
    Bytes::from(v)
}

async fn ws_session<R: Runtime>(
    app: Arc<App<R>>,
    io: hyper::upgrade::Upgraded,
    sub: String,
    cid: String,
    p: Params,
) {
    let cfg = WebSocketConfig::default()
        .max_message_size(Some(WS_MSG_MAX))
        .max_frame_size(Some(WS_MSG_MAX))
        .max_write_buffer_size(WS_MSG_MAX);
    let ws =
        WebSocketStream::from_raw_socket(hyper_util::rt::TokioIo::new(io), Role::Server, Some(cfg))
            .await;
    let (mut sink, mut stream) = ws.split();
    let (tx, mut rx) = mpsc::channel::<Out>(WS_QUEUE);
    let writer = tokio::spawn(async move {
        while let Some(item) = rx.recv().await {
            let msg = match item {
                Out::Data(b) => Message::binary(b),
                Out::Close => break,
            };
            if sink.send(msg).await.is_err() {
                break;
            }
        }
        let _ = sink.send(Message::Close(None)).await;
        let _ = sink.close().await;
    });
    if sub == "attach" {
        let msg = channel_frame(
            3,
            failure_status("NotImplemented", "attach is not supported yet"),
        );
        let _ = tx.send(Out::Data(msg)).await;
        let _ = tx.send(Out::Close).await;
        drop(tx);
        let _ = writer.await;
        return;
    }
    let (itx, mut irx) = mpsc::channel::<In>(8);
    let reader = tokio::spawn(async move {
        while let Some(msg) = stream.next().await {
            let msg = match msg {
                Ok(m) => m,
                Err(_) => break,
            };
            let inb = match msg {
                Message::Ping(_) | Message::Pong(_) => continue,
                Message::Close(_) => break,
                Message::Binary(b) => match b.as_ref().split_first() {
                    Some((0, rest)) => In::Stdin(Bytes::copy_from_slice(rest)),
                    Some((4, rest)) => {
                        let Ok(v) = serde_json::from_slice::<Value>(rest) else {
                            continue;
                        };
                        match parse_resize(&v) {
                            Some((w, h)) => In::Resize(w, h),
                            None => continue,
                        }
                    }
                    _ => continue,
                },
                _ => continue,
            };
            if itx.send(inb).await.is_err() {
                break;
            }
        }
        let _ = itx.send(In::Dead).await;
    });
    let opts = ExecOpts {
        cmd: p.command,
        tty: p.tty,
        stdin: p.stdin,
    };
    let ExecHandle {
        exec_id,
        stdout: mut cout,
        stderr: mut cerr,
        stdin: mut cin,
        hold: _hold,
    } = match app.rt.exec_stream(&cid, &opts).await {
        Ok(h) => h,
        Err(e) => {
            let msg = channel_frame(
                3,
                failure_status("InternalError", &format!("exec failed: {e}")),
            );
            let _ = tx.send(Out::Data(msg)).await;
            let _ = tx.send(Out::Close).await;
            drop(tx);
            let _ = writer.await;
            reader.abort();
            return;
        }
    };
    if !p.stdin
        && let Some(mut si) = cin.take()
    {
        tokio::spawn(async move {
            let _ = si.shutdown().await;
        });
    }
    let (fin_tx, mut fin_rx) = mpsc::unbounded_channel::<()>();
    {
        let tx = tx.clone();
        let fin = fin_tx.clone();
        tokio::spawn(async move {
            while let Some(b) = cout.recv().await {
                if tx.send(Out::Data(channel_frame(1, b))).await.is_err() {
                    break;
                }
            }
            drop(fin);
        });
    }
    if p.stderr && !p.tty {
        let tx = tx.clone();
        let fin = fin_tx.clone();
        tokio::spawn(async move {
            while let Some(b) = cerr.recv().await {
                if tx.send(Out::Data(channel_frame(2, b))).await.is_err() {
                    break;
                }
            }
            drop(fin);
        });
    } else {
        let fin = fin_tx.clone();
        tokio::spawn(async move {
            while cerr.recv().await.is_some() {}
            drop(fin);
        });
    }
    drop(fin_tx);
    loop {
        tokio::select! {
            v = fin_rx.recv() => if v.is_none() { break },
            inb = irx.recv() => match inb {
                None | Some(In::Dead) => {
                    drop(tx);
                    writer.abort();
                    reader.abort();
                    return;
                }
                Some(In::Stdin(b)) => {
                    if let Some(si) = cin.as_mut()
                        && (si.write_all(&b).await.is_err() || si.flush().await.is_err())
                    {
                        break;
                    }
                }
                Some(In::Resize(w, h)) => {
                    let _ = app.rt.exec_resize(&exec_id, w, h).await;
                }
            },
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
    if code != 0 {
        let _ = tx
            .send(Out::Data(channel_frame(3, exit_status(code))))
            .await;
    }
    let _ = tx.send(Out::Close).await;
    drop(tx);
    let _ = writer.await;
    reader.abort();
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

async fn ws_portforward<R: Runtime>(
    app: Arc<App<R>>,
    io: hyper::upgrade::Upgraded,
    pod: String,
    info: ContainerInfo,
    ports: Vec<u16>,
    b64: bool,
) {
    let cfg = WebSocketConfig::default()
        .max_message_size(Some(WS_MSG_MAX))
        .max_frame_size(Some(WS_MSG_MAX))
        .max_write_buffer_size(WS_MSG_MAX);
    let ws =
        WebSocketStream::from_raw_socket(hyper_util::rt::TokioIo::new(io), Role::Server, Some(cfg))
            .await;
    let (mut sink, mut stream) = ws.split();
    let (tx, mut rx) = mpsc::channel::<Out>(WS_QUEUE);
    let writer = tokio::spawn(async move {
        while let Some(item) = rx.recv().await {
            let msg = match item {
                Out::Data(b) if b64 => {
                    Message::Text(base64::engine::general_purpose::STANDARD.encode(&b).into())
                }
                Out::Data(b) => Message::binary(b),
                Out::Close => break,
            };
            if sink.send(msg).await.is_err() {
                break;
            }
        }
        let _ = sink.send(Message::Close(None)).await;
        let _ = sink.close().await;
    });
    for (i, port) in ports.iter().enumerate() {
        let hdr = Bytes::copy_from_slice(&port.to_le_bytes());
        for ch in [(i as u8) * 2, (i as u8) * 2 + 1] {
            if tx
                .send(Out::Data(channel_frame(ch, hdr.clone())))
                .await
                .is_err()
            {
                return;
            }
        }
    }
    let (senders, receivers): (Vec<_>, Vec<_>) = (0..ports.len()).map(|_| mpsc::channel(8)).unzip();
    let (live, closed) = watch::channel(());
    let reader = tokio::spawn(async move {
        while let Some(msg) = stream.next().await {
            let b = match msg {
                Ok(Message::Binary(b)) => b,
                Ok(Message::Text(t)) => {
                    match base64::engine::general_purpose::STANDARD.decode(t.as_bytes()) {
                        Ok(v) => Bytes::from(v),
                        Err(_) => continue,
                    }
                }
                Ok(Message::Close(_)) | Err(_) => break,
                _ => continue,
            };
            let Some((&ch, rest)) = b.as_ref().split_first() else {
                continue;
            };
            let idx = ch as usize / 2;
            if ch % 2 != 0 || idx >= senders.len() {
                continue;
            }
            let _ = senders[idx].send(Bytes::copy_from_slice(rest)).await;
        }
        drop(live);
    });
    let mut handles = Vec::new();
    for (i, rrx) in receivers.into_iter().enumerate() {
        let (tx, app, pod, info) = (tx.clone(), app.clone(), pod.clone(), info.clone());
        let port = ports[i];
        let closed = closed.clone();
        handles.push(tokio::spawn(async move {
            pf_ws_pair(app, tx, rrx, pod, info, (port, i), closed).await;
        }));
    }
    for h in handles {
        let _ = h.await;
    }
    drop(tx);
    let _ = writer.await;
    reader.abort();
}

async fn forward_connect(
    dial: impl Future<Output = std::io::Result<Box<dyn krab_runtime::Duplex>>>,
    mut closed: watch::Receiver<()>,
) -> Option<std::io::Result<Box<dyn krab_runtime::Duplex>>> {
    tokio::select! {
        biased;
        _ = closed.changed() => None,
        result = tokio::time::timeout(PF_CONNECT_TIMEOUT, dial) => {
            Some(result.unwrap_or_else(|e| Err(std::io::Error::new(std::io::ErrorKind::TimedOut, e))))
        }
    }
}

async fn pf_ws_pair<R: Runtime>(
    app: Arc<App<R>>,
    tx: mpsc::Sender<Out>,
    mut rx: mpsc::Receiver<Bytes>,
    pod: String,
    info: ContainerInfo,
    (port, idx): (u16, usize),
    closed: watch::Receiver<()>,
) {
    let ech = (idx as u8) * 2 + 1;
    let dch = (idx as u8) * 2;
    let connected = tokio::select! {
        _ = tx.closed() => return,
        result = forward_connect(app.rt.pod_dial(&info, port), closed) => result,
    };
    let Some(connected) = connected else { return };
    let tcp = match connected {
        Ok(t) => t,
        Err(e) => {
            let msg = format!("error forwarding port {port} to pod {pod}: {e}");
            let _ = tx
                .send(Out::Data(channel_frame(ech, Bytes::from(msg))))
                .await;
            return;
        }
    };
    let (mut tr, mut tw) = tokio::io::split(tcp);
    let mut buf = vec![0u8; 16 * 1024];
    loop {
        tokio::select! {
            biased;
            b = rx.recv() => match b {
                None => break,
                Some(b) => {
                    if tw.write_all(&b).await.is_err() || tw.flush().await.is_err() {
                        break;
                    }
                }
            },
            r = tr.read(&mut buf) => match r {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let frame = channel_frame(dch, Bytes::copy_from_slice(&buf[..n]));
                    if tx.send(Out::Data(frame)).await.is_err() {
                        break;
                    }
                }
            },
        }
    }
}

struct PfPair {
    err: Option<u32>,
    data: Option<(u32, DataReader)>,
    port: u16,
}

async fn portforward<R: Runtime>(
    sess: Session,
    mut accept: Receiver<Incoming>,
    mut dead: Receiver<()>,
    app: Arc<App<R>>,
    info: ContainerInfo,
    ports: Vec<u16>,
) {
    let mut pairs: HashMap<String, PfPair> = HashMap::new();
    let (_live, closed) = watch::channel(());
    loop {
        tokio::select! {
            inc = accept.recv() => {
                let Some(inc) = inc else { break };
                sess.reply(inc.id, vec![]).await;
                let t = inc.header("streamtype").unwrap_or("").to_string();
                let rid = inc.header("requestid").unwrap_or("0").to_string();
                let port = inc.header("port").and_then(|s| s.parse::<u16>().ok()).unwrap_or(0);
                let mut pair = pairs.remove(&rid).unwrap_or(PfPair { err: None, data: None, port: 0 });
                if port != 0 {
                    pair.port = port;
                }
                match t.as_str() {
                    "error" => pair.err = Some(inc.id),
                    "data" => pair.data = Some((inc.id, DataReader::new(inc.data))),
                    _ => {
                        sess.rst(inc.id).await;
                        pairs.insert(rid, pair);
                        continue;
                    }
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
                        pairs.insert(rid, pair);
                        None
                    }
                };
                if let Some((err_id, (data_id, dr), port)) = ready {
                    tokio::spawn(pf_conn(
                        sess.clone(),
                        (err_id, data_id),
                        dr,
                        app.clone(),
                        info.clone(),
                        port,
                        closed.clone(),
                    ));
                }
            }
            _ = dead.recv() => break,
        }
    }
}

async fn pf_conn<R: Runtime>(
    sess: Session,
    (err_id, data_id): (u32, u32),
    mut dr: DataReader,
    app: Arc<App<R>>,
    info: ContainerInfo,
    port: u16,
    closed: watch::Receiver<()>,
) {
    let finned = Arc::new(AtomicBool::new(false));
    let Some(connected) = forward_connect(app.rt.pod_dial(&info, port), closed).await else {
        return;
    };
    let tcp = match connected {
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
    let (mut tr, mut tw) = tokio::io::split(tcp);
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Config;
    use krab_runtime::{ContainerInfo, LogOpts};
    use krab_store::MemStore;
    use std::io;
    use std::pin::Pin;
    use std::sync::Mutex;
    use std::task::{Context, Poll};
    use tokio::io::AsyncWrite;
    use tokio::net::{TcpListener, TcpStream};
    use tokio_tungstenite::{MaybeTlsStream, connect_async};

    struct ChanWrite(mpsc::Sender<Bytes>);

    impl AsyncWrite for ChanWrite {
        fn poll_write(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            match self.0.try_send(Bytes::copy_from_slice(buf)) {
                Ok(()) => Poll::Ready(Ok(buf.len())),
                Err(mpsc::error::TrySendError::Full(_)) => {
                    cx.waker().wake_by_ref();
                    Poll::Pending
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    Poll::Ready(Err(io::Error::other("closed")))
                }
            }
        }

        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            let _ = Pin::into_inner(self);
            Poll::Ready(Ok(()))
        }
    }

    #[derive(Default)]
    struct Echo {
        codes: Mutex<HashMap<String, i64>>,
        ip: Option<String>,
    }

    fn managed(ip: &str) -> ContainerInfo {
        ContainerInfo {
            id: "cid1".into(),
            name: "/krab_d_p_c".into(),
            state: "running".into(),
            ip: ip.into(),
            labels: [
                ("krab.io/managed".to_string(), "true".to_string()),
                ("krab.io/pod".to_string(), "p".to_string()),
                ("krab.io/namespace".to_string(), "d".to_string()),
                ("krab.io/uid".to_string(), "u1".to_string()),
                ("krab.io/container".to_string(), "c".to_string()),
            ]
            .into_iter()
            .collect(),
            ..Default::default()
        }
    }

    impl Runtime for Echo {
        fn name(&self) -> &str {
            "echo"
        }

        async fn list(&self) -> io::Result<Vec<ContainerInfo>> {
            Ok(vec![managed(self.ip.as_deref().unwrap_or("10.42.0.2"))])
        }

        async fn inspect(&self, info: &mut ContainerInfo) -> io::Result<()> {
            *info = managed(self.ip.as_deref().unwrap_or("10.42.0.2"));
            Ok(())
        }

        async fn logs(&self, _: &ContainerInfo, _: &LogOpts) -> io::Result<mpsc::Receiver<Bytes>> {
            Err(io::Error::other("no logs"))
        }

        async fn exec_stream(&self, id: &str, opts: &ExecOpts) -> io::Result<ExecHandle> {
            if opts.cmd.first().map(String::as_str) == Some("boom") {
                return Err(io::Error::other("boom"));
            }
            let (otx, orx) = mpsc::channel::<Bytes>(4);
            let (etx, erx) = mpsc::channel::<Bytes>(4);
            let mut code = 0i64;
            let stdin = match opts.cmd.first().map(String::as_str) {
                Some("fail") => {
                    code = 7;
                    drop((otx, etx));
                    None
                }
                Some("cat") => {
                    let (itx, mut irx) = mpsc::channel::<Bytes>(4);
                    tokio::spawn(async move {
                        while let Some(b) = irx.recv().await {
                            if otx.send(b).await.is_err() {
                                break;
                            }
                        }
                        drop(etx);
                    });
                    Some(Box::new(ChanWrite(itx)) as Box<dyn AsyncWrite + Unpin + Send>)
                }
                _ => {
                    tokio::spawn(async move {
                        let _ = otx.send(Bytes::from_static(b"out\n")).await;
                        let _ = etx.send(Bytes::from_static(b"err\n")).await;
                    });
                    None
                }
            };
            self.codes.lock().unwrap().insert(id.to_string(), code);
            Ok(ExecHandle {
                exec_id: id.to_string(),
                stdout: orx,
                stderr: erx,
                stdin,
                hold: None,
            })
        }

        async fn exec_exit_code(&self, id: &str) -> io::Result<i64> {
            self.codes
                .lock()
                .unwrap()
                .get(id)
                .copied()
                .ok_or_else(|| io::Error::other("unknown exec"))
        }
    }

    fn app() -> Arc<App<Echo>> {
        let store = MemStore::new(1 << 20, 64);
        let pod = json!({
            "metadata": {"name": "p", "namespace": "d", "uid": "u1"},
            "spec": {"containers": [{"name": "c", "image": "busybox"}]}
        });
        store.put("pods/d/p", |_| {
            Bytes::from(serde_json::to_vec(&pod).unwrap())
        });
        App::new(Config::default(), Echo::default(), store)
    }

    #[tokio::test]
    async fn pod_container_resolves_mirror_pods_by_config_mirror_uid() {
        let store = MemStore::new(1 << 20, 64);
        let pod = json!({
            "metadata": {
                "name": "p", "namespace": "d", "uid": "api-uid",
                "annotations": {
                    "kubernetes.io/config.source": "file",
                    "kubernetes.io/config.mirror": "u1"
                }
            },
            "spec": {"containers": [{"name": "c", "image": "busybox"}]}
        });
        store.put("pods/d/p", |_| {
            Bytes::from(serde_json::to_vec(&pod).unwrap())
        });
        let app = App::new(Config::default(), Echo::default(), store);
        let v: Value = serde_json::from_slice(&app.store.get("pods/d/p").unwrap()).unwrap();
        let (info, managed) = pod_container(&app, &v, None).await.unwrap();
        assert_eq!(info.id, "cid1");
        assert!(managed);
        let spoof = json!({
            "metadata": {
                "name": "evil", "namespace": "evil", "uid": "api-uid",
                "annotations": {"kubernetes.io/config.mirror": "u1"}
            },
            "spec": {"containers": [{"name": "c", "image": "busybox"}]}
        });
        assert!(pod_container(&app, &spoof, None).await.is_err());
    }

    async fn ws_server(app: Arc<App<Echo>>, sub: &str) -> String {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let sub = sub.to_string();
        tokio::spawn(async move {
            loop {
                let Ok((tcp, _)) = l.accept().await else {
                    return;
                };
                let app = app.clone();
                let sub = sub.clone();
                tokio::spawn(async move {
                    let svc = hyper::service::service_fn(move |req| {
                        let app = app.clone();
                        let sub = sub.clone();
                        async move {
                            Ok::<_, std::convert::Infallible>(
                                handle(app, req, "d", "p", &sub).await,
                            )
                        }
                    });
                    let b = hyper_util::server::conn::auto::Builder::new(
                        hyper_util::rt::TokioExecutor::new(),
                    );
                    let _ = b
                        .serve_connection_with_upgrades(hyper_util::rt::TokioIo::new(tcp), svc)
                        .await;
                });
            }
        });
        format!("ws://{addr}/exec/d/p/c")
    }

    type Client = WebSocketStream<MaybeTlsStream<TcpStream>>;

    fn client_request(base: &str, query: &str, proto: &str) -> Request<()> {
        let host = base
            .trim_start_matches("ws://")
            .split('/')
            .next()
            .unwrap()
            .to_string();
        Request::builder()
            .method("GET")
            .uri(format!("{base}?{query}"))
            .header("host", host)
            .header("upgrade", "websocket")
            .header("connection", "Upgrade")
            .header("sec-websocket-version", "13")
            .header(
                "sec-websocket-key",
                tokio_tungstenite::tungstenite::handshake::client::generate_key(),
            )
            .header("sec-websocket-protocol", proto)
            .body(())
            .unwrap()
    }

    async fn dial(base: &str, query: &str, proto: &str) -> (Client, Response<Option<Vec<u8>>>) {
        match connect_async(client_request(base, query, proto)).await {
            Ok(v) => v,
            Err(e) => panic!("websocket dial: {e}"),
        }
    }

    async fn collect(mut ws: Client) -> (Vec<u8>, Vec<u8>, Option<Value>) {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let mut error = None;
        loop {
            let m = match tokio::time::timeout(Duration::from_secs(10), ws.next()).await {
                Err(_) => panic!("stream stalled without a close frame"),
                Ok(None) => panic!("stream ended without a close frame"),
                Ok(Some(Err(e))) => panic!("stream error: {e}"),
                Ok(Some(Ok(m))) => m,
            };
            match m {
                Message::Binary(b) => match b.split_first() {
                    Some((1, rest)) => out.extend_from_slice(rest),
                    Some((2, rest)) => err.extend_from_slice(rest),
                    Some((3, rest)) => error = serde_json::from_slice(rest).ok(),
                    _ => {}
                },
                Message::Close(_) => break,
                _ => {}
            }
        }
        (out, err, error)
    }

    #[test]
    fn params_accept_port_and_ports() {
        let a = Params::parse(Some("port=80&port=443"));
        let b = Params::parse(Some("ports=80,443"));
        assert_eq!(a.ports, vec![80, 443]);
        assert_eq!(b.ports, vec![80, 443]);
        assert!(Params::parse(Some("tcp=80")).ports.is_empty());
    }

    #[tokio::test]
    async fn port_forward_stops_waiting_for_a_connection_when_the_session_closes() {
        let (live, closed) = watch::channel(());
        let mut connect = std::pin::pin!(forward_connect(std::future::pending(), closed));
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(connect.as_mut().poll(&mut cx).is_pending());
        drop(live);
        assert!(connect.await.is_none());
    }

    #[tokio::test]
    async fn ws_exec_streams_stdout_stderr_and_closes_on_success() {
        let base = ws_server(app(), "exec").await;
        let (ws, resp) = dial(
            &base,
            "command=out&stdout=true&stderr=true",
            "channel.k8s.io",
        )
        .await;
        assert_eq!(resp.status(), StatusCode::SWITCHING_PROTOCOLS);
        assert_eq!(resp.headers()["sec-websocket-protocol"], WS_V1);
        let (out, err, error) = collect(ws).await;
        assert_eq!(out, b"out\n");
        assert_eq!(err, b"err\n");
        assert!(error.is_none());
    }

    #[tokio::test]
    async fn ws_exec_nonzero_exit_reports_error_channel() {
        let base = ws_server(app(), "exec").await;
        let (ws, resp) = dial(
            &base,
            "command=fail&stdout=true&stderr=true",
            "channel.k8s.io",
        )
        .await;
        assert_eq!(resp.status(), StatusCode::SWITCHING_PROTOCOLS);
        let (out, err, error) = collect(ws).await;
        assert!(out.is_empty());
        assert!(err.is_empty());
        let error = error.expect("channel 3 status");
        assert_eq!(error["status"], "Failure");
        assert_eq!(error["reason"], "NonZeroExitCode");
        assert_eq!(error["details"]["causes"][0]["message"], "7");
    }

    #[tokio::test]
    async fn ws_exec_forwards_stdin_channel() {
        let base = ws_server(app(), "exec").await;
        let (mut ws, resp) = dial(
            &base,
            "command=cat&stdin=true&stdout=true&stderr=true",
            "channel.k8s.io",
        )
        .await;
        assert_eq!(resp.status(), StatusCode::SWITCHING_PROTOCOLS);
        ws.send(Message::binary(vec![0, b'h', b'i'])).await.unwrap();
        let mut out = Vec::new();
        while !out.contains(&b'i') {
            match tokio::time::timeout(Duration::from_secs(10), ws.next()).await {
                Err(_) => panic!("no stdout echo within timeout"),
                Ok(Some(Ok(Message::Binary(b)))) => {
                    if let Some((1, rest)) = b.split_first() {
                        out.extend_from_slice(rest);
                    }
                }
                Ok(other) => panic!("unexpected message: {other:?}"),
            }
        }
        assert_eq!(out, b"hi");
        ws.close(None).await.unwrap();
    }

    #[tokio::test]
    async fn ws_exec_rejects_unsupported_subprotocol() {
        let base = ws_server(app(), "exec").await;
        let e = match connect_async(client_request(&base, "command=out", "v4.channel.k8s.io")).await
        {
            Ok(_) => panic!("handshake must be rejected"),
            Err(e) => e.to_string(),
        };
        assert!(e.contains("400"), "{e}");
    }

    #[tokio::test]
    async fn ws_exec_start_failure_reports_status_and_closes() {
        let base = ws_server(app(), "exec").await;
        let (ws, resp) = dial(&base, "command=boom&stdout=true", "channel.k8s.io").await;
        assert_eq!(resp.status(), StatusCode::SWITCHING_PROTOCOLS);
        let (_, _, error) = collect(ws).await;
        let error = error.expect("channel 3 status");
        assert_eq!(error["status"], "Failure");
        assert_eq!(error["reason"], "InternalError");
    }

    #[tokio::test]
    async fn ws_attach_reports_not_implemented_and_closes() {
        let base = ws_server(app(), "attach").await;
        let (ws, resp) = dial(&base, "stdin=true&stdout=true", "channel.k8s.io").await;
        assert_eq!(resp.status(), StatusCode::SWITCHING_PROTOCOLS);
        let (out, err, error) = collect(ws).await;
        assert!(out.is_empty() && err.is_empty());
        let error = error.expect("channel 3 status");
        assert_eq!(error["reason"], "NotImplemented");
    }

    fn app_pf(port: u16) -> Arc<App<Echo>> {
        let store = MemStore::new(1 << 20, 64);
        let pod = json!({
            "metadata": {"name": "p", "namespace": "d", "uid": "u1"},
            "spec": {"containers": [{"name": "c", "image": "busybox",
                "ports": [{"containerPort": port}]}]}
        });
        store.put("pods/d/p", |_| {
            Bytes::from(serde_json::to_vec(&pod).unwrap())
        });
        App::new(
            Config::default(),
            Echo {
                ip: Some("127.0.0.1".into()),
                ..Default::default()
            },
            store,
        )
    }

    async fn fake_pod() -> (u16, tokio::task::JoinHandle<()>) {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        let h = tokio::spawn(async move {
            let Ok((mut t, _)) = l.accept().await else {
                return;
            };
            let mut buf = [0u8; 8];
            let n = t.read(&mut buf).await.unwrap_or(0);
            if n > 0 {
                let _ = t.write_all(&[b'x'; 100]).await;
                let _ = t.flush().await;
            }
        });
        (port, h)
    }

    async fn pf_msg(ws: &mut Client) -> Vec<u8> {
        match tokio::time::timeout(Duration::from_secs(10), ws.next()).await {
            Err(_) => panic!("portforward stream stalled"),
            Ok(None) | Ok(Some(Err(_))) => panic!("portforward stream error"),
            Ok(Some(Ok(Message::Binary(b)))) => b.to_vec(),
            Ok(Some(Ok(Message::Text(t)))) => base64::engine::general_purpose::STANDARD
                .decode(t.as_bytes())
                .unwrap(),
            Ok(Some(Ok(m))) => panic!("unexpected message: {m:?}"),
        }
    }

    #[tokio::test]
    async fn ws_portforward_announces_ports_and_proxies_tcp() {
        let (port, pod) = fake_pod().await;
        let base = ws_server(app_pf(port), "portforward").await;
        let (mut ws, resp) = dial(&base, &format!("ports={port}"), "v4.channel.k8s.io").await;
        assert_eq!(resp.status(), StatusCode::SWITCHING_PROTOCOLS);
        assert_eq!(
            resp.headers()["sec-websocket-protocol"],
            "v4.channel.k8s.io"
        );
        let a = pf_msg(&mut ws).await;
        assert_eq!(a, vec![0, (port & 0xff) as u8, (port >> 8) as u8]);
        let a = pf_msg(&mut ws).await;
        assert_eq!(a, vec![1, (port & 0xff) as u8, (port >> 8) as u8]);
        ws.send(Message::binary(vec![0, b'd', b'e', b'f']))
            .await
            .unwrap();
        let mut data = Vec::new();
        loop {
            let m = pf_msg(&mut ws).await;
            match m.split_first() {
                Some((0, rest)) => data.extend_from_slice(rest),
                Some((1, _)) | Some((2, _)) | Some((3, _)) => {}
                _ => panic!("unexpected channel in {m:?}"),
            }
            if data.len() >= 100 {
                break;
            }
        }
        assert_eq!(data, vec![b'x'; 100]);
        pod.abort();
    }

    #[tokio::test]
    async fn ws_portforward_closes_when_the_pod_hang_up() {
        let (port, pod) = fake_pod().await;
        let base = ws_server(app_pf(port), "portforward").await;
        let (mut ws, _) = dial(&base, &format!("ports={port}"), "v4.channel.k8s.io").await;
        pf_msg(&mut ws).await;
        pf_msg(&mut ws).await;
        ws.send(Message::binary(vec![0, b'd', b'e', b'f']))
            .await
            .unwrap();
        loop {
            match tokio::time::timeout(Duration::from_secs(10), ws.next()).await {
                Err(_) => panic!("no close frame after the pod hung up"),
                Ok(None) => break,
                Ok(Some(Ok(Message::Close(_)))) => break,
                Ok(Some(Ok(_))) => {}
                Ok(Some(Err(_))) => break,
            }
        }
        pod.abort();
    }

    #[tokio::test]
    async fn ws_portforward_base64_uses_text_frames() {
        let (port, pod) = fake_pod().await;
        let base = ws_server(app_pf(port), "portforward").await;
        let (mut ws, resp) =
            dial(&base, &format!("ports={port}"), "v4.base64.channel.k8s.io").await;
        assert_eq!(
            resp.headers()["sec-websocket-protocol"],
            "v4.base64.channel.k8s.io"
        );
        let a = pf_msg(&mut ws).await;
        assert_eq!(a[0], 0);
        ws.send(Message::Text(
            base64::engine::general_purpose::STANDARD
                .encode([0u8, b'd', b'e', b'f'])
                .into(),
        ))
        .await
        .unwrap();
        let mut data = Vec::new();
        while data.len() < 100 {
            let m = pf_msg(&mut ws).await;
            if let Some((0, rest)) = m.split_first() {
                data.extend_from_slice(rest);
            }
        }
        assert_eq!(data, vec![b'x'; 100]);
        pod.abort();
    }

    #[tokio::test]
    async fn ws_portforward_reports_connect_failure_on_the_error_channel() {
        let base = ws_server(app_pf(18080), "portforward").await;
        let (mut ws, _) = dial(&base, "ports=18081", "v4.channel.k8s.io").await;
        let a = pf_msg(&mut ws).await;
        let le = 18081u16.to_le_bytes();
        assert_eq!(a, vec![0, le[0], le[1]]);
        let a = pf_msg(&mut ws).await;
        assert_eq!(a[0], 1);
        let e = pf_msg(&mut ws).await;
        assert_eq!(e[0], 1);
        let msg = String::from_utf8_lossy(&e[1..]);
        assert!(
            msg.contains("error forwarding port 18081 to pod d/p")
                && msg.to_lowercase().contains("connection refused"),
            "{msg}"
        );
    }

    #[tokio::test]
    async fn ws_portforward_forwards_port_without_container_port_decl() {
        let store = MemStore::new(1 << 20, 64);
        let pod = json!({
            "metadata": {"name": "p", "namespace": "d", "uid": "u1"},
            "spec": {"containers": [{"name": "c", "image": "busybox"}]}
        });
        store.put("pods/d/p", |_| {
            Bytes::from(serde_json::to_vec(&pod).unwrap())
        });
        let app = App::new(
            Config::default(),
            Echo {
                ip: Some("127.0.0.1".into()),
                ..Default::default()
            },
            store,
        );
        let (port, pod) = fake_pod().await;
        let base = ws_server(app, "portforward").await;
        let q = format!("ports={port}");
        let (mut ws, _) = dial(&base, &q, "v4.channel.k8s.io").await;
        pf_msg(&mut ws).await;
        pf_msg(&mut ws).await;
        ws.send(Message::Binary(Bytes::from_static(&[0, b'd', b'e', b'f'])))
            .await
            .unwrap();
        let mut data = Vec::new();
        while data.len() < 100 {
            let m = ws.next().await.unwrap().unwrap();
            if let Message::Binary(b) = m {
                let (ch, rest) = b.split_first().unwrap();
                assert_eq!(*ch, 0);
                data.extend_from_slice(rest);
            }
        }
        assert_eq!(data, vec![b'x'; 100]);
        pod.abort();
    }

    #[tokio::test]
    async fn ws_portforward_rejects_unsupported_subprotocol() {
        let base = ws_server(app(), "portforward").await;
        for proto in ["channel.k8s.io", "portforward.k8s.io"] {
            let e = match connect_async(client_request(&base, "ports=80", proto)).await {
                Ok(_) => panic!("unsupported subprotocol {proto} must be rejected"),
                Err(e) => e.to_string(),
            };
            assert!(e.contains("400"), "{e}");
        }
    }

    #[tokio::test]
    async fn ws_portforward_requires_ports_parameter() {
        let base = ws_server(app(), "portforward").await;
        for q in ["", "ports=", "ports=0"] {
            let e = match connect_async(client_request(&base, q, "v4.channel.k8s.io")).await {
                Ok(_) => panic!("query {q:?} must be rejected before the upgrade"),
                Err(e) => e.to_string(),
            };
            assert!(e.contains("400"), "{e}");
        }
    }

    #[tokio::test]
    async fn ws_client_disconnect_releases_seat() {
        let app = app();
        assert_eq!(app.seats.available_permits(), 64);
        let base = ws_server(app.clone(), "exec").await;
        let (mut ws, resp) = dial(
            &base,
            "command=cat&stdin=true&stdout=true",
            "channel.k8s.io",
        )
        .await;
        assert_eq!(resp.status(), StatusCode::SWITCHING_PROTOCOLS);
        assert_eq!(app.seats.available_permits(), 63);
        ws.close(None).await.unwrap();
        drop(ws);
        for _ in 0..100 {
            if app.seats.available_permits() == 64 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(app.seats.available_permits(), 64);
    }

    #[test]
    fn parse_resize_accepts_go_and_rust_spellings_and_ignores_zeroes() {
        assert_eq!(
            parse_resize(&json!({"Width": 10, "Height": 20})),
            Some((10, 20))
        );
        assert_eq!(
            parse_resize(&json!({"width": 8, "height": 6})),
            Some((8, 6))
        );
        assert_eq!(parse_resize(&json!({"Width": 0, "Height": 0})), None);
        assert_eq!(parse_resize(&json!({"Width": 5})), None);
        assert_eq!(parse_resize(&json!({})), None);
    }

    #[test]
    fn resize_frames_are_consumed_as_they_arrive() {
        let mut buf = Vec::new();
        buf.extend_from_slice(br#"{"Width":10,"Height":20}"#);
        let (sizes, over) = drain_resize_frames(&mut buf);
        assert_eq!(sizes, vec![(10, 20)]);
        assert!(!over);
        buf.extend_from_slice(br#"{"width":8,"height":6}{"Width":1"b"#);
        let (sizes, over) = drain_resize_frames(&mut buf);
        assert_eq!(sizes, vec![(8, 6)]);
        assert!(!over);
        assert_eq!(buf, br#"{"Width":1"b"#);
    }

    #[test]
    fn resize_frames_split_across_chunks_complete_later() {
        let mut buf = Vec::new();
        buf.extend_from_slice(br#"{"Width":1"#);
        let (sizes, over) = drain_resize_frames(&mut buf);
        assert!(sizes.is_empty());
        assert!(!over);
        buf.extend_from_slice(b",\"Height\":9}");
        let (sizes, over) = drain_resize_frames(&mut buf);
        assert_eq!(sizes, vec![(1, 9)]);
        assert!(buf.is_empty());
        assert!(!over);
    }

    #[test]
    fn resize_garbage_beyond_the_cap_breaks_the_channel() {
        let mut buf = Vec::new();
        for _ in 0..4 {
            buf.extend_from_slice(&[b'G'; 1024]);
            let (sizes, over) = drain_resize_frames(&mut buf);
            assert!(sizes.is_empty());
            assert!(!over);
        }
        buf.extend_from_slice(b"more");
        let (_, over) = drain_resize_frames(&mut buf);
        assert!(over);
    }

    #[test]
    fn resize_valid_frames_never_trip_the_cap() {
        let mut buf = Vec::new();
        for _ in 0..2000 {
            buf.extend_from_slice(br#"{"Width":80,"Height":24}"#);
        }
        let (sizes, over) = drain_resize_frames(&mut buf);
        assert_eq!(sizes.len(), 2000);
        assert!(!over);
        assert!(buf.is_empty());
    }

    #[test]
    fn ws_accept_validates_rfc6455_and_computes_accept_key() {
        let headers = |pairs: &[(&str, &str)]| {
            let mut m = hyper::HeaderMap::new();
            for (k, v) in pairs {
                m.insert(
                    hyper::header::HeaderName::from_bytes(k.as_bytes()).unwrap(),
                    hyper::header::HeaderValue::from_str(v).unwrap(),
                );
            }
            m
        };
        let ok = headers(&[
            ("connection", "Upgrade"),
            ("sec-websocket-key", "x3JJHMbDL1EzLkh9GBhXDw=="),
            ("sec-websocket-version", "13"),
            (
                "sec-websocket-protocol",
                "v5.channel.k8s.io, channel.k8s.io",
            ),
        ]);
        assert_eq!(ws_accept(&ok).unwrap(), "HSmrc0sMlYUkAGmm5OPpG2HaGWk=");
        let no_key = headers(&[
            ("connection", "Upgrade"),
            ("sec-websocket-version", "13"),
            ("sec-websocket-protocol", "channel.k8s.io"),
        ]);
        assert!(ws_accept(&no_key).is_err());
        let no_connection = headers(&[
            ("sec-websocket-key", "x3JJHMbDL1EzLkh9GBhXDw=="),
            ("sec-websocket-version", "13"),
            ("sec-websocket-protocol", "channel.k8s.io"),
        ]);
        assert!(ws_accept(&no_connection).is_err());
        let short_key = headers(&[
            ("connection", "Upgrade"),
            ("sec-websocket-key", "abc="),
            ("sec-websocket-version", "13"),
            ("sec-websocket-protocol", "channel.k8s.io"),
        ]);
        assert!(ws_accept(&short_key).is_err());
        let old_version = headers(&[
            ("connection", "Upgrade"),
            ("sec-websocket-key", "x3JJHMbDL1EzLkh9GBhXDw=="),
            ("sec-websocket-version", "8"),
            ("sec-websocket-protocol", "channel.k8s.io"),
        ]);
        assert!(ws_accept(&old_version).is_err());
        let no_legacy = headers(&[
            ("connection", "Upgrade"),
            ("sec-websocket-key", "x3JJHMbDL1EzLkh9GBhXDw=="),
            ("sec-websocket-version", "13"),
            ("sec-websocket-protocol", "v4.channel.k8s.io"),
        ]);
        assert!(ws_accept(&no_legacy).is_err());
    }
}
