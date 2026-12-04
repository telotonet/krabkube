#[cfg(any(target_os = "linux", test))]
mod claims;
#[cfg(target_os = "linux")]
mod directories;
#[cfg(target_os = "linux")]
mod kubelet;
#[cfg(target_os = "linux")]
mod lifecycle;
mod paths;

#[cfg(target_os = "linux")]
pub use directories::{MountIdentity, connect_driver};
#[cfg(target_os = "linux")]
pub(crate) use kubelet::Claims;
#[cfg(target_os = "linux")]
pub use lifecycle::NodeVolumes;
pub use paths::VolumePaths;

use bytes::{Bytes, BytesMut};
use http_body_util::{BodyExt, Full};
use hyper::client::conn::http2;
use hyper::header::CONTENT_TYPE;
use hyper::{HeaderMap, Method, Request, StatusCode};
use hyper_util::rt::{TokioExecutor, TokioIo};
use std::fmt;
use std::time::Duration;
use tokio::net::UnixStream;

#[cfg(target_os = "linux")]
const GET_PLUGIN_INFO_PATH: &str = "http://localhost/csi.v1.Identity/GetPluginInfo";
const NODE_GET_INFO_PATH: &str = "http://localhost/csi.v1.Node/NodeGetInfo";
const NODE_GET_CAPABILITIES_PATH: &str = "http://localhost/csi.v1.Node/NodeGetCapabilities";
const NODE_STAGE_PATH: &str = "http://localhost/csi.v1.Node/NodeStageVolume";
const NODE_UNSTAGE_PATH: &str = "http://localhost/csi.v1.Node/NodeUnstageVolume";
const NODE_PUBLISH_PATH: &str = "http://localhost/csi.v1.Node/NodePublishVolume";
const NODE_UNPUBLISH_PATH: &str = "http://localhost/csi.v1.Node/NodeUnpublishVolume";
const PAYLOAD_LIMIT: usize = 16 << 10;
const NODE_ID_LIMIT: usize = 256;
const CSI_STRING_LIMIT: usize = 128;
const PATH_LIMIT: usize = 4095;
const PATH_COMPONENT_LIMIT: usize = 255;
const MOUNT_FLAGS_LIMIT: usize = 4096;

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
            Self::Proto(e) => write!(f, "csi protobuf decode error: {e}"),
            Self::Invalid(e) => write!(f, "invalid csi field: {e}"),
        }
    }
}

impl std::error::Error for CsiError {}

#[cfg(target_os = "linux")]
async fn plugin_name(stream: UnixStream, deadline: Duration) -> Result<String, CsiError> {
    rpc(
        stream,
        deadline,
        GET_PLUGIN_INFO_PATH,
        &[],
        decode_plugin_name,
    )
    .await
}

pub async fn node_get_info(stream: UnixStream, deadline: Duration) -> Result<NodeInfo, CsiError> {
    rpc(stream, deadline, NODE_GET_INFO_PATH, &[], decode_node_info).await
}

#[derive(Debug, PartialEq, Eq)]
pub enum RuntimeCapability {
    StageTargetPath,
    VolumeMountGroup,
    Other(i32),
}

pub async fn node_get_capabilities(
    stream: UnixStream,
    deadline: Duration,
) -> Result<Vec<RuntimeCapability>, CsiError> {
    rpc(
        stream,
        deadline,
        NODE_GET_CAPABILITIES_PATH,
        &[],
        decode_capabilities,
    )
    .await
}

#[derive(Clone, Copy)]
pub enum AccessMode {
    SingleNodeWriter = 1,
    SingleNodeReaderOnly = 2,
    MultiNodeReaderOnly = 3,
    MultiNodeSingleWriter = 4,
    MultiNodeMultiWriter = 5,
}

pub struct MountCapability<'a> {
    pub fs_type: Option<&'a str>,
    pub volume_mount_group: Option<&'a str>,
    pub mount_flags: &'a [&'a str],
    pub access_mode: AccessMode,
}

pub struct StageRequest<'a> {
    pub volume_id: &'a str,
    pub staging_target_path: &'a str,
    pub capability: MountCapability<'a>,
}

