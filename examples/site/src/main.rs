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
        postgres::Client::connect(&env("DATABASE_URL", "postgres://demo:demo@postgres/demo"), postgres::NoTls)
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
    let mut db = pg();
    schema(&mut db);
    let mut cache = rd();
    let server = tiny_http::Server::http("0.0.0.0:8080").expect("bind");
    let json_hdr = tiny_http::Header::from_bytes("Content-Type", "application/json").unwrap();
    for req in server.incoming_requests() {
        let url = req.url().to_string();
        let body = match url.as_str() {
            "/healthz" => Some(json!({"ok": true})),
            "/api/hit" => {
                let hits: redis::RedisResult<i64> = cache.incr("hits", 1);
                let ins = db.execute("INSERT INTO visits (path) VALUES ($1)", &[&url]);
                match (hits, ins) {
                    (Ok(h), Ok(_)) => Some(json!({"hits": h})),
                    (h, i) => {
                        eprintln!("hit failed: redis={:?} pg={:?}", h.err(), i.err());
                        None
                    }
                }
            }
            "/api/stats" => {
                let hits: i64 = cache.get("hits").unwrap_or(0);
                let rows: i64 = cache.get("stats:rows").unwrap_or(-1);
                let beat: i64 = cache.get("worker:beat").unwrap_or(0);
                Some(json!({"hits": hits, "rows": rows, "worker_age_s": now() as i64 - beat, "host": env("HOSTNAME", "")}))
            }
            _ => None,
        };
        let _ = match body {
            Some(b) => req.respond(tiny_http::Response::from_string(b.to_string()).with_header(json_hdr.clone())),
            None => req.respond(tiny_http::Response::from_string("{}").with_status_code(404)),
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
