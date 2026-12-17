use crate::{App, Body, parse_query, percent_decode, pod_log, stream};
use hyper::body::Incoming;
use hyper::header::{CONNECTION, HeaderValue};
use hyper::{Request, Response, Version};
use krab_runtime::Runtime;
use std::sync::Arc;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Op {
    Logs,
    Exec,
    Attach,
    PortForward,
}

/// Percent-encode everything outside RFC 3986 unreserved characters, so a
/// decoded path segment cannot add query parameters when injected below.
fn percent_encode(s: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(b as char)
            }
            _ => {
                out.push('%');
                out.push(HEX[(b >> 4) as usize] as char);
                out.push(HEX[(b & 15) as usize] as char);
            }
        }
    }
    out
}

fn flag(raw: &str, long: &str, short: &str) -> bool {
    raw.split('&').any(|p| {
        let (k, v) = p.split_once('=').unwrap_or((p, ""));
        (k == long || k == short) && matches!(v, "1" | "true")
    })
}

fn normalize(raw: &str, container: Option<&str>) -> String {
    let mut out: Vec<String> = raw
        .split('&')
        .filter(|p| !p.is_empty())
        .filter(|p| {
            let k = p.split_once('=').map_or(*p, |(k, _)| k);
            !matches!(
                k,
                "input" | "output" | "error" | "stdin" | "stdout" | "stderr" | "tty" | "container"
            )
        })
        .map(str::to_string)
        .collect();
    for (long, short, name) in [
        ("stdin", "input", "stdin"),
        ("stdout", "output", "stdout"),
        ("stderr", "error", "stderr"),
        ("tty", "tty", "tty"),
    ] {
        out.push(format!("{name}={}", flag(raw, long, short)));
    }
    if let Some(c) = container {
        out.push(format!("container={}", percent_encode(c)));
    }
    out.join("&")
}

pub async fn handle<R: Runtime>(
    app: &Arc<App<R>>,
    mut req: Request<Incoming>,
    ns: &str,
    pod: &str,
    container: Option<&str>,
    op: Op,
) -> Response<Body> {
    let container = container.map(percent_decode).filter(|c| !c.is_empty());
    let raw = req.uri().query().unwrap_or("").to_string();
    match op {
        Op::Logs => {
            let mut q = parse_query(Some(&raw));
            if container.is_some() {
                q.container = container;
            }
            let mut response = pod_log(app, ns, pod, &q).await;
            if response.status().is_success() {
                *response.version_mut() = Version::HTTP_10;
                response
                    .headers_mut()
                    .insert(CONNECTION, HeaderValue::from_static("close"));
            }
            response
        }
        Op::Exec | Op::Attach | Op::PortForward => {
            let sub = match op {
                Op::Exec => "exec",
                Op::Attach => "attach",
                _ => "portforward",
            };
            let query = normalize(&raw, container.as_deref());
            if let Ok(uri) = format!("{}?{query}", req.uri().path()).parse() {
                *req.uri_mut() = uri;
            }
            stream::handle(app.clone(), req, ns, pod, sub).await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{normalize, percent_encode};
    use crate::percent_decode;

    #[test]
    fn a_plain_container_name_survives_normalize_unchanged() {
        let q = normalize("input=1&output=1", Some("main"));
        let parts: Vec<&str> = q.split('&').collect();
        assert_eq!(parts.len(), 5, "four flags and one container: {q}");
        assert!(parts.contains(&"container=main"));
        assert!(parts.contains(&"stdin=true"));
        assert!(parts.contains(&"stdout=true"));
        assert!(parts.contains(&"stderr=false"));
        assert!(parts.contains(&"tty=false"));
    }

    #[test]
    fn a_container_name_cannot_add_query_parameters() {
        let q = normalize("", Some("x&stdin=true&tty=true&command=%2Fbin%2Fsh"));
        let parts: Vec<&str> = q.split('&').collect();
        assert_eq!(parts.len(), 5, "only the four flags and one container: {q}");
        assert_eq!(q.matches("stdin=").count(), 1);
        assert_eq!(q.matches("tty=").count(), 1);
        assert!(q.contains("stdin=false"));
        assert!(q.contains("tty=false"));
    }

    #[test]
    fn every_container_name_round_trips_through_the_query() {
        for name in ["main", "app-1", "a&b=c", "a b", "a+b", "a%26b", "x=1"] {
            let q = normalize("", Some(name));
            let value = q
                .split('&')
                .find_map(|p| p.strip_prefix("container="))
                .unwrap();
            assert_eq!(percent_decode(value), name, "for {name}");
        }
        assert_eq!(percent_encode("main"), "main");
    }
}
