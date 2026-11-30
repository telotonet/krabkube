use super::{Inner, MemStore};
use bytes::Bytes;
use redb::{Builder, Database, Durability, ReadableDatabase, ReadableTable, TableDefinition};
use std::collections::{BTreeMap, VecDeque};
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;
use tokio::sync::broadcast;

const KV: TableDefinition<&str, &[u8]> = TableDefinition::new("kv");
const META: TableDefinition<&str, u64> = TableDefinition::new("meta");
const REV: &str = "rev";
const CACHE_BYTES: usize = 4 << 20;
const FLUSH_EVERY: Duration = Duration::from_millis(100);

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum SyncMode {
    #[default]
    Immediate,
    Eventual,
}

impl std::str::FromStr for SyncMode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "immediate" => Ok(SyncMode::Immediate),
            "eventual" => Ok(SyncMode::Eventual),
            other => Err(format!("unknown store sync mode: {other}")),
        }
    }
}

fn io_err(e: impl std::error::Error + Send + Sync + 'static) -> io::Error {
    io::Error::other(e)
}

fn flush(db: &Database) -> io::Result<()> {
    let mut tx = db.begin_write().map_err(io_err)?;
    tx.set_durability(Durability::Immediate).map_err(io_err)?;
    tx.commit().map_err(io_err)
}

pub(crate) struct Persist {
    db: Arc<Database>,
    mode: SyncMode,
    dirty: Arc<AtomicBool>,
    stop: Mutex<Option<Sender<()>>>,
    flusher: Mutex<Option<JoinHandle<()>>>,
}

impl Persist {
    fn begin(&self) -> io::Result<redb::WriteTransaction> {
        let mut tx = self.db.begin_write().map_err(io_err)?;
        let d = match self.mode {
            SyncMode::Immediate => Durability::Immediate,
            SyncMode::Eventual => Durability::None,
        };
        tx.set_durability(d).map_err(io_err)?;
        Ok(tx)
    }

    fn finish(&self, tx: redb::WriteTransaction) -> io::Result<()> {
        tx.commit().map_err(io_err)?;
        if self.mode == SyncMode::Eventual {
            self.dirty.store(true, Ordering::Release);
        }
        Ok(())
    }

    pub(crate) fn put(&self, key: &str, rev: u64, obj: &[u8]) -> io::Result<()> {
        let tx = self.begin()?;
        {
            let mut kv = tx.open_table(KV).map_err(io_err)?;
            kv.insert(key, obj).map_err(io_err)?;
            let mut meta = tx.open_table(META).map_err(io_err)?;
            meta.insert(REV, rev).map_err(io_err)?;
        }
        self.finish(tx)
    }

    pub(crate) fn delete(&self, key: &str, rev: u64) -> io::Result<()> {
        let tx = self.begin()?;
        {
            let mut kv = tx.open_table(KV).map_err(io_err)?;
            kv.remove(key).map_err(io_err)?;
            let mut meta = tx.open_table(META).map_err(io_err)?;
            meta.insert(REV, rev).map_err(io_err)?;
        }
        self.finish(tx)
    }
}

impl Drop for Persist {
    fn drop(&mut self) {
        drop(
            self.stop
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take(),
        );
        if let Some(h) = self
            .flusher
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            let _ = h.join();
        }
        if self.mode == SyncMode::Eventual {
            let _ = flush(&self.db);
        }
    }
}

fn open_db(path: &Path, mode: SyncMode) -> io::Result<(Persist, u64, BTreeMap<Arc<str>, Bytes>)> {
    let mut b = Builder::new();
    b.set_cache_size(CACHE_BYTES);
    let db = b.create(path).map_err(io_err)?;
    let tx = db.begin_write().map_err(io_err)?;
    {
        tx.open_table(KV).map_err(io_err)?;
        tx.open_table(META).map_err(io_err)?;
    }
    tx.commit().map_err(io_err)?;
    let rx = db.begin_read().map_err(io_err)?;
    let rev = rx
        .open_table(META)
        .map_err(io_err)?
        .get(REV)
        .map_err(io_err)?
        .map_or(1, |v| v.value());
    let mut data = BTreeMap::new();
    for item in rx.open_table(KV).map_err(io_err)?.iter().map_err(io_err)? {
        let (k, v) = item.map_err(io_err)?;
        data.insert(Arc::from(k.value()), Bytes::copy_from_slice(v.value()));
    }
    drop(rx);
    let db = Arc::new(db);
    let dirty = Arc::new(AtomicBool::new(false));
    let (stop, flusher) = if mode == SyncMode::Eventual {
        let (tx, rx) = mpsc::channel::<()>();
        let (db2, dirty2) = (db.clone(), dirty.clone());
        let h = std::thread::spawn(move || {
            while let Err(RecvTimeoutError::Timeout) = rx.recv_timeout(FLUSH_EVERY) {
                if dirty2.swap(false, Ordering::AcqRel) && flush(&db2).is_err() {
                    dirty2.store(true, Ordering::Release);
                }
            }
        });
        (Some(tx), Some(h))
    } else {
        (None, None)
    };
    Ok((
        Persist {
            db,
            mode,
            dirty,
            stop: Mutex::new(stop),
            flusher: Mutex::new(flusher),
        },
        rev,
        data,
    ))
}

