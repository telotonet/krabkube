#![cfg(all(target_os = "linux", feature = "logind"))]

use krab_agent::logind;
use std::io::{BufRead, BufReader};
use std::os::fd::OwnedFd;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use zbus::object_server::SignalEmitter;
use zbus::{Connection, interface};

struct Login {
    inhibits: Arc<AtomicUsize>,
    max_usec: u64,
    preparing: bool,
}

#[interface(name = "org.freedesktop.login1.Manager")]
impl Login {
    async fn inhibit(
        &self,
        what: &str,
        _who: &str,
        _why: &str,
        mode: &str,
    ) -> zbus::Result<zbus::OwnedFd> {
        assert_eq!((what, mode), ("shutdown", "delay"));
        self.inhibits.fetch_add(1, Ordering::SeqCst);
        let file = tempfile::tempfile().map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
        Ok(zbus::OwnedFd::from(OwnedFd::from(file)))
    }

    #[zbus(property)]
    async fn preparing_for_shutdown(&self) -> zbus::Result<bool> {
        Ok(self.preparing)
    }

    #[zbus(property = "InhibitDelayMaxUSec")]
    async fn inhibit_delay_max_usec(&self) -> zbus::Result<u64> {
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
        .next_line()
        .expect("bus address line")
        .expect("valid bus address");
    (child, addr)
}

async fn serve_fake(addr: &str, login: Login) -> Connection {
    zbus::connection::Builder::address(addr)
        .unwrap()
        .name("org.freedesktop.login1")
        .unwrap()
        .serve_at("/org/freedesktop/login1", login)
        .unwrap()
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
            preparing: false,
        },
    )
    .await;
    let state = logind::start(Duration::from_secs(30), Some(&addr))
        .await
        .expect("start must acquire the inhibitor");
    assert_eq!(inhibits.load(Ordering::SeqCst), 1);
    assert!(!state.is_pending());

    emit(svc.connection(), true).await;
    wait_until("shutdown trigger", &mut || state.is_pending()).await;

    emit(svc.connection(), false).await;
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
            preparing: true,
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
