use bytes::{Bytes, BytesMut};
use http_body_util::{BodyExt, Full};
use hyper::client::conn::http2;
use hyper::header::CONTENT_TYPE;
use hyper::{HeaderMap, Method, Request, StatusCode};
use hyper_util::rt::{TokioExecutor, TokioIo};
use std::fmt;
use std::time::Duration;
use tokio::net::UnixStream;

const NODE_GET_INFO_PATH: &str = "http://localhost/csi.v1.Node/NodeGetInfo";
const PAYLOAD_LIMIT: usize = 16 << 10;
const NODE_ID_LIMIT: usize = 256;

#[derive(Debug, PartialEq)]
pub struct NodeInfo {
    pub node_id: String,
    pub max_volumes_per_node: Option<i64>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum CsiError {
    Deadline,
    Transport(String),
    HttpStatus(u16),
    ContentType(String),
    PayloadTooLarge,
    CompressedFrame,
    Frame(String),
    GrpcStatusMissing,
    GrpcStatus { code: i32, message: Option<String> },
    Proto(String),
    Invalid(String),
}

impl fmt::Display for CsiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Deadline => write!(f, "csi rpc deadline exceeded"),
            Self::Transport(e) => write!(f, "csi transport error: {e}"),
            Self::HttpStatus(code) => write!(f, "csi rpc failed with http status {code}"),
            Self::ContentType(ct) => {
                write!(f, "csi rpc content-type is not application/grpc: {ct}")
            }
            Self::PayloadTooLarge => write!(f, "csi rpc response exceeds 16 KiB payload limit"),
            Self::CompressedFrame => write!(f, "csi rpc response frame is compressed"),
            Self::Frame(e) => write!(f, "csi grpc framing error: {e}"),
            Self::GrpcStatusMissing => write!(f, "csi grpc response has no grpc-status"),
            Self::GrpcStatus { code, message } => match message {
                Some(m) => write!(f, "csi grpc status {code}: {m}"),
                None => write!(f, "csi grpc status {code}"),
            },
            Self::Proto(e) => write!(f, "csi node_get_info response decode error: {e}"),
            Self::Invalid(e) => write!(f, "csi node_get_info response violates spec: {e}"),
        }
    }
}

impl std::error::Error for CsiError {}

pub async fn node_get_info(stream: UnixStream, deadline: Duration) -> Result<NodeInfo, CsiError> {
    match tokio::time::timeout(deadline, node_get_info_rpc(stream)).await {
        Err(_) => Err(CsiError::Deadline),
        Ok(result) => result,
    }
}

struct ConnectionTask(tokio::task::JoinHandle<()>);

impl Drop for ConnectionTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

async fn node_get_info_rpc(stream: UnixStream) -> Result<NodeInfo, CsiError> {
    let (mut sender, conn) = http2::handshake(TokioExecutor::new(), TokioIo::new(stream))
        .await
        .map_err(|e| CsiError::Transport(e.to_string()))?;
    let _conn = ConnectionTask(tokio::spawn(async move {
        let _ = conn.await;
    }));
    unary(&mut sender).await
}