pub struct PublishRequest<'a> {
    pub volume_id: &'a str,
    pub target_path: &'a str,
    pub staging_target_path: Option<&'a str>,
    pub capability: MountCapability<'a>,
    pub readonly: bool,
}

pub async fn node_stage_volume(
    stream: UnixStream,
    deadline: Duration,
    request: &StageRequest<'_>,
) -> Result<(), CsiError> {
    let payload = stage_payload(request)?;
    rpc(stream, deadline, NODE_STAGE_PATH, &payload, decode_empty).await
}

pub async fn node_unstage_volume(
    stream: UnixStream,
    deadline: Duration,
    volume_id: &str,
    staging_target_path: &str,
) -> Result<(), CsiError> {
    let payload = remove_target_payload(volume_id, staging_target_path, "staging_target_path")?;
    rpc(stream, deadline, NODE_UNSTAGE_PATH, &payload, decode_empty).await
}

pub async fn node_publish_volume(
    stream: UnixStream,
    deadline: Duration,
    request: &PublishRequest<'_>,
) -> Result<(), CsiError> {
    let payload = publish_payload(request)?;
    rpc(stream, deadline, NODE_PUBLISH_PATH, &payload, decode_empty).await
}

pub async fn node_unpublish_volume(
    stream: UnixStream,
    deadline: Duration,
    volume_id: &str,
    target_path: &str,
) -> Result<(), CsiError> {
    let payload = remove_target_payload(volume_id, target_path, "target_path")?;
    rpc(
        stream,
        deadline,
        NODE_UNPUBLISH_PATH,
        &payload,
        decode_empty,
    )
    .await
}

