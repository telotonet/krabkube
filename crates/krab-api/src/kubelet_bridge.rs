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
        out.push(format!("container={c}"));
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
