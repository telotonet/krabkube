use bytes::Bytes;
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex, PoisonError};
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

    pub fn get(&self, key: &str) -> Option<Bytes> {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .data
            .get(key)
            .cloned()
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
            .collect();
        Snapshot { rev: g.rev, items }
    }

    pub fn put(&self, key: &str, build: impl FnOnce(u64) -> Bytes) -> u64 {
        let mut g = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        g.rev += 1;
        let rev = g.rev;
        let obj = build(rev);
        #[cfg(feature = "redb")]
        if let Some(p) = &self.persist {
            p.put(key, rev, &obj).expect("store write failed");
        }
        let key: Arc<str> = match g.data.get_key_value(key) {
            Some((k, _)) => k.clone(),
            None => Arc::from(key),
        };
        let kind = if g.data.insert(key.clone(), obj.clone()).is_some() {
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
                obj,
            },
        );
        rev
    }

    pub fn delete(&self, key: &str, build: impl FnOnce(u64, &Bytes) -> Bytes) -> Option<u64> {
        let mut g = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let (k, old) = g.data.remove_entry(key)?;
        g.rev += 1;
        let rev = g.rev;
        let obj = build(rev, &old);
        #[cfg(feature = "redb")]
        if let Some(p) = &self.persist {
            p.delete(&k, rev).expect("store write failed");
        }
        self.record(
            &mut g,
            Event {
                rev,
                kind: EventKind::Deleted,
                key: k,
                obj,
            },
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
        let obj = build(g.data.get(key), rev)?;
        g.rev = rev;
        #[cfg(feature = "redb")]
        if let Some(p) = &self.persist {
            p.put(key, rev, &obj).expect("store write failed");
        }
        let key: Arc<str> = match g.data.get_key_value(key) {
            Some((k, _)) => k.clone(),
            None => Arc::from(key),
        };
        let kind = if g.data.insert(key.clone(), obj.clone()).is_some() {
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
                obj: obj.clone(),
            },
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
        let obj = build(old, rev)?;
        let (k, _) = g.data.remove_entry(key).unwrap();
        g.rev = rev;
        #[cfg(feature = "redb")]
        if let Some(p) = &self.persist {
            p.delete(&k, rev).expect("store write failed");
        }
        self.record(
            &mut g,
            Event {
                rev,
                kind: EventKind::Deleted,
                key: k,
                obj: obj.clone(),
            },
        );
        Ok(Some((rev, obj)))
    }

    fn record(&self, g: &mut Inner, ev: Event) {
        g.log_bytes += ev.obj.len() + ev.key.len() + 32;
        g.log.push_back(ev.clone());
        while g.log_bytes > self.log_limit && g.log.len() > 1 {
            let old = g.log.pop_front().unwrap();
            g.log_bytes -= old.obj.len() + old.key.len() + 32;
            g.oldest_rev = old.rev + 1;
        }
        let _ = self.tx.send(ev);
    }

    pub fn watch(&self, prefix: &str, since: Option<u64>) -> Result<Watch, WatchError> {
        let g = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let rx = self.tx.subscribe();
        let initial = match since {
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
        Ok(Watch {
            initial,
            rx,
            last_rev: g.rev,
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