async fn unary(sender: &mut http2::SendRequest<Full<Bytes>>) -> Result<NodeInfo, CsiError> {
    sender
        .ready()
        .await
        .map_err(|e| CsiError::Transport(e.to_string()))?;
    let request = Request::builder()
        .method(Method::POST)
        .uri(NODE_GET_INFO_PATH)
        .header(CONTENT_TYPE, "application/grpc")
        .header("te", "trailers")
        .header("user-agent", "krab-agent")
        .body(Full::new(request_frame()))
        .map_err(|e| CsiError::Transport(e.to_string()))?;
    let response = sender
        .send_request(request)
        .await
        .map_err(|e| CsiError::Transport(e.to_string()))?;
    let (parts, mut body) = response.into_parts();
    if parts.status != StatusCode::OK {
        return Err(CsiError::HttpStatus(parts.status.as_u16()));
    }
    let content_type = parts
        .headers
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok());
    match content_type {
        Some(ct)
            if matches!(
                ct.split(';').next().map(str::trim),
                Some("application/grpc" | "application/grpc+proto")
            ) => {}
        Some(ct) => return Err(CsiError::ContentType(ct.to_owned())),
        None => return Err(CsiError::ContentType("<missing>".to_owned())),
    }
    let mut payload = BytesMut::new();
    let mut trailers: Option<HeaderMap> = None;
    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(|e| CsiError::Transport(e.to_string()))?;
        if frame.is_trailers() {
            if trailers.is_some() {
                return Err(CsiError::Frame("duplicate trailers".into()));
            }
            trailers = Some(
                frame
                    .into_trailers()
                    .map_err(|_| CsiError::Frame("expected a trailers frame".into()))?,
            );
        } else {
            let data = frame
                .into_data()
                .map_err(|_| CsiError::Frame("expected a data frame".into()))?;
            if payload.len() + data.len() > PAYLOAD_LIMIT {
                return Err(CsiError::PayloadTooLarge);
            }
            payload.extend_from_slice(&data);
        }
    }
    let code = grpc_status(&parts.headers, trailers.as_ref(), &payload)?;
    if code != 0 {
        return Err(CsiError::GrpcStatus {
            code,
            message: grpc_message(&parts.headers, trailers.as_ref()),
        });
    }
    let message = single_message(&payload)?;
    decode_node_info(message)
}

fn request_frame() -> Bytes {
    let mut frame = BytesMut::with_capacity(5);
    frame.extend_from_slice(&[0u8, 0, 0, 0, 0]);
    frame.freeze()
}

fn grpc_status(
    headers: &HeaderMap,
    trailers: Option<&HeaderMap>,
    payload: &[u8],
) -> Result<i32, CsiError> {
    let header = headers.get("grpc-status");
    let trailer = trailers.and_then(|t| t.get("grpc-status"));
    let value = match (header, trailer) {
        (Some(h), Some(t)) => {
            if h != t {
                return Err(CsiError::Frame("conflicting grpc-status values".into()));
            }
            Some(h)
        }
        (Some(_), None) if !payload.is_empty() => {
            return Err(CsiError::Frame(
                "grpc-status in response headers with a message body".into(),
            ));
        }
        (h, t) => h.or(t),
    };
    let Some(value) = value else {
        return Err(CsiError::GrpcStatusMissing);
    };
    let value = value
        .to_str()
        .map_err(|_| CsiError::Frame("grpc-status is not ASCII".into()))?;
    value
        .parse::<i32>()
        .map_err(|_| CsiError::Frame("grpc-status is not an integer".into()))
}

fn grpc_message(headers: &HeaderMap, trailers: Option<&HeaderMap>) -> Option<String> {
    trailers
        .and_then(|t| t.get("grpc-message"))
        .or_else(|| headers.get("grpc-message"))
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned)
}

fn single_message(payload: &[u8]) -> Result<&[u8], CsiError> {
    if payload.is_empty() {
        return Err(CsiError::Frame("missing unary response message".into()));
    }
    let Some(([flag, a, b, c, d], rest)) = payload.split_first_chunk::<5>() else {
        return Err(CsiError::Frame("truncated grpc frame header".into()));
    };
    if *flag != 0 {
        return Err(CsiError::CompressedFrame);
    }
    let len = u32::from_be_bytes([*a, *b, *c, *d]) as usize;
    if rest.len() < len {
        return Err(CsiError::Frame("truncated grpc message".into()));
    }
    if rest.len() > len {
        return Err(CsiError::Frame(
            "unexpected trailing bytes after grpc message".into(),
        ));
    }
    Ok(rest)
}

