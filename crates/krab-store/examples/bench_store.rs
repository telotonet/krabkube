use bytes::Bytes;
use redb::{Builder, Database, Durability, ReadableDatabase, ReadableTable, TableDefinition};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

const KV: TableDefinition<&str, &[u8]> = TableDefinition::new("kv");
const META: TableDefinition<&str, u64> = TableDefinition::new("meta");
const N: usize = 10_000;
const DELETES: usize = 1_000;

fn key(i: usize) -> String {
    format!("pods/ns{}/pod-{i:06}", i % 50)
}

fn obj(i: usize) -> Vec<u8> {
    let mut s = format!(
        "{{\"apiVersion\":\"v1\",\"kind\":\"Pod\",\"metadata\":{{\"name\":\"pod-{i:06}\",\"namespace\":\"ns{}\",\"resourceVersion\":\"{i}\"}},\"spec\":{{\"containers\":[{{\"name\":\"c\",\"image\":\"registry.example/app:1.{i}\",\"args\":[",
        i % 50
    );
    let mut j = 0;
    while s.len() < 2040 {
        s.push_str(&format!("\"--flag-{j}=value-{}\",", i * 31 + j));
        j += 1;
    }
    s.push_str("\"end\"]}]}}");
    s.into_bytes()
}

fn peak_rss_kb() -> u64 {
    #[cfg(target_os = "linux")]
    {
        let s = std::fs::read_to_string("/proc/self/status").unwrap();
        for l in s.lines() {
            if let Some(v) = l.strip_prefix("VmHWM:") {
                return v.trim().trim_end_matches(" kB").trim().parse().unwrap();
            }
        }
        0
    }
    #[cfg(not(target_os = "linux"))]
    {
        let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
        unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut ru) };
        ru.ru_maxrss as u64 / 1024
    }
}

fn pct(v: &mut [Duration], p: f64) -> f64 {
    v.sort_unstable();
    v[((v.len() as f64 * p) as usize).min(v.len() - 1)].as_secs_f64() * 1e6
}

fn dir_size(dir: &std::path::Path) -> u64 {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().metadata().unwrap().len())
        .sum()
}

trait Engine {
    fn put(&mut self, k: &str, v: &[u8], rev: u64);
    fn del(&mut self, k: &str, rev: u64);
    fn load(&mut self) -> BTreeMap<Arc<str>, Bytes>;
}

struct R(Database);

impl R {
    fn open(dir: &std::path::Path) -> Self {
        let mut b = Builder::new();
        b.set_cache_size(4 << 20);
        let db = b.create(dir.join("db.redb")).unwrap();
        let tx = db.begin_write().unwrap();
        tx.open_table(KV).unwrap();
        tx.open_table(META).unwrap();
        tx.commit().unwrap();
        R(db)
    }
}

impl Engine for R {
    fn put(&mut self, k: &str, v: &[u8], rev: u64) {
        let mut tx = self.0.begin_write().unwrap();
        tx.set_durability(Durability::Immediate).unwrap();
        {
            tx.open_table(KV).unwrap().insert(k, v).unwrap();
            tx.open_table(META).unwrap().insert("rev", rev).unwrap();
        }
        tx.commit().unwrap();
    }
    fn del(&mut self, k: &str, rev: u64) {
        let mut tx = self.0.begin_write().unwrap();
        tx.set_durability(Durability::Immediate).unwrap();
        {
            tx.open_table(KV).unwrap().remove(k).unwrap();
            tx.open_table(META).unwrap().insert("rev", rev).unwrap();
        }
        tx.commit().unwrap();
    }
    fn load(&mut self) -> BTreeMap<Arc<str>, Bytes> {
        let rx = self.0.begin_read().unwrap();
        let mut m = BTreeMap::new();
        for it in rx.open_table(KV).unwrap().iter().unwrap() {
            let (k, v) = it.unwrap();
            m.insert(Arc::from(k.value()), Bytes::copy_from_slice(v.value()));
        }
        m
    }
}

struct S(rusqlite::Connection);

