use crate::util::s;
use http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header, uri};
use krab_runtime::Runtime;
use krab_runtime::native::net::Subnet;
use serde_json::Value;
use std::net::Ipv4Addr;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::timeout;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Startup = 0,
    Liveness = 1,
    Readiness = 2,
}

impl Kind {
    pub fn field(self) -> &'static str {
        match self {
            Kind::Startup => "startupProbe",
            Kind::Liveness => "livenessProbe",
            Kind::Readiness => "readinessProbe",
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Kind::Startup => "Startup",
            Kind::Liveness => "Liveness",
            Kind::Readiness => "Readiness",
        }
    }
}

pub struct Params {
    pub initial_delay: u64,
    pub period: u64,
    pub timeout: u64,
    pub success: u32,
    pub failure: u32,
}

pub fn params(p: &Value) -> Params {
    let n = |k: &str, d: u64| p[k].as_u64().unwrap_or(d);
    Params {
        initial_delay: n("initialDelaySeconds", 0),
        period: n("periodSeconds", 10).max(1),
        timeout: n("timeoutSeconds", 1).max(1),
        success: n("successThreshold", 1).max(1) as u32,
        failure: n("failureThreshold", 3).max(1) as u32,
    }
}

fn resolve_port(c: &Value, port: &Value) -> Option<u16> {
    match port {
        Value::Number(n) => n.as_u64().and_then(|p| u16::try_from(p).ok()),
        Value::String(name) => name.parse().ok().or_else(|| {
            c["ports"].as_array()?.iter().find_map(|p| {
                (p["name"].as_str() == Some(name)).then(|| {
                    p["containerPort"]
                        .as_u64()
                        .and_then(|x| u16::try_from(x).ok())
                })?
            })
        }),
        _ => None,
    }
}

async fn exchange<S: AsyncReadExt + AsyncWriteExt + Unpin>(
    mut stream: S,
    req: &[u8],
) -> Result<(), String> {
    stream.write_all(req).await.map_err(|e| e.to_string())?;
    stream.flush().await.map_err(|e| e.to_string())?;
    loop {
        let mut buf = [0u8; 12];
        let mut got = 0;
        while got < 12 {
            let n = stream
                .read(&mut buf[got..])
                .await
                .map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
            got += n;
        }
        if got < 12 || !matches!(&buf[..9], b"HTTP/1.0 " | b"HTTP/1.1 ") {
            return Err("malformed HTTP response".into());
        }
        let code = StatusCode::from_bytes(&buf[9..12]).map_err(|_| "malformed HTTP response")?;
        if code.is_informational() {
            skip_informational(&mut stream).await?;
            continue;
        }
        return if code.is_success() || code.is_redirection() {
            Ok(())
        } else {
            Err(format!(
                "HTTP probe failed with statuscode: {}",
                code.as_u16()
            ))
        };
    }
}

async fn skip_informational<S: AsyncReadExt + Unpin>(mut stream: S) -> Result<(), String> {
    const WANT: &[u8] = b"\r\n\r\n";
    let mut matched = 0usize;
    loop {
        let mut b = [0u8; 1];
        let n = stream.read(&mut b).await.map_err(|e| e.to_string())?;
        if n == 0 {
            return Ok(());
        }
        if b[0] == WANT[matched] {
            matched += 1;
            if matched == WANT.len() {
                return Ok(());
            }
        } else {
            matched = usize::from(b[0] == WANT[0]);
        }
    }
}