fn decode_node_info(message: &[u8]) -> Result<NodeInfo, CsiError> {
    let mut node_id: Option<String> = None;
    let mut max_volumes: Option<i64> = None;
    let mut at = 0;
    while at < message.len() {
        let key = varint(message, &mut at)?;
        let field = key >> 3;
        if field > (1 << 29) - 1 {
            return Err(CsiError::Proto("field number exceeds 2^29-1".into()));
        }
        let wire = (key & 7) as u8;
        match (field, wire) {
            (1, 2) => {
                let end = take_length(message, &mut at)?;
                let id = std::str::from_utf8(&message[at..end])
                    .map_err(|_| CsiError::Proto("node_id is not valid UTF-8".into()))?;
                node_id = Some(id.to_owned());
                at = end;
            }
            (2, 0) => max_volumes = Some(varint(message, &mut at)? as i64),
            _ => at = skip_field(wire, message, at)?,
        }
    }
    let Some(node_id) = node_id.filter(|id| !id.is_empty()) else {
        return Err(CsiError::Invalid("node_id is required".into()));
    };
    if node_id.len() > NODE_ID_LIMIT {
        return Err(CsiError::Invalid(format!(
            "node_id exceeds {NODE_ID_LIMIT} bytes"
        )));
    }
    if max_volumes.is_some_and(|v| v < 0) {
        return Err(CsiError::Invalid("max_volumes_per_node is negative".into()));
    }
    Ok(NodeInfo {
        node_id,
        max_volumes_per_node: max_volumes,
    })
}

fn varint(message: &[u8], at: &mut usize) -> Result<u64, CsiError> {
    let mut value = 0u64;
    for shift in 0..10u32 {
        let Some(&byte) = message.get(*at) else {
            return Err(CsiError::Proto("varint out of bounds".into()));
        };
        *at += 1;
        if shift == 9 && byte & 0x7e != 0 {
            return Err(CsiError::Proto("varint exceeds 64 bits".into()));
        }
        value |= u64::from(byte & 0x7f) << (shift * 7);
        if byte < 0x80 {
            return Ok(value);
        }
    }
    Err(CsiError::Proto("varint too long".into()))
}

fn take_length(message: &[u8], at: &mut usize) -> Result<usize, CsiError> {
    let len = varint(message, at)?;
    let len = usize::try_from(len)
        .map_err(|_| CsiError::Proto("length exceeds addressable size".into()))?;
    let end = at
        .checked_add(len)
        .filter(|&e| e <= message.len())
        .ok_or_else(|| CsiError::Proto("length-delimited field out of bounds".into()))?;
    Ok(end)
}