impl S {
    fn open(dir: &std::path::Path, sync: &str) -> Self {
        let c = rusqlite::Connection::open(dir.join("db.sqlite")).unwrap();
        c.pragma_update(None, "journal_mode", "WAL").unwrap();
        c.pragma_update(None, "synchronous", sync).unwrap();
        c.execute_batch(
            "CREATE TABLE IF NOT EXISTS kv(k TEXT PRIMARY KEY, v BLOB NOT NULL) WITHOUT ROWID;
             CREATE TABLE IF NOT EXISTS meta(k TEXT PRIMARY KEY, v INTEGER NOT NULL);",
        )
        .unwrap();
        S(c)
    }
}

impl Engine for S {
    fn put(&mut self, k: &str, v: &[u8], rev: u64) {
        let tx = self.0.transaction().unwrap();
        tx.execute("INSERT OR REPLACE INTO kv(k,v) VALUES(?1,?2)", (k, v))
            .unwrap();
        tx.execute(
            "INSERT OR REPLACE INTO meta(k,v) VALUES('rev',?1)",
            [rev as i64],
        )
        .unwrap();
        tx.commit().unwrap();
    }
    fn del(&mut self, k: &str, rev: u64) {
        let tx = self.0.transaction().unwrap();
        tx.execute("DELETE FROM kv WHERE k=?1", [k]).unwrap();
        tx.execute(
            "INSERT OR REPLACE INTO meta(k,v) VALUES('rev',?1)",
            [rev as i64],
        )
        .unwrap();
        tx.commit().unwrap();
    }
    fn load(&mut self) -> BTreeMap<Arc<str>, Bytes> {
        let mut st = self.0.prepare("SELECT k,v FROM kv ORDER BY k").unwrap();
        let mut rows = st.query([]).unwrap();
        let mut m = BTreeMap::new();
        while let Some(r) = rows.next().unwrap() {
            let k: String = r.get(0).unwrap();
            let v: Vec<u8> = r.get(1).unwrap();
            m.insert(Arc::from(k.as_str()), Bytes::from(v));
        }
        m
    }
}

fn engine(name: &str, dir: &std::path::Path) -> Box<dyn Engine> {
    match name {
        "redb" => Box::new(R::open(dir)),
        "sqlite-normal" => Box::new(S::open(dir, "NORMAL")),
        "sqlite-full" => Box::new(S::open(dir, "FULL")),
        _ => panic!("engine: redb | sqlite-normal | sqlite-full"),
    }
}

fn main() {
    let mut a = std::env::args().skip(1);
    let name = a.next().expect("engine");
    let dir = std::path::PathBuf::from(a.next().expect("dir"));
    let phase = a.next().expect("phase: write | cold");
    std::fs::create_dir_all(&dir).unwrap();
    if phase == "write" {
        let mut e = engine(&name, &dir);
        let mut lat = Vec::with_capacity(N);
        let t0 = Instant::now();
        for i in 0..N {
            let v = obj(i);
            let t = Instant::now();
            e.put(&key(i), &v, i as u64 + 2);
            lat.push(t.elapsed());
        }
        let wall = t0.elapsed();
        let size_full = dir_size(&dir) / 1024;
        let t = Instant::now();
        for i in 0..DELETES {
            e.del(&key(i), (N + i) as u64 + 2);
        }
        let del = t.elapsed();
        drop(e);
        println!(
            "{name} write: p50={:.0}us p99={:.0}us total={:.2}s file_after_write={}KiB file_after_delete={}KiB delete1k={:.2}s rss_hwm={}KiB",
            pct(&mut lat, 0.5),
            pct(&mut lat, 0.99),
            wall.as_secs_f64(),
            size_full,
            dir_size(&dir) / 1024,
            del.as_secs_f64(),
            peak_rss_kb()
        );
    } else {
        let t = Instant::now();
        let mut e = engine(&name, &dir);
        let m = e.load();
        println!(
            "{name} cold: open+load={:.1}ms keys={} rss_hwm={}KiB",
            t.elapsed().as_secs_f64() * 1e3,
            m.len(),
            peak_rss_kb()
        );
    }
}