fn http_request(section: &Value, addr: &str) -> Result<Vec<u8>, String> {
    let path = match s(section, "/path") {
        "" => "/",
        path => path,
    };
    let path: uri::PathAndQuery = path.parse().map_err(|_| "forbidden HTTP probe path")?;
    if !path.path().starts_with('/') {
        return Err("HTTP probe path must start with /".into());
    }
    let mut headers = HeaderMap::new();
    headers.insert(
        header::HOST,
        addr.parse().map_err(|_| "invalid probe address")?,
    );
    headers.insert(
        header::USER_AGENT,
        HeaderValue::from_static("kube-probe/1.34"),
    );
    headers.insert(header::ACCEPT, HeaderValue::from_static("*/*"));
    headers.insert(header::CONNECTION, HeaderValue::from_static("close"));
    let mut custom_host = false;
    for h in section["httpHeaders"].as_array().into_iter().flatten() {
        let name: HeaderName = s(h, "/name")
            .parse()
            .map_err(|_| "forbidden HTTP probe header name")?;
        let value: HeaderValue = s(h, "/value")
            .parse()
            .map_err(|_| "forbidden HTTP probe header value")?;
        match name {
            header::CONNECTION
            | header::CONTENT_LENGTH
            | header::TRANSFER_ENCODING
            | header::TE
            | header::TRAILER
            | header::UPGRADE
            | header::EXPECT => {
                return Err(format!("HTTP probe cannot set the {name} header"));
            }
            header::HOST => {
                let host = value.to_str().map_err(|_| "invalid HTTP probe Host")?;
                if custom_host || host.contains('@') || host.parse::<uri::Authority>().is_err() {
                    return Err("invalid or duplicate HTTP probe Host".into());
                }
                custom_host = true;
                headers.insert(name, value);
            }
            header::ACCEPT | header::USER_AGENT => {
                headers.insert(name, value);
            }
            _ => {
                headers.append(name, value);
            }
        }
    }
    let mut req = format!("GET {path} HTTP/1.1\r\n").into_bytes();
    for (name, value) in &headers {
        req.extend_from_slice(name.as_str().as_bytes());
        req.extend_from_slice(b": ");
        req.extend_from_slice(value.as_bytes());
        req.extend_from_slice(b"\r\n");
    }
    req.extend_from_slice(b"\r\n");
    Ok(req)
}

pub fn target(p: &Value, pod_ip: &str, allowed: Option<Subnet>) -> Result<String, String> {
    let host = ["/httpGet/host", "/tcpSocket/host"]
        .iter()
        .map(|k| s(p, k))
        .find(|h| !h.is_empty());
    let Some(host) = host.filter(|h| *h != pod_ip) else {
        return Ok(pod_ip.to_string());
    };
    let inside =
        allowed.is_some_and(|net| host.parse::<Ipv4Addr>().is_ok_and(|ip| net.contains(ip)));
    if inside {
        Ok(host.to_string())
    } else {
        Err(format!(
            "host {host:?} is not allowed: only pod addresses, with --allow-probe-host"
        ))
    }
}

