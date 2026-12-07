#![cfg(all(target_os = "linux", feature = "logind"))]

use krab_agent::logind;
use std::io::{BufRead, BufReader};
use std::os::fd::OwnedFd;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;
use zbus::object_server::SignalEmitter;
use zbus::{Connection, interface};

struct Login {
    inhibits: Arc<AtomicUsize>,
    max_usec: u64,
    preparing: Arc<AtomicBool>,
    preparing_reads: Arc<AtomicUsize>,
    conn: Arc<OnceLock<Connection>>,
}

#[interface(name = "org.freedesktop.login1.Manager")]
impl Login {
    async fn inhibit(
        &self,
        what: &str,
        _who: &str,
        _why: &str,
        mode: &str,
    ) -> zbus::fdo::Result<zbus::OwnedFd> {
        assert_eq!((what, mode), ("shutdown", "delay"));
        self.inhibits.fetch_add(1, Ordering::SeqCst);
        let file = tempfile::tempfile().map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
        Ok(zbus::OwnedFd::from(OwnedFd::from(file)))
    }

    #[zbus(property)]
    async fn preparing_for_shutdown(&self) -> zbus::fdo::Result<bool> {
        let Some(conn) = self.conn.get() else {
            return Ok(self.preparing.load(Ordering::SeqCst));
        };
        if self.preparing_reads.fetch_add(1, Ordering::SeqCst) == 0 {
            self.preparing.store(true, Ordering::SeqCst);
            emit(conn, true).await;
            return Ok(false);
        }
        Ok(self.preparing.load(Ordering::SeqCst))
    }

    #[zbus(name = "InhibitDelayMaxUSec")]
    #[zbus(property)]
    async fn inhibit_delay_max_usec(&self) -> zbus::fdo::Result<u64> {
        Ok(self.max_usec)
    }
}

fn spawn_bus() -> (Child, String) {
    let mut child = Command::new("dbus-daemon")
        .args(["--session", "--print-address=1", "--nofork"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("dbus-daemon must run the logind fixture bus");
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let addr = lines
        .next()
        .expect("bus address line")
        .expect("valid bus address");
    (child, addr)
}

async fn serve_fake(addr: &str, login: Login) -> Connection {
    zbus::connection::Builder::address(addr)
        .name("org.freedesktop.login1")
        .serve_at("/org/freedesktop/login1", login)
        .build()
        .await
        .unwrap()
}

async fn emit(conn: &Connection, start: bool) {
    let emitter = SignalEmitter::new(conn, "/org/freedesktop/login1").unwrap();
    emitter
        .emit(
            "org.freedesktop.login1.Manager",
            "PrepareForShutdown",
            &start,
        )
        .await
        .unwrap();
}

async fn wait_until(what: &str, cond: &mut dyn FnMut() -> bool) {
    for _ in 0..250 {
        if cond() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("timeout waiting for {what}");
}

#[tokio::test]
async fn inhibitor_follows_prepare_for_shutdown() {
    let (_bus, addr) = spawn_bus();
    let inhibits = Arc::new(AtomicUsize::new(0));
    let svc = serve_fake(
        &addr,
        Login {
            inhibits: inhibits.clone(),
            max_usec: 60_000_000,
            preparing: Arc::new(AtomicBool::new(false)),
            preparing_reads: Arc::new(AtomicUsize::new(0)),
            conn: Arc::new(OnceLock::new()),
        },
    )
    .await;
    let state = logind::start(Duration::from_secs(30), Some(&addr))
        .await
        .expect("start must acquire the inhibitor");
    assert_eq!(inhibits.load(Ordering::SeqCst), 1);
    assert!(!state.is_pending());

    emit(&svc, true).await;
    wait_until("shutdown trigger", &mut || state.is_pending()).await;

    emit(&svc, false).await;
    wait_until("cancel with a reacquired inhibitor", &mut || {
        !state.is_pending() && inhibits.load(Ordering::SeqCst) == 2
    })
    .await;
}

#[tokio::test]
async fn starting_during_shutdown_clamps_the_budget() {
    let (_bus, addr) = spawn_bus();
    let inhibits = Arc::new(AtomicUsize::new(0));
    let _svc = serve_fake(
        &addr,
        Login {
            inhibits: inhibits.clone(),
            max_usec: 10_000_000,
            preparing: Arc::new(AtomicBool::new(true)),
            preparing_reads: Arc::new(AtomicUsize::new(0)),
            conn: Arc::new(OnceLock::new()),
        },
    )
    .await;
    let state = logind::start(Duration::from_secs(30), Some(&addr))
        .await
        .expect("start must keep admission closed while logind prepares shutdown");
    assert_eq!(inhibits.load(Ordering::SeqCst), 1);
    assert!(state.is_pending());
    let remaining = state.remaining().expect("deadline must be set");
    assert!(
        remaining < Duration::from_secs(8),
        "budget {remaining:?} must be clamped below the 10s logind delay"
    );
}

#[tokio::test]
async fn shutdown_started_between_the_property_read_and_the_subscription_is_caught() {
    let (_bus, addr) = spawn_bus();
    let inhibits = Arc::new(AtomicUsize::new(0));
    let conn_cell = Arc::new(OnceLock::new());
    let svc = serve_fake(
        &addr,
        Login {
            inhibits: inhibits.clone(),
            max_usec: 60_000_000,
            preparing: Arc::new(AtomicBool::new(false)),
            preparing_reads: Arc::new(AtomicUsize::new(0)),
            conn: conn_cell.clone(),
        },
    )
    .await;
    let _ = conn_cell.set(svc);
    let state = logind::start(Duration::from_secs(30), Some(&addr))
        .await
        .expect("start must acquire the inhibitor");
    assert_eq!(inhibits.load(Ordering::SeqCst), 1);
    wait_until("the property re-read after subscribing", &mut || {
        state.is_pending()
    })
    .await;
}