fn skip_field(wire: u8, message: &[u8], at: usize) -> Result<usize, CsiError> {
    let mut at = at;
    match wire {
        0 => {
            varint(message, &mut at)?;
            Ok(at)
        }
        1 => at
            .checked_add(8)
            .filter(|&e| e <= message.len())
            .ok_or_else(|| CsiError::Proto("fixed64 field out of bounds".into())),
        2 => take_length(message, &mut at),
        5 => at
            .checked_add(4)
            .filter(|&e| e <= message.len())
            .ok_or_else(|| CsiError::Proto("fixed32 field out of bounds".into())),
        3 | 4 => Err(CsiError::Proto("group fields are not supported".into())),
        _ => Err(CsiError::Proto("invalid wire type".into())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hyper::Response;
    use hyper::body::{Frame, Incoming};
    use hyper::header::HeaderValue;
    use hyper::server::conn::http2 as server;
    use hyper::service::service_fn;
    use std::collections::VecDeque;
    use std::convert::Infallible;
    use std::pin::Pin;
    use std::task::{Context, Poll};
    use tempfile::tempdir;
    use tokio::net::UnixListener;

    const DEADLINE: Duration = Duration::from_secs(10);

    struct ScriptBody {
        frames: VecDeque<Frame<Bytes>>,
    }

    impl hyper::body::Body for ScriptBody {
        type Data = Bytes;
        type Error = Infallible;

        fn poll_frame(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
            Poll::Ready(self.frames.pop_front().map(Ok))
        }

        fn is_end_stream(&self) -> bool {
            self.frames.is_empty()
        }
    }

    async fn serve(response: Response<ScriptBody>) -> UnixStream {
        serve_after(response, Duration::ZERO).await
    }

    async fn serve_after(response: Response<ScriptBody>, delay: Duration) -> UnixStream {
        let dir = tempdir().unwrap();
        let path = dir.path().join("csi.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let pending = std::sync::Mutex::new(Some(response));
        tokio::spawn(async move {
            let _keep = dir;
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let _ = server::Builder::new(TokioExecutor::new())
                .serve_connection(
                    TokioIo::new(stream),
                    service_fn(move |req: Request<Incoming>| {
                        let response = pending.lock().unwrap().take().unwrap();
                        async move {
                            let mut body = req.into_body();
                            while let Some(frame) = body.frame().await {
                                let _ = frame;
                            }
                            if !delay.is_zero() {
                                tokio::time::sleep(delay).await;
                            }
                            Ok::<_, Infallible>(response)
                        }
                    }),
                )
                .await;
        });
        UnixStream::connect(path).await.unwrap()
    }

    fn grpc_headers(extra: Option<(&'static str, &'static str)>) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/grpc"));
        if let Some((name, value)) = extra {
            headers.insert(name, HeaderValue::from_static(value));
        }
        headers
    }

    fn status_trailers(status: Option<&'static str>, message: Option<&'static str>) -> HeaderMap {
        let mut trailers = HeaderMap::new();
        if let Some(status) = status {
            trailers.insert("grpc-status", HeaderValue::from_static(status));
        }
        if let Some(message) = message {
            trailers.insert("grpc-message", HeaderValue::from_static(message));
        }
        trailers
    }

    fn csi_response(
        headers: HeaderMap,
        frames: Vec<Frame<Bytes>>,
        trailers: Option<HeaderMap>,
    ) -> Response<ScriptBody> {
        let mut all = VecDeque::from(frames);
        if let Some(t) = trailers {
            all.push_back(Frame::trailers(t));
        }
        let mut builder = Response::builder().status(StatusCode::OK);
        *builder.headers_mut().unwrap() = headers;
        builder.body(ScriptBody { frames: all }).unwrap()
    }

    fn grpc_frame(flag: u8, payload: &[u8]) -> Frame<Bytes> {
        let mut wire = BytesMut::with_capacity(5 + payload.len());
        wire.extend_from_slice(&[flag]);
        wire.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        wire.extend_from_slice(payload);
        Frame::data(wire.freeze())
    }

    fn put_varint(out: &mut Vec<u8>, mut value: u64) {
        loop {
            let byte = (value & 0x7f) as u8;
            value >>= 7;
            if value == 0 {
                out.push(byte);
                return;
            }
            out.push(byte | 0x80);
        }
    }

    fn put_string_field(out: &mut Vec<u8>, field: u64, value: &[u8]) {
        put_varint(out, (field << 3) | 2);
        put_varint(out, value.len() as u64);
        out.extend_from_slice(value);
    }

    fn node_get_info_proto(
        node_id: &str,
        max_volumes: Option<i64>,
        topology: &[(&str, &str)],
    ) -> Vec<u8> {
        let mut out = Vec::new();
        put_string_field(&mut out, 1, node_id.as_bytes());
        if let Some(v) = max_volumes {
            put_varint(&mut out, 2 << 3);
            put_varint(&mut out, v as u64);
        }
        for (key, value) in topology {
            let mut entry = Vec::new();
            put_string_field(&mut entry, 1, key.as_bytes());
            put_string_field(&mut entry, 2, value.as_bytes());
            put_string_field(&mut out, 3, &entry);
        }
        out
    }

    #[tokio::test]
    async fn node_get_info_decodes_spec_fields() {
        let proto =
            node_get_info_proto("node-1", Some(5), &[("topology.kubernetes.io/zone", "z1")]);
        let response = csi_response(
            grpc_headers(None),
            vec![grpc_frame(0, &proto)],
            Some(status_trailers(Some("0"), None)),
        );
        let stream = serve(response).await;
        let info = node_get_info(stream, DEADLINE).await.unwrap();
        assert_eq!(info.node_id, "node-1");
        assert_eq!(info.max_volumes_per_node, Some(5));
    }

    #[tokio::test]
    async fn node_get_info_missing_status_is_rejected() {
        let proto = node_get_info_proto("node-1", None, &[]);
        let response = csi_response(grpc_headers(None), vec![grpc_frame(0, &proto)], None);
        let stream = serve(response).await;
        assert_eq!(
            node_get_info(stream, DEADLINE).await.unwrap_err(),
            CsiError::GrpcStatusMissing
        );
    }

    #[tokio::test]
    async fn node_get_info_truncated_message_is_rejected() {
        let mut wire = BytesMut::new();
        wire.extend_from_slice(&[0u8, 0, 0, 0, 32]);
        wire.extend_from_slice(&[10, 4, b'n', b'o', b'd']);
        let response = csi_response(
            grpc_headers(None),
            vec![Frame::data(wire.freeze())],
            Some(status_trailers(Some("0"), None)),
        );
        let stream = serve(response).await;
        assert!(matches!(
            node_get_info(stream, DEADLINE).await.unwrap_err(),
            CsiError::Frame(_)
        ));
    }

    #[tokio::test]
    async fn node_get_info_failed_status_is_reported() {
        let response = csi_response(
            grpc_headers(None),
            vec![],
            Some(status_trailers(Some("5"), Some("no such node"))),
        );
        let stream = serve(response).await;
        assert_eq!(
            node_get_info(stream, DEADLINE).await.unwrap_err(),
            CsiError::GrpcStatus {
                code: 5,
                message: Some("no such node".into())
            }
        );
    }

    #[tokio::test]
    async fn node_get_info_reads_status_from_trailers_only_response() {
        let mut headers = grpc_headers(None);
        headers.insert("grpc-status", HeaderValue::from_static("14"));
        let response = csi_response(headers, vec![], None);
        let stream = serve(response).await;
        assert_eq!(
            node_get_info(stream, DEADLINE).await.unwrap_err(),
            CsiError::GrpcStatus {
                code: 14,
                message: None
            }
        );
    }

    #[tokio::test]
    async fn node_get_info_rejects_compressed_frames() {
        let proto = node_get_info_proto("node-1", None, &[]);
        let response = csi_response(
            grpc_headers(Some(("grpc-encoding", "gzip"))),
            vec![grpc_frame(1, &proto)],
            Some(status_trailers(Some("0"), None)),
        );
        let stream = serve(response).await;
        assert_eq!(
            node_get_info(stream, DEADLINE).await.unwrap_err(),
            CsiError::CompressedFrame
        );
    }

    #[tokio::test]
    async fn node_get_info_rejects_trailing_bytes_after_message() {
        let proto = node_get_info_proto("node-1", None, &[]);
        let mut wire = BytesMut::new();
        wire.extend_from_slice(&[0u8]);
        wire.extend_from_slice(&(proto.len() as u32).to_be_bytes());
        wire.extend_from_slice(&proto);
        wire.extend_from_slice(&[0u8, 0, 0, 0, 0]);
        let response = csi_response(
            grpc_headers(None),
            vec![Frame::data(wire.freeze())],
            Some(status_trailers(Some("0"), None)),
        );
        let stream = serve(response).await;
        assert!(matches!(
            node_get_info(stream, DEADLINE).await.unwrap_err(),
            CsiError::Frame(_)
        ));
    }

    #[tokio::test]
    async fn node_get_info_rejects_payload_beyond_16_kib() {
        let response = csi_response(
            grpc_headers(None),
            vec![
                Frame::data(Bytes::from(vec![0u8; 10 << 10])),
                Frame::data(Bytes::from(vec![0u8; 10 << 10])),
            ],
            Some(status_trailers(Some("0"), None)),
        );
        let stream = serve(response).await;
        assert_eq!(
            node_get_info(stream, DEADLINE).await.unwrap_err(),
            CsiError::PayloadTooLarge
        );
    }

    #[tokio::test]
    async fn node_get_info_rejects_non_success_http_status() {
        let response = Response::builder()
            .status(StatusCode::NOT_FOUND)
            .body(ScriptBody {
                frames: VecDeque::new(),
            })
            .unwrap();
        let stream = serve(response).await;
        assert_eq!(
            node_get_info(stream, DEADLINE).await.unwrap_err(),
            CsiError::HttpStatus(404)
        );
    }

    #[tokio::test]
    async fn node_get_info_requires_grpc_content_type() {
        let proto = node_get_info_proto("node-1", None, &[]);
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        let response = csi_response(
            headers,
            vec![grpc_frame(0, &proto)],
            Some(status_trailers(Some("0"), None)),
        );
        let stream = serve(response).await;
        assert_eq!(
            node_get_info(stream, DEADLINE).await.unwrap_err(),
            CsiError::ContentType("application/json".into())
        );
        let response = csi_response(
            HeaderMap::new(),
            vec![grpc_frame(0, &proto)],
            Some(status_trailers(Some("0"), None)),
        );
        let stream = serve(response).await;
        assert_eq!(
            node_get_info(stream, DEADLINE).await.unwrap_err(),
            CsiError::ContentType("<missing>".into())
        );
    }

    #[tokio::test]
    async fn node_get_info_rejects_malformed_proto() {
        let message = vec![0x0au8, 0x7f];
        let response = csi_response(
            grpc_headers(None),
            vec![grpc_frame(0, &message)],
            Some(status_trailers(Some("0"), None)),
        );
        let stream = serve(response).await;
        assert!(matches!(
            node_get_info(stream, DEADLINE).await.unwrap_err(),
            CsiError::Proto(_)
        ));
    }

    #[tokio::test]
    async fn node_get_info_rejects_spec_violations() {
        let oversized = node_get_info_proto(&"n".repeat(257), None, &[]);
        let response = csi_response(
            grpc_headers(None),
            vec![grpc_frame(0, &oversized)],
            Some(status_trailers(Some("0"), None)),
        );
        let stream = serve(response).await;
        assert_eq!(
            node_get_info(stream, DEADLINE).await.unwrap_err(),
            CsiError::Invalid("node_id exceeds 256 bytes".into())
        );
        let empty = node_get_info_proto("", None, &[]);
        let response = csi_response(
            grpc_headers(None),
            vec![grpc_frame(0, &empty)],
            Some(status_trailers(Some("0"), None)),
        );
        let stream = serve(response).await;
        assert_eq!(
            node_get_info(stream, DEADLINE).await.unwrap_err(),
            CsiError::Invalid("node_id is required".into())
        );
        let mut negative = node_get_info_proto("node-1", None, &[]);
        put_varint(&mut negative, 2 << 3);
        negative.extend_from_slice(&[0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x01]);
        let response = csi_response(
            grpc_headers(None),
            vec![grpc_frame(0, &negative)],
            Some(status_trailers(Some("0"), None)),
        );
        let stream = serve(response).await;
        assert_eq!(
            node_get_info(stream, DEADLINE).await.unwrap_err(),
            CsiError::Invalid("max_volumes_per_node is negative".into())
        );
    }

    #[tokio::test]
    async fn node_get_info_deadline_aborts_slow_rpc() {
        let proto = node_get_info_proto("node-1", None, &[]);
        let response = csi_response(
            grpc_headers(None),
            vec![grpc_frame(0, &proto)],
            Some(status_trailers(Some("0"), None)),
        );
        let stream = serve_after(response, Duration::from_secs(5)).await;
        assert_eq!(
            node_get_info(stream, Duration::from_millis(100))
                .await
                .unwrap_err(),
            CsiError::Deadline
        );
    }
}