pub async fn run<R: Runtime>(
    rt: &R,
    id: &str,
    c: &Value,
    p: &Value,
    pod_ip: &str,
) -> Result<(), String> {
    let prm = params(p);
    let limit = Duration::from_secs(prm.timeout);
    if let Some(cmd) = p["exec"]["command"].as_array() {
        let cmd: Vec<String> = cmd
            .iter()
            .filter_map(|x| x.as_str().map(str::to_string))
            .collect();
        return match timeout(limit, rt.exec_run(id, &cmd)).await {
            Err(_) => Err(format!("command timed out after {}s", prm.timeout)),
            Ok(Err(e)) => Err(e.to_string()),
            Ok(Ok((0, _))) => Ok(()),
            Ok(Ok((code, out))) => Err(format!(
                "command exited with {code}: {}",
                String::from_utf8_lossy(&out[..out.len().min(256)]).trim()
            )),
        };
    }
    let (section, http) = if p["httpGet"].is_object() {
        (&p["httpGet"], true)
    } else if p["tcpSocket"].is_object() {
        (&p["tcpSocket"], false)
    } else if p["grpc"].is_object() {
        (&p["grpc"], false)
    } else {
        return Ok(());
    };
    let port = resolve_port(c, &section["port"]).ok_or("invalid probe port")?;
    let host = pod_ip;
    if host.is_empty() {
        return Err("pod has no IP".into());
    }
    let addr = format!("{host}:{port}");
    let req = http.then(|| http_request(section, &addr)).transpose()?;
    let fut = async {
        let stream = TcpStream::connect(&addr)
            .await
            .map_err(|e| format!("dial tcp {addr}: {e}"))?;
        let Some(req) = req else {
            return Ok(());
        };
        if s(section, "/scheme").eq_ignore_ascii_case("https") {
            let tls = krab_tls::tls::connect_probe(stream)
                .await
                .map_err(|e| format!("tls handshake with {addr}: {e}"))?;
            exchange(tls, &req).await
        } else {
            exchange(stream, &req).await
        }
    };
    match timeout(limit, fut).await {
        Err(_) => Err(format!("Get \"http://{addr}\": context deadline exceeded")),
        Ok(r) => r,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn probe_request_can_set_one_virtual_host() {
        let probe = json!({"path": "/ready?check=1", "httpHeaders": [
            {"name": "Host", "value": "health.example"},
            {"name": "Accept", "value": "application/json"},
        ]});
        let request = String::from_utf8(http_request(&probe, "127.0.0.1:8080").unwrap()).unwrap();
        assert!(request.starts_with("GET /ready?check=1 HTTP/1.1\r\n"));
        assert_eq!(request.matches("\r\nhost: ").count(), 1);
        assert!(request.contains("\r\nhost: health.example\r\n"));
        assert!(request.contains("\r\naccept: application/json\r\n"));
        assert!(request.ends_with("\r\n\r\n"));
    }

    #[test]
    fn probe_request_validates_path_host_and_managed_headers() {
        for probe in [
            json!({"path": "/bad path"}),
            json!({"httpHeaders": [{"name": "Bad Header", "value": "x"}]}),
            json!({"httpHeaders": [{"name": "Content-Length", "value": "0"}]}),
            json!({"httpHeaders": [
                {"name": "Host", "value": "first.example"},
                {"name": "Host", "value": "second.example"},
            ]}),
        ] {
            assert!(http_request(&probe, "127.0.0.1:8080").is_err());
        }
    }

    async fn answered(pre: &[&[u8]], final_: &[u8]) -> Result<(), String> {
        let (client, mut server) = tokio::io::duplex(4096);
        let t = tokio::spawn(async move { exchange(client, b"GET / HTTP/1.1\r\n\r\n").await });
        let mut sink = [0u8; 64];
        let _ = tokio::time::timeout(Duration::from_secs(5), server.read(&mut sink)).await;
        for part in pre {
            server.write_all(part).await.unwrap();
        }
        server.write_all(final_).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), t)
            .await
            .expect("probe stuck")
            .unwrap()
    }

    #[tokio::test]
    async fn http_probe_succeeds_behind_informational_responses() {
        assert!(
            answered(
                &[
                    b"HTTP/1.1 103 Early Hints\r\nLink: </s.css>; rel=preload\r\n\r\n",
                    b"HTTP/1.1 100 Continue\r\n\r\n",
                ],
                b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n",
            )
            .await
            .is_ok()
        );
    }

    #[tokio::test]
    async fn http_probe_reports_the_final_status_after_informational() {
        let err = answered(
            &[b"HTTP/1.1 100 Continue\r\nX: y\r\n\r\n"],
            b"HTTP/1.1 503 Slow Down\r\n\r\n",
        )
        .await
        .unwrap_err();
        assert_eq!(err, "HTTP probe failed with statuscode: 503");
    }

    #[tokio::test]
    async fn http_probe_fails_on_connection_closed_after_informational() {
        let (client, mut server) = tokio::io::duplex(4096);
        let t = tokio::spawn(async move { exchange(client, b"GET / HTTP/1.1\r\n\r\n").await });
        let mut sink = [0u8; 64];
        let _ = tokio::time::timeout(Duration::from_secs(5), server.read(&mut sink)).await;
        server
            .write_all(b"HTTP/1.1 100 Continue\r\n\r\n")
            .await
            .unwrap();
        drop(server);
        let err = tokio::time::timeout(Duration::from_secs(5), t)
            .await
            .expect("probe stuck")
            .unwrap()
            .unwrap_err();
        assert_eq!(err, "malformed HTTP response");
    }
}