impl MemStore {
    pub fn open(
        path: impl AsRef<Path>,
        log_limit_bytes: usize,
        subscriber_queue: usize,
    ) -> io::Result<Arc<Self>> {
        Self::open_with(path, log_limit_bytes, subscriber_queue, SyncMode::Immediate)
    }

    pub fn open_with(
        path: impl AsRef<Path>,
        log_limit_bytes: usize,
        subscriber_queue: usize,
        mode: SyncMode,
    ) -> io::Result<Arc<Self>> {
        let (persist, rev, data) = open_db(path.as_ref(), mode)?;
        let (tx, _) = broadcast::channel(subscriber_queue);
        Ok(Arc::new(Self {
            inner: Mutex::new(Inner {
                rev,
                data,
                log: VecDeque::new(),
                log_bytes: 0,
                oldest_rev: rev + 1,
            }),
            tx,
            log_limit: log_limit_bytes,
            codec: std::sync::OnceLock::new(),
            persist: Some(persist),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    fn tmp(name: &str) -> std::path::PathBuf {
        static N: AtomicUsize = AtomicUsize::new(0);
        let d = std::env::temp_dir().join(format!(
            "krab-store-{name}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&d).unwrap();
        d.join("store.redb")
    }

    fn put(s: &MemStore, k: &str, v: &'static str) -> u64 {
        s.put(k, |_| Bytes::from_static(v.as_bytes()))
    }

    #[test]
    fn restart_keeps_data_and_rev() {
        let p = tmp("restart");
        let (r1, r2);
        {
            let s = MemStore::open(&p, 1 << 20, 16).unwrap();
            r1 = put(&s, "pods/a", "1");
            r2 = put(&s, "pods/b", "2");
            put(&s, "pods/a", "3");
        }
        let s = MemStore::open(&p, 1 << 20, 16).unwrap();
        assert_eq!(s.rev(), r2 + 1);
        assert!(r2 > r1);
        assert_eq!(s.get("pods/a").unwrap(), Bytes::from_static(b"3"));
        assert_eq!(s.get("pods/b").unwrap(), Bytes::from_static(b"2"));
        assert_eq!(s.list("pods/").items.len(), 2);
    }

    #[test]
    fn restart_with_delete() {
        let p = tmp("delete");
        let rev;
        {
            let s = MemStore::open(&p, 1 << 20, 16).unwrap();
            put(&s, "pods/a", "1");
            put(&s, "pods/b", "2");
            rev = s.delete("pods/a", |_, o| o.clone()).unwrap();
        }
        let s = MemStore::open(&p, 1 << 20, 16).unwrap();
        assert_eq!(s.rev(), rev);
        assert!(s.get("pods/a").is_none());
        assert!(s.get("pods/b").is_some());
    }

    #[test]
    fn rev_monotonic_across_restarts() {
        let p = tmp("mono");
        let mut last = 0;
        for _ in 0..5 {
            let s = MemStore::open(&p, 1 << 20, 16).unwrap();
            assert!(s.rev() >= last);
            let r = put(&s, "k", "v");
            assert!(r > last);
            last = r;
        }
    }

    #[test]
    fn watch_history_empty_after_open() {
        let p = tmp("watch");
        let old;
        {
            let s = MemStore::open(&p, 1 << 20, 16).unwrap();
            old = put(&s, "pods/a", "1");
            put(&s, "pods/b", "2");
        }
        let s = MemStore::open(&p, 1 << 20, 16).unwrap();
        assert!(matches!(
            s.watch("pods/", Some(old - 1)),
            Err(crate::WatchError::Expired { .. })
        ));
        assert!(s.watch("pods/", Some(s.rev())).is_ok());
        assert_eq!(s.watch("pods/", None).ok().unwrap().initial.len(), 2);
    }

    #[test]
    fn eventual_flushes_on_drop() {
        let p = tmp("eventual");
        let rev;
        {
            let s = MemStore::open_with(&p, 1 << 20, 16, SyncMode::Eventual).unwrap();
            for i in 0..100 {
                put(&s, &format!("k{i}"), "v");
            }
            rev = s.rev();
        }
        let s = MemStore::open(&p, 1 << 20, 16).unwrap();
        assert_eq!(s.rev(), rev);
        assert_eq!(s.list("k").items.len(), 100);
    }

    #[test]
    fn concurrent_puts() {
        let p = tmp("conc");
        let s = MemStore::open(&p, 1 << 20, 16).unwrap();
        let start = s.rev();
        let hs: Vec<_> = (0..4)
            .map(|t| {
                let s = s.clone();
                std::thread::spawn(move || {
                    (0..50)
                        .map(|i| s.put(&format!("t{t}/{i}"), |_| Bytes::from_static(b"v")))
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        let mut revs: Vec<u64> = hs.into_iter().flat_map(|h| h.join().unwrap()).collect();
        revs.sort_unstable();
        assert_eq!(revs, (start + 1..=start + 200).collect::<Vec<_>>());
        drop(s);
        let s = MemStore::open(&p, 1 << 20, 16).unwrap();
        assert_eq!(s.rev(), start + 200);
        assert_eq!(s.list("t").items.len(), 200);
    }
}
