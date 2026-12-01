use redis::Commands;
use serde_json::json;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn env(k: &str, d: &str) -> String {
    std::env::var(k).unwrap_or_else(|_| d.to_string())
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn retry<T, E: std::fmt::Display>(what: &str, mut f: impl FnMut() -> Result<T, E>) -> T {
    loop {
        match f() {
            Ok(v) => return v,
            Err(e) => {
                eprintln!("{what}: {e}; retrying");
                std::thread::sleep(Duration::from_secs(3));
            }
        }
    }
}

fn pg() -> postgres::Client {
    retry("postgres", || {
        postgres::Client::connect(
            &env("DATABASE_URL", "postgres://demo:demo@postgres/demo"),
            postgres::NoTls,
        )
    })
}

fn rd() -> redis::Connection {
    retry("redis", || {
        redis::Client::open(env("REDIS_URL", "redis://redis/"))?.get_connection()
    })
}

fn schema(c: &mut postgres::Client) {
    retry("schema", || {
        c.batch_execute("CREATE TABLE IF NOT EXISTS visits (id bigserial PRIMARY KEY, at timestamptz NOT NULL DEFAULT now(), path text NOT NULL)")
    });
}

fn api() {
    let server = tiny_http::Server::http("0.0.0.0:8080").expect("bind");
    let json_hdr = tiny_http::Header::from_bytes("Content-Type", "application/json").unwrap();
    let mut db: Option<postgres::Client> = None;
    let mut cache: Option<redis::Connection> = None;
    for req in server.incoming_requests() {
        let url = req.url().to_string();
        if url == "/healthz" {
            let _ = req.respond(
                tiny_http::Response::from_string("{\"ok\":true}").with_header(json_hdr.clone()),
            );
            continue;
        }
        if db.is_none() {
            db = postgres::Client::connect(
                &env("DATABASE_URL", "postgres://demo:demo@postgres/demo"),
                postgres::NoTls,
            )
            .ok();
            if let Some(c) = db.as_mut() {
                let _ = c.batch_execute("CREATE TABLE IF NOT EXISTS visits (id bigserial PRIMARY KEY, at timestamptz NOT NULL DEFAULT now(), path text NOT NULL)");
            }
        }
        if cache.is_none() {
            cache = redis::Client::open(env("REDIS_URL", "redis://redis/"))
                .and_then(|c| c.get_connection())
                .ok();
        }
        let body = match (url.as_str(), db.as_mut(), cache.as_mut()) {
            ("/api/hit", Some(d), Some(c)) => {
                let hits: redis::RedisResult<i64> = c.incr("hits", 1);
                let ins = d.execute("INSERT INTO visits (path) VALUES ($1)", &[&url]);
                match (hits, ins) {
                    (Ok(h), Ok(_)) => Some(json!({"hits": h})),
                    (h, i) => {
                        eprintln!("hit failed: redis={:?} pg={:?}", h.err(), i.err());
                        db = None;
                        cache = None;
                        None
                    }
                }
            }
            ("/api/stats", _, Some(c)) => {
                let hits: i64 = c.get("hits").unwrap_or(0);
                let rows: i64 = c.get("stats:rows").unwrap_or(-1);
                let beat: i64 = c.get("worker:beat").unwrap_or(0);
                Some(
                    json!({"hits": hits, "rows": rows, "worker_age_s": now() as i64 - beat, "host": env("HOSTNAME", "")}),
                )
            }
            _ => None,
        };
        let _ = match body {
            Some(b) => req.respond(
                tiny_http::Response::from_string(b.to_string()).with_header(json_hdr.clone()),
            ),
            None => req.respond(tiny_http::Response::from_string("{}").with_status_code(503)),
        };
    }
}

fn worker() {
    let mut db = pg();
    schema(&mut db);
    let mut cache = rd();
    loop {
        match db.query_one("SELECT count(*) FROM visits", &[]) {
            Ok(r) => {
                let n: i64 = r.get(0);
                let _: redis::RedisResult<()> = cache.set("stats:rows", n);
            }
            Err(e) => eprintln!("count: {e}"),
        }
        let _: redis::RedisResult<()> = cache.set("worker:beat", now() as i64);
        std::thread::sleep(Duration::from_secs(10));
    }
}

fn main() {
    match std::env::args().nth(1).as_deref() {
        Some("api") => api(),
        Some("worker") => worker(),
        _ => {
            eprintln!("usage: krab-demo api|worker");
            std::process::exit(2);
        }
    }
}