async fn rpc<T>(
    stream: UnixStream,
    deadline: Duration,
    path: &'static str,
    payload: &[u8],
    decode: fn(&[u8]) -> Result<T, CsiError>,
) -> Result<T, CsiError> {
    let body = grpc_request(payload);
    match tokio::time::timeout(deadline, rpc_inner(stream, path, body, decode)).await {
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

async fn rpc_inner<T>(
    stream: UnixStream,
    path: &'static str,
    body: Bytes,
    decode: fn(&[u8]) -> Result<T, CsiError>,
) -> Result<T, CsiError> {
    let (mut sender, conn) = http2::handshake(TokioExecutor::new(), TokioIo::new(stream))
        .await
        .map_err(|e| CsiError::Transport(e.to_string()))?;
    let _conn = ConnectionTask(tokio::spawn(async move {
        let _ = conn.await;
    }));
    let message = unary(&mut sender, path, body).await?;
    decode(&message)
}

async fn unary(
    sender: &mut http2::SendRequest<Full<Bytes>>,
    path: &'static str,
    body: Bytes,
) -> Result<Bytes, CsiError> {
    sender
        .ready()
        .await
        .map_err(|e| CsiError::Transport(e.to_string()))?;
    let request = Request::builder()
        .method(Method::POST)
        .uri(path)
        .header(CONTENT_TYPE, "application/grpc")
        .header("te", "trailers")
        .header("user-agent", "krab-agent")
        .body(Full::new(body))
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
    let message_len = single_message(&payload)?.len();
    let payload = payload.freeze();
    Ok(payload.slice(5..5 + message_len))
}

fn grpc_request(payload: &[u8]) -> Bytes {
    let mut frame = BytesMut::with_capacity(5 + payload.len());
    frame.extend_from_slice(&[0u8]);
    frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    frame.extend_from_slice(payload);
    frame.freeze()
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

fn put_field(out: &mut Vec<u8>, field: u64, value: &[u8]) {
    put_varint(out, (field << 3) | 2);
    put_varint(out, value.len() as u64);
    out.extend_from_slice(value);
}

fn check_limited(value: &str, limit: usize, name: &str) -> Result<(), CsiError> {
    if value.is_empty() {
        return Err(CsiError::Invalid(format!("{name} is required")));
    }
    check_max_len(value, limit, name)
}

fn check_max_len(value: &str, limit: usize, name: &str) -> Result<(), CsiError> {
    if value.len() > limit {
        return Err(CsiError::Invalid(format!("{name} exceeds {limit} bytes")));
    }
    Ok(())
}

fn check_path(path: &str, name: &str) -> Result<(), CsiError> {
    check_limited(path, PATH_LIMIT, name)?;
    if !std::path::Path::new(path).is_absolute() || path.contains('\0') {
        return Err(CsiError::Invalid(format!(
            "{name} must be an absolute path without NUL"
        )));
    }
    if path
        .split('/')
        .any(|part| part.len() > PATH_COMPONENT_LIMIT)
    {
        return Err(CsiError::Invalid(format!(
            "{name} contains a component exceeding {PATH_COMPONENT_LIMIT} bytes"
        )));
    }
    Ok(())
}

fn mount_capability_payload(capability: &MountCapability<'_>) -> Result<Vec<u8>, CsiError> {
    let mut mount = Vec::new();
    if let Some(fs) = capability.fs_type {
        check_max_len(fs, CSI_STRING_LIMIT, "fs_type")?;
        put_field(&mut mount, 1, fs.as_bytes());
    }
    let mut flags_len = 0;
    for flag in capability.mount_flags {
        check_limited(flag, MOUNT_FLAGS_LIMIT, "mount flag")?;
        flags_len += flag.len();
        if flags_len > MOUNT_FLAGS_LIMIT {
            return Err(CsiError::Invalid(format!(
                "mount flags exceed {MOUNT_FLAGS_LIMIT} bytes in total"
            )));
        }
        put_field(&mut mount, 2, flag.as_bytes());
    }
    if let Some(group) = capability.volume_mount_group {
        check_max_len(group, CSI_STRING_LIMIT, "volume_mount_group")?;
        put_field(&mut mount, 3, group.as_bytes());
    }
    let mut payload = Vec::new();
    put_field(&mut payload, 2, &mount);
    let mut access = Vec::new();
    put_varint(&mut access, 1 << 3);
    put_varint(&mut access, capability.access_mode as u64);
    put_field(&mut payload, 3, &access);
    Ok(payload)
}

fn stage_payload(request: &StageRequest<'_>) -> Result<Vec<u8>, CsiError> {
    check_limited(request.volume_id, CSI_STRING_LIMIT, "volume_id")?;
    check_path(request.staging_target_path, "staging_target_path")?;
    let capability = mount_capability_payload(&request.capability)?;
    let mut payload = Vec::new();
    put_field(&mut payload, 1, request.volume_id.as_bytes());
    put_field(&mut payload, 3, request.staging_target_path.as_bytes());
    put_field(&mut payload, 4, &capability);
    Ok(payload)
}

fn publish_payload(request: &PublishRequest<'_>) -> Result<Vec<u8>, CsiError> {
    check_limited(request.volume_id, CSI_STRING_LIMIT, "volume_id")?;
    check_path(request.target_path, "target_path")?;
    let capability = mount_capability_payload(&request.capability)?;
    let mut payload = Vec::new();
    put_field(&mut payload, 1, request.volume_id.as_bytes());
    if let Some(path) = request.staging_target_path {
        check_path(path, "staging_target_path")?;
        put_field(&mut payload, 3, path.as_bytes());
    }
    put_field(&mut payload, 4, request.target_path.as_bytes());
    put_field(&mut payload, 5, &capability);
    if request.readonly {
        put_varint(&mut payload, 6 << 3);
        put_varint(&mut payload, 1);
    }
    Ok(payload)
}

fn remove_target_payload(
    volume_id: &str,
    path: &str,
    path_field: &str,
) -> Result<Vec<u8>, CsiError> {
    check_limited(volume_id, CSI_STRING_LIMIT, "volume_id")?;
    check_path(path, path_field)?;
    let mut payload = Vec::new();
    put_field(&mut payload, 1, volume_id.as_bytes());
    put_field(&mut payload, 2, path.as_bytes());
    Ok(payload)
}

fn decode_empty(message: &[u8]) -> Result<(), CsiError> {
    if message.is_empty() {
        Ok(())
    } else {
        Err(CsiError::Proto("expected an empty response".into()))
    }
}

fn decode_capabilities(message: &[u8]) -> Result<Vec<RuntimeCapability>, CsiError> {
    let mut capabilities = Vec::new();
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
                capabilities.push(decode_capability(&message[at..end])?);
                at = end;
            }
            _ => at = skip_field(wire, message, at)?,
        }
    }
    Ok(capabilities)
}

