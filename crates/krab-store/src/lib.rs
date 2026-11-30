use bytes::Bytes;
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use tokio::sync::broadcast;

#[cfg(feature = "redb")]
mod persist;
#[cfg(feature = "redb")]
pub use persist::SyncMode;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum EventKind {
    Added,
    Modified,
    Deleted,
}

impl EventKind {
    pub fn as_str(self) -> &'static str {
        match self {
            EventKind::Added => "ADDED",
            EventKind::Modified => "MODIFIED",
            EventKind::Deleted => "DELETED",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Event {
    pub rev: u64,
    pub kind: EventKind,
    pub key: Arc<str>,
    pub obj: Bytes,
}

pub struct Snapshot {
    pub rev: u64,
    pub items: Vec<(Arc<str>, Bytes)>,
}

pub struct Watch {
    pub initial: Vec<Event>,
    pub rx: broadcast::Receiver<Event>,
    pub last_rev: u64,
}

pub enum WatchError {
    Expired { oldest: u64 },
}

pub trait Codec: Send + Sync {
    fn applies(&self, key: &str) -> bool;
    fn seal(&self, key: &str, plain: &[u8]) -> Bytes;
    fn open(&self, key: &str, stored: &Bytes) -> Option<Bytes>;
    fn sealed(&self, stored: &[u8]) -> bool;
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Resealed {
    pub rewritten: usize,
    pub unreadable: usize,
}

struct Inner {
    rev: u64,
    data: BTreeMap<Arc<str>, Bytes>,
    log: VecDeque<Event>,
    log_bytes: usize,
    oldest_rev: u64,
}

pub struct MemStore {
    inner: Mutex<Inner>,
    tx: broadcast::Sender<Event>,
    log_limit: usize,
    codec: OnceLock<Box<dyn Codec>>,
    #[cfg(feature = "redb")]
    persist: Option<persist::Persist>,
}

impl MemStore {
    pub fn new(log_limit_bytes: usize, subscriber_queue: usize) -> Arc<Self> {
        let (tx, _) = broadcast::channel(subscriber_queue);
        Arc::new(Self {
            inner: Mutex::new(Inner {
                rev: 1,
                data: BTreeMap::new(),
                log: VecDeque::new(),
                log_bytes: 0,
                oldest_rev: 1,
            }),
            tx,
            log_limit: log_limit_bytes,
            codec: OnceLock::new(),
            #[cfg(feature = "redb")]
            persist: None,
        })
    }

    pub fn rev(&self) -> u64 {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .rev
    }

    pub fn set_codec(&self, codec: Box<dyn Codec>) -> bool {
        self.codec.set(codec).is_ok()
    }

    fn seal(&self, key: &str, obj: &Bytes) -> Bytes {
        match self.codec.get() {
            Some(c) if c.applies(key) => c.seal(key, obj),
            _ => obj.clone(),
        }
    }

    fn unseal(&self, key: &str, obj: &Bytes) -> Bytes {
        match self.codec.get() {
            Some(c) if c.applies(key) => c.open(key, obj).unwrap_or_default(),
            _ => obj.clone(),
        }
    }

    fn open_event(&self, mut ev: Event) -> Event {
        ev.obj = self.unseal(&ev.key, &ev.obj);
        ev
    }

    pub fn reseal(&self, all: bool) -> std::io::Result<Resealed> {
        let mut out = Resealed::default();
        let Some(c) = self.codec.get() else {
            return Ok(out);
        };
        let mut g = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let keys: Vec<Arc<str>> = g.data.keys().filter(|k| c.applies(k)).cloned().collect();
        for k in keys {
            let cur = g.data[&k].clone();
            let Some(plain) = c.open(&k, &cur) else {
                out.unreadable += 1;
                continue;
            };
            if c.sealed(&cur) && !all {
                continue;
            }
            let new = c.seal(&k, &plain);
            if new == cur {
                continue;
            }
            #[cfg(feature = "redb")]
            if let Some(p) = &self.persist {
                p.put(&k, g.rev, &new)?;
            }
            g.data.insert(k, new);
            out.rewritten += 1;
        }
        Ok(out)
    }

    pub fn get(&self, key: &str) -> Option<Bytes> {
        let b = self
            .inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .data
            .get(key)
            .cloned()?;
        Some(self.unseal(key, &b))
    }

    pub fn list(&self, prefix: &str) -> Snapshot {
        let g = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let items = g
            .data
            .range::<str, _>((
                std::ops::Bound::Included(prefix),
                std::ops::Bound::Unbounded,
            ))
            .take_while(|(k, _)| k.starts_with(prefix))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect::<Vec<_>>();
        let rev = g.rev;
        drop(g);
        let items = items
            .into_iter()
            .map(|(k, v)| {
                let v = self.unseal(&k, &v);
                (k, v)
            })
            .collect();
        Snapshot { rev, items }
    }

    pub fn put(&self, key: &str, build: impl FnOnce(u64) -> Bytes) -> u64 {
        let mut g = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        g.rev += 1;
        let rev = g.rev;
        let obj = build(rev);
        let stored = self.seal(key, &obj);
        #[cfg(feature = "redb")]
        if let Some(p) = &self.persist {
            p.put(key, rev, &stored).expect("store write failed");
        }
        let key: Arc<str> = match g.data.get_key_value(key) {
            Some((k, _)) => k.clone(),
            None => Arc::from(key),
        };
        let kind = if g.data.insert(key.clone(), stored.clone()).is_some() {
            EventKind::Modified
        } else {
            EventKind::Added
        };
        self.record(
            &mut g,
            Event {
                rev,
                kind,
                key,
                obj: stored,
            },
            obj,
        );
        rev
    }

    pub fn delete(&self, key: &str, build: impl FnOnce(u64, &Bytes) -> Bytes) -> Option<u64> {
        let mut g = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let (k, old) = g.data.remove_entry(key)?;
        g.rev += 1;
        let rev = g.rev;
        let obj = build(rev, &self.unseal(&k, &old));
        #[cfg(feature = "redb")]
        if let Some(p) = &self.persist {
            p.delete(&k, rev).expect("store write failed");
        }
        let stored = self.seal(&k, &obj);
        self.record(
            &mut g,
            Event {
                rev,
                kind: EventKind::Deleted,
                key: k,
                obj: stored,
            },
            obj,
        );
        Some(rev)
    }

    pub fn put_checked<E>(
        &self,
        key: &str,
        build: impl FnOnce(Option<&Bytes>, u64) -> Result<Bytes, E>,
    ) -> Result<(u64, Bytes), E> {
        let mut g = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let rev = g.rev + 1;
        let cur = g.data.get(key).map(|b| self.unseal(key, b));
        let obj = build(cur.as_ref(), rev)?;
        g.rev = rev;
        let stored = self.seal(key, &obj);
        #[cfg(feature = "redb")]
        if let Some(p) = &self.persist {
            p.put(key, rev, &stored).expect("store write failed");
        }
        let key: Arc<str> = match g.data.get_key_value(key) {
            Some((k, _)) => k.clone(),
            None => Arc::from(key),
        };
        let kind = if g.data.insert(key.clone(), stored.clone()).is_some() {
            EventKind::Modified
        } else {
            EventKind::Added
        };
        self.record(
            &mut g,
            Event {
                rev,
                kind,
                key,
                obj: stored,
            },
            obj.clone(),
        );
        Ok((rev, obj))
    }

    pub fn delete_checked<E>(
        &self,
        key: &str,
        build: impl FnOnce(&Bytes, u64) -> Result<Bytes, E>,
    ) -> Result<Option<(u64, Bytes)>, E> {
        let mut g = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let rev = g.rev + 1;
        let Some(old) = g.data.get(key) else {
            return Ok(None);
        };
        let obj = build(&self.unseal(key, old), rev)?;
        let (k, _) = g.data.remove_entry(key).unwrap();
        g.rev = rev;
        #[cfg(feature = "redb")]
        if let Some(p) = &self.persist {
            p.delete(&k, rev).expect("store write failed");
        }
        let stored = self.seal(&k, &obj);
        self.record(
            &mut g,
            Event {
                rev,
                kind: EventKind::Deleted,
                key: k,
                obj: stored,
            },
            obj.clone(),
        );
        Ok(Some((rev, obj)))
    }

    fn record(&self, g: &mut Inner, ev: Event, plain: Bytes) {
        g.log_bytes += ev.obj.len() + ev.key.len() + 32;
        let sent = Event {
            obj: plain,
            key: ev.key.clone(),
            ..ev
        };
        g.log.push_back(ev);
        while g.log_bytes > self.log_limit && g.log.len() > 1 {
            let old = g.log.pop_front().unwrap();
            g.log_bytes -= old.obj.len() + old.key.len() + 32;
            g.oldest_rev = old.rev + 1;
        }
        let _ = self.tx.send(sent);
    }

    pub fn watch(&self, prefix: &str, since: Option<u64>) -> Result<Watch, WatchError> {
        let g = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let rx = self.tx.subscribe();
        let initial: Vec<Event> = match since {
            None | Some(0) => g
                .data
                .range::<str, _>((
                    std::ops::Bound::Included(prefix),
                    std::ops::Bound::Unbounded,
                ))
                .take_while(|(k, _)| k.starts_with(prefix))
                .map(|(k, v)| Event {
                    rev: g.rev,
                    kind: EventKind::Added,
                    key: k.clone(),
                    obj: v.clone(),
                })
                .collect(),
            Some(n) => {
                if n + 1 < g.oldest_rev {
                    return Err(WatchError::Expired {
                        oldest: g.oldest_rev,
                    });
                }
                g.log
                    .iter()
                    .filter(|e| e.rev > n && e.key.starts_with(prefix))
                    .cloned()
                    .collect()
            }
        };
        let last_rev = g.rev;
        drop(g);
        let initial = initial
            .into_iter()
            .map(|e: Event| self.open_event(e))
            .collect();
        Ok(Watch {
            initial,
            rx,
            last_rev,
        })
    }

    pub fn log_bytes(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .log_bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rev_monotonic_and_list() {
        let s = MemStore::new(1 << 20, 16);
        let r1 = s.put("pods/a/x", |r| Bytes::from(format!("{r}")));
        let r2 = s.put("pods/a/y", |r| Bytes::from(format!("{r}")));
        assert!(r2 > r1);
        assert_eq!(s.list("pods/a/").items.len(), 2);
        assert_eq!(s.list("nodes/").items.len(), 0);
    }

    #[test]
    fn watch_backlog_and_expiry() {
        let s = MemStore::new(200, 16);
        let start = s.rev();
        for i in 0..50 {
            s.put(&format!("pods/a/{i}"), |_| {
                Bytes::from_static(b"0123456789")
            });
        }
        assert!(matches!(
            s.watch("pods/", Some(start)),
            Err(WatchError::Expired { .. })
        ));
        let w = s.watch("pods/", Some(s.rev() - 1)).ok().unwrap();
        assert_eq!(w.initial.len(), 1);
        let w = s.watch("pods/", None).ok().unwrap();
        assert_eq!(w.initial.len(), 50);
    }

    #[test]
    fn delete_emits_event() {
        let s = MemStore::new(1 << 20, 16);
        s.put("pods/a/x", |_| Bytes::from_static(b"1"));
        let r = s.rev();
        assert!(s.delete("pods/a/x", |_, o| o.clone()).is_some());
        let w = s.watch("pods/", Some(r)).ok().unwrap();
        assert_eq!(w.initial[0].kind, EventKind::Deleted);
    }

    struct Rev;

    impl Codec for Rev {
        fn applies(&self, key: &str) -> bool {
            key.starts_with("s/")
        }
        fn seal(&self, _: &str, plain: &[u8]) -> Bytes {
            let mut v = vec![0u8];
            v.extend(plain.iter().rev());
            Bytes::from(v)
        }
        fn open(&self, _: &str, stored: &Bytes) -> Option<Bytes> {
            match stored.split_first() {
                Some((0, rest)) => {
                    Some(Bytes::from(rest.iter().rev().copied().collect::<Vec<_>>()))
                }
                Some((b'!', _)) => None,
                _ => Some(stored.clone()),
            }
        }
        fn sealed(&self, stored: &[u8]) -> bool {
            stored.first() == Some(&0)
        }
    }

    #[test]
    fn codec_seals_data_and_log_but_serves_plain() {
        let s = MemStore::new(1 << 20, 16);
        s.put("s/a/x", |_| Bytes::from_static(b"old"));
        s.put("c/a/x", |_| Bytes::from_static(b"cm"));
        s.put("s/a/bad", |_| Bytes::from_static(b"!x"));
        assert!(s.set_codec(Box::new(Rev)));
        assert_eq!(
            s.reseal(false).unwrap(),
            Resealed {
                rewritten: 1,
                unreadable: 1
            }
        );
        let start = s.rev();
        let mut w = s.watch("s/", Some(start)).ok().unwrap();
        let (_, b) = s
            .put_checked("s/a/x", |cur, _| {
                assert_eq!(cur.unwrap().as_ref(), b"old");
                Ok::<_, ()>(Bytes::from_static(b"abc"))
            })
            .unwrap();
        assert_eq!(b.as_ref(), b"abc");
        assert_eq!(w.rx.try_recv().unwrap().obj.as_ref(), b"abc");
        {
            let g = s.inner.lock().unwrap();
            assert_eq!(g.data["s/a/x"].as_ref(), b"\0cba");
            assert_eq!(g.data["c/a/x"].as_ref(), b"cm");
            assert_eq!(g.log.back().unwrap().obj.as_ref(), b"\0cba");
        }
        assert_eq!(s.get("s/a/x").unwrap().as_ref(), b"abc");
        assert!(s.get("s/a/bad").unwrap().is_empty());
        let w = s.watch("s/", Some(start)).ok().unwrap();
        assert_eq!(w.initial[0].obj.as_ref(), b"abc");
        s.delete("s/a/x", |_, o| {
            assert_eq!(o.as_ref(), b"abc");
            o.clone()
        });
        assert_eq!(s.list("s/").items.len(), 1);
    }

    #[test]
    fn checked_writes_keep_rev_on_reject() {
        let s = MemStore::new(1 << 20, 16);
        let (r1, _) = s
            .put_checked("cm/a/x", |cur, rev| {
                assert!(cur.is_none());
                Ok::<_, ()>(Bytes::from(format!("{rev}")))
            })
            .unwrap();
        let before = s.rev();
        assert!(s.put_checked("cm/a/x", |_, _| Err::<Bytes, _>(())).is_err());
        assert_eq!(s.rev(), before);
        let (r2, b) = s
            .put_checked("cm/a/x", |cur, rev| {
                assert_eq!(cur.unwrap().as_ref(), format!("{r1}").as_bytes());
                Ok::<_, ()>(Bytes::from(format!("{rev}")))
            })
            .unwrap();
        assert_eq!(r2, r1 + 1);
        assert_eq!(b.as_ref(), format!("{r2}").as_bytes());
        assert!(
            s.delete_checked("cm/a/x", |_, _| Err::<Bytes, _>(()))
                .is_err()
        );
        assert!(s.get("cm/a/x").is_some());
        assert!(
            s.delete_checked("cm/a/x", |o, _| Ok::<_, ()>(o.clone()))
                .unwrap()
                .is_some()
        );
        assert!(
            s.delete_checked("cm/a/x", |o, _| Ok::<_, ()>(o.clone()))
                .unwrap()
                .is_none()
        );
        let w = s.watch("cm/", Some(before)).ok().unwrap();
        assert_eq!(w.initial.len(), 2);
    }
}
