use crate::App;
use crate::gc::namespace_has_user_objects;
use crate::objects;
use crate::objects_util::{is_docker_bytes, with_rv};
use crate::util::now_secs;
use bytes::Bytes;
use krab_runtime::cgroup::container_usage;
use krab_runtime::host::cpu_busy_ticks;
use krab_runtime::{ContainerInfo, Runtime};
use std::collections::{BTreeSet, HashMap, VecDeque};
use std::sync::{Arc, PoisonError};
use std::time::{Duration, Instant};

const BASE_NAMESPACES: [&str; 4] = ["default", "kube-system", "kube-public", "kube-node-lease"];
const MAX_EVENTS: usize = 256;
const RATE_WINDOW: Duration = Duration::from_secs(10);

struct Known {
    info: ContainerInfo,
    key: String,
    uid: String,
    ns: String,
    name: String,
}

#[derive(Default)]
pub struct Sample {
    pub cpu_nano: Option<u64>,
    pub mem_bytes: u64,
    base: Option<(Instant, u64)>,
}

#[derive(Default)]
pub struct Metrics {
    pub pods: HashMap<String, Sample>,
    pub node_cpu_nano: Option<u64>,
    pub node_mem_bytes: u64,
    node_base: Option<(Instant, u64)>,
    pub window_secs: u64,
}

pub async fn run<R: Runtime>(app: Arc<App<R>>) {
    let mut known: HashMap<String, Known> = HashMap::new();
    let mut event_keys: VecDeque<String> = VecDeque::new();
    let mut namespaces: BTreeSet<String> = BTreeSet::new();
    let mut node_ready: Option<bool> = None;
    let created = now_secs();
    for ns in BASE_NAMESPACES {
        namespaces.insert(ns.to_string());
    }
    let mut tick = tokio::time::interval(app.cfg.poll_interval);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        let listed = app.rt.list().await;
        let ready = listed.is_ok();
        if node_ready != Some(ready) {
            node_ready = Some(ready);
            let key = format!("nodes/{}", app.host.hostname);
            let ip = app.node_ip.as_str();
            let rt_name = format!("{}://", app.rt.name());
            app.store.put(&key, |rev| {
                objects::node(&app.host, rev, created, ready, ip, &rt_name)
            });
        }
        let Ok(list) = listed else { continue };
        let mut seen: BTreeSet<String> = BTreeSet::new();
        let mut managed: Vec<(String, String)> = Vec::new();
        for mut c in list {
            if krab_runtime::is_managed(&c) {
                if c.state == "running"
                    && let (Some(ns), Some(pod)) = (
                        c.labels.get("krab.io/namespace"),
                        c.labels.get("krab.io/pod"),
                    )
                {
                    managed.push((format!("pods/{ns}/{pod}"), c.id.clone()));
                }
                continue;
            }
            seen.insert(c.id.clone());
            let changed = match known.get(&c.id) {
                None => true,
                Some(k) => k.info.state != c.state || k.info.name != c.name,
            };
            if !changed {
                if let Some(k) = known.get_mut(&c.id) {
                    k.info.ip = c.ip;
                }
                continue;
            }
            if app.rt.inspect(&mut c).await.is_err() {
                continue;
            }
            let ns = objects::namespace_of(&c);
            let name = objects::pod_name_of(&c);
            let key = format!("pods/{ns}/{name}");
            let uid = crate::util::uid_from(&c.id);
            let prev_state = known.get(&c.id).map(|k| k.info.state.clone());
            let wrote = app.store.put_checked(&key, |cur, rev| match cur {
                Some(b) if !is_docker_bytes(b) => Err(()),
                _ => Ok(objects::pod(
                    &c,
                    rev,
                    &app.host,
                    &app.node_ip,
                    app.rt.name(),
                )),
            });
            if wrote.is_err() {
                known.insert(
                    c.id.clone(),
                    Known {
                        info: c,
                        key,
                        uid,
                        ns,
                        name,
                    },
                );
                continue;
            }
            if namespaces.insert(ns.clone()) {
                let nk = format!("namespaces/{ns}");
                let _ = app.store.put_checked(&nk, |cur, rev| match cur {
                    Some(_) => Err(()),
                    None => Ok(objects::namespace(&ns, rev, now_secs(), true)),
                });
            }
            let (reason, msg, warn) = match (prev_state.as_deref(), c.state.as_str()) {
                (None, "running") => ("Started", format!("Started container {}", c.name), false),
                (None, "created") => ("Created", format!("Created container {}", c.name), false),
                (None, _) => (
                    "Discovered",
                    format!("Discovered container {} ({})", c.name, c.state),
                    false,
                ),
                (Some(_), "running") => ("Started", format!("Started container {}", c.name), false),
                (Some(_), "restarting") => (
                    "BackOff",
                    format!("Back-off restarting container {}", c.name),
                    true,
                ),
                (Some(_), "exited" | "dead") if c.exit_code == 0 => (
                    "Completed",
                    format!("Container {} exited with code 0", c.name),
                    false,
                ),
                (Some(_), "exited" | "dead") => (
                    "Failed",
                    format!("Container {} exited with code {}", c.name, c.exit_code),
                    true,
                ),
                (Some(_), s) => (
                    "StateChanged",
                    format!("Container {} is {}", c.name, s),
                    false,
                ),
            };
            emit_event(&app, &mut event_keys, &ns, &name, &uid, reason, &msg, warn);
            known.insert(
                c.id.clone(),
                Known {
                    info: c,
                    key,
                    uid,
                    ns,
                    name,
                },
            );
        }
        let gone: Vec<String> = known
            .keys()
            .filter(|id| !seen.contains(*id))
            .cloned()
            .collect();
        for id in gone {
            if let Some(k) = known.remove(&id) {
                let _ = app.store.delete_checked(&k.key, |old, rev| {
                    if is_docker_bytes(old) {
                        Ok(with_rv(old, rev))
                    } else {
                        Err(())
                    }
                });
                emit_event(
                    &app,
                    &mut event_keys,
                    &k.ns,
                    &k.name,
                    &k.uid,
                    "Killing",
                    &format!("Container {} removed", k.info.name),
                    false,
                );
            }
        }
        let live: BTreeSet<&String> = known.values().map(|k| &k.ns).collect();
        let stale: Vec<String> = namespaces
            .iter()
            .filter(|n| !BASE_NAMESPACES.contains(&n.as_str()) && !live.contains(n))
            .cloned()
            .collect();
        for ns in stale {
            namespaces.remove(&ns);
            if namespace_has_user_objects(&app.store, &ns) {
                continue;
            }
            let _ = app
                .store
                .delete_checked(&format!("namespaces/{ns}"), |old, rev| {
                    if is_docker_bytes(old) {
                        Ok(with_rv(old, rev))
                    } else {
                        Err(())
                    }
                });
        }
        sample(&app, &known, managed);
    }
}