fn decode_capability(message: &[u8]) -> Result<RuntimeCapability, CsiError> {
    let mut rpc: Option<i32> = None;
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
                rpc = Some(decode_runtime_node(&message[at..end])?);
                at = end;
            }
            (2, _) => {
                return Err(CsiError::Proto(
                    "deprecated volume capabilities are not supported".into(),
                ));
            }
            _ => at = skip_field(wire, message, at)?,
        }
    }
    let Some(rpc) = rpc else {
        return Err(CsiError::Invalid(
            "runtime node capability is missing its rpc type".into(),
        ));
    };
    Ok(match rpc {
        1 => RuntimeCapability::StageTargetPath,
        6 => RuntimeCapability::VolumeMountGroup,
        other => RuntimeCapability::Other(other),
    })
}

fn decode_runtime_node(message: &[u8]) -> Result<i32, CsiError> {
    let mut rpc: Option<i32> = None;
    let mut at = 0;
    while at < message.len() {
        let key = varint(message, &mut at)?;
        let field = key >> 3;
        if field > (1 << 29) - 1 {
            return Err(CsiError::Proto("field number exceeds 2^29-1".into()));
        }
        let wire = (key & 7) as u8;
        match (field, wire) {
            (1, 0) => {
                let value = varint(message, &mut at)?;
                rpc = Some(
                    i32::try_from(value)
                        .map_err(|_| CsiError::Proto("rpc type exceeds i32 range".into()))?,
                );
            }
            _ => at = skip_field(wire, message, at)?,
        }
    }
    let Some(rpc) = rpc else {
        return Err(CsiError::Invalid("rpc type is required".into()));
    };
    Ok(rpc)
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

#[cfg(any(target_os = "linux", test))]
fn decode_plugin_name(message: &[u8]) -> Result<String, CsiError> {
    let mut name = "";
    let mut at = 0;
    while at < message.len() {
        let key = varint(message, &mut at)?;
        let wire = (key & 7) as u8;
        if key >> 3 > (1 << 29) - 1 {
            return Err(CsiError::Proto("field number exceeds 2^29-1".into()));
        }
        if key == 10 {
            let end = take_length(message, &mut at)?;
            name = std::str::from_utf8(&message[at..end])
                .map_err(|_| CsiError::Proto("plugin name is not valid UTF-8".into()))?;
            at = end;
        } else {
            at = skip_field(wire, message, at)?;
        }
    }
    check_limited(name, 63, "plugin name")?;
    Ok(name.into())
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

    fn node_get_info_proto(
        node_id: &str,
        max_volumes: Option<i64>,
        topology: &[(&str, &str)],
    ) -> Vec<u8> {
        let mut out = Vec::new();
        put_field(&mut out, 1, node_id.as_bytes());
        if let Some(v) = max_volumes {
            put_varint(&mut out, 2 << 3);
            put_varint(&mut out, v as u64);
        }
        for (key, value) in topology {
            let mut entry = Vec::new();
            put_field(&mut entry, 1, key.as_bytes());
            put_field(&mut entry, 2, value.as_bytes());
            put_field(&mut out, 3, &entry);
        }
        out
    }

    #[test]
    fn plugin_identity_reads_name_and_skips_version() {
        let mut message = Vec::new();
        put_field(&mut message, 1, b"hostpath.csi.k8s.io");
        put_field(&mut message, 2, b"1.16.0");
        assert_eq!(decode_plugin_name(&message).unwrap(), "hostpath.csi.k8s.io");
        assert!(decode_plugin_name(&[]).is_err());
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

    #[derive(PartialEq)]
    struct Captured {
        path: String,
        body: Vec<u8>,
    }

    async fn serve_capture(
        response: Response<ScriptBody>,
    ) -> (
        UnixStream,
        std::sync::Arc<std::sync::Mutex<Option<Captured>>>,
    ) {
        serve_capture_after(response, Duration::ZERO).await
    }

    async fn serve_capture_after(
        response: Response<ScriptBody>,
        delay: Duration,
    ) -> (
        UnixStream,
        std::sync::Arc<std::sync::Mutex<Option<Captured>>>,
    ) {
        let dir = tempdir().unwrap();
        let path = dir.path().join("csi.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let pending = std::sync::Mutex::new(Some(response));
        let captured = std::sync::Arc::new(std::sync::Mutex::new(None));
        let sink = captured.clone();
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
                        let sink = sink.clone();
                        async move {
                            let path = req.uri().path().to_owned();
                            let mut collected = Vec::new();
                            let mut body = req.into_body();
                            while let Some(frame) = body.frame().await {
                                if let Ok(Ok(data)) = frame.map(|f| f.into_data()) {
                                    collected.extend_from_slice(&data);
                                }
                            }
                            if !delay.is_zero() {
                                tokio::time::sleep(delay).await;
                            }
                            *sink.lock().unwrap() = Some(Captured {
                                path,
                                body: collected,
                            });
                            Ok::<_, Infallible>(response)
                        }
                    }),
                )
                .await;
        });
        let stream = UnixStream::connect(path).await.unwrap();
        (stream, captured)
    }

    fn empty_ok_response() -> Response<ScriptBody> {
        csi_response(
            grpc_headers(None),
            vec![grpc_frame(0, &[])],
            Some(status_trailers(Some("0"), None)),
        )
    }

    fn publish_request() -> PublishRequest<'static> {
        PublishRequest {
            volume_id: "pvc-42",
            target_path: "/var/lib/kubelet/pods/u/volumes/kubernetes.io~csi/pvc-42/mount",
            staging_target_path: Some("/var/lib/kubelet/plugins/csi/pvc-42/globalmount"),
            capability: MountCapability {
                fs_type: Some("ext4"),
                volume_mount_group: Some("7"),
                mount_flags: &["noatime"],
                access_mode: AccessMode::MultiNodeMultiWriter,
            },
            readonly: true,
        }
    }

    fn fields(message: &[u8]) -> Vec<(u64, u8, Vec<u8>)> {
        let mut out = Vec::new();
        let mut at = 0;
        while at < message.len() {
            let mut cursor = at;
            let key = varint(message, &mut cursor).unwrap();
            let wire = (key & 7) as u8;
            let value = match wire {
                0 => {
                    let start = cursor;
                    let _ = varint(message, &mut cursor).unwrap();
                    message[start..cursor].to_vec()
                }
                2 => {
                    let end = take_length(message, &mut cursor).unwrap();
                    let value = message[cursor..end].to_vec();
                    cursor = end;
                    value
                }
                _ => unreachable!("test fields are varint or length-delimited"),
            };
            out.push((key >> 3, wire, value));
            at = cursor;
        }
        out
    }

    fn assert_mount_capability(payload: &[u8]) {
        let capability = fields(payload);
        assert_eq!(capability.len(), 2);
        assert_eq!((capability[0].0, capability[0].1), (2, 2));
        assert_eq!(
            fields(&capability[0].2),
            vec![
                (1, 2, b"ext4".to_vec()),
                (2, 2, b"noatime".to_vec()),
                (3, 2, b"7".to_vec()),
            ]
        );
        assert_eq!(capability[1], (3, 2, vec![8, 5]));
    }

    #[test]
    fn publish_payload_encodes_spec_fields() {
        let request = publish_request();
        let payload = publish_payload(&request).unwrap();
        let got = fields(&payload);
        assert_eq!(got.len(), 5);
        assert_eq!(got[0], (1, 2, b"pvc-42".to_vec()));
        assert_eq!(
            got[1],
            (
                3,
                2,
                request.staging_target_path.unwrap().as_bytes().to_vec()
            )
        );
        assert_eq!(got[2], (4, 2, request.target_path.as_bytes().to_vec()));
        assert_eq!((got[3].0, got[3].1), (5, 2));
        assert_mount_capability(&got[3].2);
        assert_eq!(got[4], (6, 0, vec![1]));

        let direct = PublishRequest {
            staging_target_path: None,
            readonly: false,
            ..request
        };
        let payload = publish_payload(&direct).unwrap();
        assert_eq!(
            fields(&payload),
            vec![got[0].clone(), got[2].clone(), got[3].clone()]
        );
    }

    #[tokio::test]
    async fn node_stage_volume_sends_filesystem_capability() {
        let request = publish_request();
        let staging_target_path = request.staging_target_path.unwrap();
        let request = StageRequest {
            volume_id: request.volume_id,
            staging_target_path,
            capability: request.capability,
        };
        let (stream, captured) = serve_capture(empty_ok_response()).await;
        node_stage_volume(stream, DEADLINE, &request).await.unwrap();
        let captured = captured.lock().unwrap().take().unwrap();
        assert_eq!(captured.path, "/csi.v1.Node/NodeStageVolume");
        let got = fields(single_message(&captured.body).unwrap());
        assert_eq!(got.len(), 3);
        assert_eq!(got[0], (1, 2, b"pvc-42".to_vec()));
        assert_eq!(got[1], (3, 2, staging_target_path.as_bytes().to_vec()));
        assert_eq!((got[2].0, got[2].1), (4, 2));
        assert_mount_capability(&got[2].2);
    }

    #[tokio::test]
    async fn node_unstage_volume_sends_only_volume_id_and_staging_path() {
        let (stream, captured) = serve_capture(empty_ok_response()).await;
        node_unstage_volume(stream, DEADLINE, "pvc-42", "/worker/stage/42")
            .await
            .unwrap();
        let captured = captured.lock().unwrap().take().unwrap();
        assert_eq!(captured.path, "/csi.v1.Node/NodeUnstageVolume");
        assert_eq!(
            fields(single_message(&captured.body).unwrap()),
            vec![
                (1, 2, b"pvc-42".to_vec()),
                (2, 2, b"/worker/stage/42".to_vec())
            ]
        );
    }

    #[tokio::test]
    async fn node_unstage_volume_rejects_non_absolute_paths() {
        for path in ["worker/stage/42", "/worker/stage/\0"] {
            let (stream, peer) = UnixStream::pair().unwrap();
            drop(peer);
            assert_eq!(
                node_unstage_volume(stream, DEADLINE, "pvc-42", path).await,
                Err(CsiError::Invalid(
                    "staging_target_path must be an absolute path without NUL".into()
                ))
            );
        }
    }

    #[test]
    fn volume_requests_bound_volume_id_in_bytes() {
        let max_id = "é".repeat(64);
        let oversize_id = format!("{max_id}x");
        let path = format!(
            "{}/{}",
            format!("/{}", "p".repeat(255)).repeat(15),
            "p".repeat(254)
        );
        let flag = "x".repeat(MOUNT_FLAGS_LIMIT);

        for (volume_id, expected_error) in [
            (max_id.as_str(), None),
            (oversize_id.as_str(), Some("volume_id exceeds 128 bytes")),
            ("", Some("volume_id is required")),
        ] {
            let stage = StageRequest {
                volume_id,
                staging_target_path: &path,
                capability: MountCapability {
                    mount_flags: &[&flag],
                    ..publish_request().capability
                },
            };
            let publish = PublishRequest {
                volume_id,
                staging_target_path: Some(&path),
                target_path: &path,
                capability: MountCapability {
                    mount_flags: &[&flag],
                    ..publish_request().capability
                },
                ..publish_request()
            };

            for result in [
                stage_payload(&stage),
                publish_payload(&publish),
                remove_target_payload(volume_id, &path, "staging_target_path"),
                remove_target_payload(volume_id, &path, "target_path"),
            ] {
                assert_eq!(
                    result.err(),
                    expected_error.map(|message| CsiError::Invalid(message.into()))
                );
            }
        }
    }

    #[test]
    fn stage_and_publish_bound_optional_mount_strings_in_bytes() {
        let max = "é".repeat(64);
        let oversize = format!("{max}x");

        for (fs_type, volume_mount_group, expected_error) in [
            (Some(max.as_str()), Some(max.as_str()), None),
            (Some(""), Some(""), None),
            (
                Some(oversize.as_str()),
                None,
                Some("fs_type exceeds 128 bytes"),
            ),
            (
                None,
                Some(oversize.as_str()),
                Some("volume_mount_group exceeds 128 bytes"),
            ),
        ] {
            let stage = StageRequest {
                volume_id: "pvc-42",
                staging_target_path: "/worker/stage/42",
                capability: MountCapability {
                    fs_type,
                    volume_mount_group,
                    ..publish_request().capability
                },
            };
            let publish = PublishRequest {
                capability: MountCapability {
                    fs_type,
                    volume_mount_group,
                    ..publish_request().capability
                },
                ..publish_request()
            };

            for result in [stage_payload(&stage), publish_payload(&publish)] {
                assert_eq!(
                    result.err(),
                    expected_error.map(|message| CsiError::Invalid(message.into()))
                );
            }
        }
    }

    #[test]
    fn stage_payload_rejects_oversize_mount_flags() {
        let request = publish_request();
        let flag = "x".repeat(MOUNT_FLAGS_LIMIT / 2);
        let stage = StageRequest {
            volume_id: request.volume_id,
            staging_target_path: request.staging_target_path.unwrap(),
            capability: MountCapability {
                mount_flags: &[&flag, &flag, "ro"],
                ..request.capability
            },
        };
        assert_eq!(
            stage_payload(&stage),
            Err(CsiError::Invalid(format!(
                "mount flags exceed {MOUNT_FLAGS_LIMIT} bytes in total"
            )))
        );
    }

    #[tokio::test]
    async fn node_publish_volume_sends_frame_and_accepts_empty_response() {
        let (stream, captured) = serve_capture(empty_ok_response()).await;
        node_publish_volume(stream, DEADLINE, &publish_request())
            .await
            .unwrap();
        let captured = captured.lock().unwrap().take().unwrap();
        assert_eq!(captured.path, "/csi.v1.Node/NodePublishVolume");
        let payload = publish_payload(&publish_request()).unwrap();
        let mut expected = Vec::from([0u8].as_slice());
        expected.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        expected.extend_from_slice(&payload);
        assert_eq!(captured.body, expected);
    }

    #[tokio::test]
    async fn node_publish_volume_reports_grpc_status() {
        let response = csi_response(
            grpc_headers(None),
            vec![],
            Some(status_trailers(Some("9"), Some("target path is busy"))),
        );
        let stream = serve(response).await;
        assert_eq!(
            node_publish_volume(stream, DEADLINE, &publish_request())
                .await
                .unwrap_err(),
            CsiError::GrpcStatus {
                code: 9,
                message: Some("target path is busy".into()),
            }
        );
    }

    #[tokio::test]
    async fn node_publish_volume_rejects_non_empty_response() {
        let mut proto = Vec::new();
        put_field(&mut proto, 1, b"unexpected");
        let response = csi_response(
            grpc_headers(None),
            vec![grpc_frame(0, &proto)],
            Some(status_trailers(Some("0"), None)),
        );
        let stream = serve(response).await;
        assert_eq!(
            node_publish_volume(stream, DEADLINE, &publish_request())
                .await
                .unwrap_err(),
            CsiError::Proto("expected an empty response".into())
        );
    }

    #[tokio::test]
    async fn publish_volume_rejects_invalid_identifiers_before_connecting() {
        let (stream, peer) = UnixStream::pair().unwrap();
        drop(peer);
        let request = PublishRequest {
            volume_id: "",
            ..publish_request()
        };
        assert_eq!(
            node_publish_volume(stream, DEADLINE, &request)
                .await
                .unwrap_err(),
            CsiError::Invalid("volume_id is required".into())
        );
        let (stream, peer) = UnixStream::pair().unwrap();
        drop(peer);
        let long = format!("/{}", "x".repeat(PATH_COMPONENT_LIMIT)).repeat(16);
        let request = PublishRequest {
            target_path: &long,
            ..publish_request()
        };
        assert_eq!(
            node_publish_volume(stream, DEADLINE, &request)
                .await
                .unwrap_err(),
            CsiError::Invalid(format!("target_path exceeds {PATH_LIMIT} bytes"))
        );
    }

    #[tokio::test]
    async fn node_publish_volume_deadline_aborts_slow_rpc() {
        let (stream, _captured) =
            serve_capture_after(empty_ok_response(), Duration::from_secs(5)).await;
        assert_eq!(
            node_publish_volume(stream, Duration::from_millis(100), &publish_request())
                .await
                .unwrap_err(),
            CsiError::Deadline
        );
    }

    #[tokio::test]
    async fn node_unpublish_volume_sends_frame_and_accepts_empty_response() {
        let (stream, captured) = serve_capture(empty_ok_response()).await;
        node_unpublish_volume(stream, DEADLINE, "pvc-42", "/var/lib/kubelet/pods/u/mount")
            .await
            .unwrap();
        let captured = captured.lock().unwrap().take().unwrap();
        assert_eq!(captured.path, "/csi.v1.Node/NodeUnpublishVolume");
        let mut payload = Vec::new();
        put_field(&mut payload, 1, b"pvc-42");
        put_field(&mut payload, 2, b"/var/lib/kubelet/pods/u/mount");
        let mut expected = Vec::from([0u8].as_slice());
        expected.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        expected.extend_from_slice(&payload);
        assert_eq!(captured.body, expected);
    }

    fn capability_proto(rpcs: &[i64]) -> Vec<u8> {
        let mut out = Vec::new();
        for rpc in rpcs {
            let mut runtime = Vec::new();
            put_varint(&mut runtime, 1 << 3);
            put_varint(&mut runtime, *rpc as u64);
            let mut capability = Vec::new();
            put_field(&mut capability, 1, &runtime);
            put_field(&mut out, 1, &capability);
        }
        out
    }

    #[tokio::test]
    async fn node_get_capabilities_decodes_runtime_capabilities() {
        let response = csi_response(
            grpc_headers(None),
            vec![grpc_frame(0, &capability_proto(&[1, 2, 6]))],
            Some(status_trailers(Some("0"), None)),
        );
        let stream = serve(response).await;
        assert_eq!(
            node_get_capabilities(stream, DEADLINE).await.unwrap(),
            vec![
                RuntimeCapability::StageTargetPath,
                RuntimeCapability::Other(2),
                RuntimeCapability::VolumeMountGroup,
            ]
        );
    }

    #[tokio::test]
    async fn node_get_capabilities_maps_unknown_rpc_types() {
        let response = csi_response(
            grpc_headers(None),
            vec![grpc_frame(0, &capability_proto(&[0, 77]))],
            Some(status_trailers(Some("0"), None)),
        );
        let stream = serve(response).await;
        assert_eq!(
            node_get_capabilities(stream, DEADLINE).await.unwrap(),
            vec![RuntimeCapability::Other(0), RuntimeCapability::Other(77)]
        );
    }

    #[tokio::test]
    async fn node_get_capabilities_rejects_legacy_and_incomplete_entries() {
        let mut capability = Vec::new();
        put_field(&mut capability, 2, b"legacy");
        let mut message = Vec::new();
        put_field(&mut message, 1, &capability);
        let response = csi_response(
            grpc_headers(None),
            vec![grpc_frame(0, &message)],
            Some(status_trailers(Some("0"), None)),
        );
        let stream = serve(response).await;
        assert_eq!(
            node_get_capabilities(stream, DEADLINE).await.unwrap_err(),
            CsiError::Proto("deprecated volume capabilities are not supported".into())
        );
        let empty_runtime = {
            let mut capability = Vec::new();
            put_field(&mut capability, 1, &[]);
            let mut message = Vec::new();
            put_field(&mut message, 1, &capability);
            message
        };
        let response = csi_response(
            grpc_headers(None),
            vec![grpc_frame(0, &empty_runtime)],
            Some(status_trailers(Some("0"), None)),
        );
        let stream = serve(response).await;
        assert_eq!(
            node_get_capabilities(stream, DEADLINE).await.unwrap_err(),
            CsiError::Invalid("rpc type is required".into())
        );
    }
}