pub fn ensure_base_namespaces(store: &krab_store::MemStore) {
    let created = now_secs();
    for ns in BASE_NAMESPACES {
        let _ = store.put_checked(&format!("namespaces/{ns}"), |cur, rev| match cur {
            Some(_) => Err(()),
            None => Ok(objects::namespace(ns, rev, created, false)),
        });
    }
}

#[allow(clippy::too_many_arguments)]
fn emit_event<R: Runtime>(
    app: &App<R>,
    keys: &mut VecDeque<String>,
    ns: &str,
    pod: &str,
    uid: &str,
    reason: &str,
    msg: &str,
    warn: bool,
) {
    let now = now_secs();
    let rev_hint = app.store.rev() + 1;
    let (name, _) = objects::event(rev_hint, ns, pod, uid, reason, msg, warn, now);
    let key = format!("events/{ns}/{name}");
    app.store.put(&key, |rev| {
        objects::event(rev, ns, pod, uid, reason, msg, warn, now).1
    });
    keys.push_back(key);
    while keys.len() > MAX_EVENTS {
        if let Some(old) = keys.pop_front() {
            app.store.delete(&old, |_, o: &Bytes| o.clone());
        }
    }
}

fn sample<R: Runtime>(
    app: &App<R>,
    known: &HashMap<String, Known>,
    managed: Vec<(String, String)>,
) {
    let now = Instant::now();
    let mut m = app.metrics.lock().unwrap_or_else(PoisonError::into_inner);
    m.window_secs = RATE_WINDOW.as_secs();
    let targets: Vec<(String, String)> = known
        .values()
        .filter(|k| k.info.state == "running")
        .map(|k| (k.key.clone(), k.info.id.clone()))
        .chain(managed)
        .collect();
    m.pods
        .retain(|k, _| targets.iter().any(|(key, _)| key == k));
    for (key, id) in &targets {
        let Some(u) = container_usage(&app.cfg.cgroup_root, id) else {
            continue;
        };
        let s = m.pods.entry(key.clone()).or_default();
        s.mem_bytes = u.mem_bytes;
        match s.base {
            None => s.base = Some((now, u.cpu_usec)),
            Some((t0, c0)) if now - t0 >= RATE_WINDOW => {
                let dt = (now - t0).as_secs_f64();
                s.cpu_nano = Some(((u.cpu_usec.saturating_sub(c0)) as f64 * 1000.0 / dt) as u64);
                s.base = Some((now, u.cpu_usec));
            }
            _ => {}
        }
    }
    if let Some(ticks) = cpu_busy_ticks() {
        match m.node_base {
            None => m.node_base = Some((now, ticks)),
            Some((t0, c0)) if now - t0 >= RATE_WINDOW => {
                let dt = (now - t0).as_secs_f64();
                m.node_cpu_nano = Some((ticks.saturating_sub(c0) as f64 * 1e7 / dt) as u64);
                m.node_base = Some((now, ticks));
            }
            _ => {}
        }
    }
    let (total, avail) = krab_runtime::host::meminfo();
    m.node_mem_bytes = total.saturating_sub(avail) * 1024;
}
