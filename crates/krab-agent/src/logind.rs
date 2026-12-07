use futures_util::stream::StreamExt;
use krab_controllers::kubelet::ShutdownState;
use std::os::fd::AsRawFd;
use std::sync::Arc;
use std::time::Duration;

const PUBLISH_MARGIN: Duration = Duration::from_secs(3);
const RETRY: Duration = Duration::from_secs(1);

#[zbus::proxy(
    interface = "org.freedesktop.login1.Manager",
    default_service = "org.freedesktop.login1",
    default_path = "/org/freedesktop/login1"
)]
trait Manager {
    fn inhibit(&self, what: &str, who: &str, why: &str, mode: &str) -> zbus::Result<zbus::OwnedFd>;

    #[zbus(property)]
    fn preparing_for_shutdown(&self) -> zbus::Result<bool>;

    #[zbus(name = "InhibitDelayMaxUSec")]
    #[zbus(property)]
    fn inhibit_delay_max_usec(&self) -> zbus::Result<u64>;

    #[zbus(signal)]
    fn prepare_for_shutdown(&self, start: bool) -> zbus::Result<()>;
}

async fn connect(bus: Option<&str>) -> Result<zbus::Connection, String> {
    match bus {
        Some(addr) => zbus::connection::Builder::address(addr)
            .build()
            .await
            .map_err(|e| format!("connect logind bus: {e}")),
        None => zbus::Connection::system()
            .await
            .map_err(|e| format!("connect to the logind system bus: {e}")),
    }
}

async fn open_manager(conn: &zbus::Connection) -> Result<ManagerProxy<'static>, String> {
    ManagerProxy::builder(conn)
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await
        .map_err(|e| format!("connect to logind: {e}"))
}

fn mark_cloexec(fd: &zbus::OwnedFd) -> Result<(), String> {
    let raw = fd.as_raw_fd();
    let flags = unsafe { libc::fcntl(raw, libc::F_GETFD) };
    if flags < 0 {
        return Err(format!(
            "logind inhibitor fd: {}",
            std::io::Error::last_os_error()
        ));
    }
    if flags & libc::FD_CLOEXEC != 0 {
        return Ok(());
    }
    if unsafe { libc::fcntl(raw, libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0 {
        return Err(format!(
            "logind inhibitor fd: {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(())
}

async fn acquire(manager: &ManagerProxy<'_>) -> Result<zbus::OwnedFd, String> {
    let fd = manager
        .inhibit(
            "shutdown",
            "krab agent",
            "stopping Pods on a planned node shutdown",
            "delay",
        )
        .await
        .map_err(|e| format!("logind Inhibit: {e}"))?;
    mark_cloexec(&fd)?;
    Ok(fd)
}

async fn monitor(
    state: Arc<ShutdownState>,
    bus: Option<String>,
    mut manager: ManagerProxy<'static>,
    mut inhibitor: Option<zbus::OwnedFd>,
    ready: tokio::sync::oneshot::Sender<Result<(), String>>,
) {
    let mut ready = Some(ready);
    loop {
        match manager.receive_prepare_for_shutdown().await {
            Err(e) => {
                if let Some(tx) = ready.take() {
                    let _ = tx.send(Err(format!("logind signals: {e}")));
                }
                eprintln!("krab-agent: logind signals: {e}");
                inhibitor = None;
            }
            Ok(mut signals) => {
                if let Some(tx) = ready.take() {
                    let _ = tx.send(Ok(()));
                }
                match manager.preparing_for_shutdown().await {
                    Ok(true) => {
                        eprintln!(
                            "krab-agent: logind started preparing while subscribing, stopping Pods"
                        );
                        state.trigger();
                    }
                    Ok(false) => {}
                    Err(e) => eprintln!("krab-agent: logind preparing state: {e}"),
                }
                loop {
                    match signals.next().await {
                        None => {
                            eprintln!("krab-agent: logind signal stream ended");
                            inhibitor = None;
                            break;
                        }
                        Some(signal) => match signal.args() {
                            Err(e) => {
                                eprintln!("krab-agent: unreadable PrepareForShutdown signal: {e}")
                            }
                            Ok(args) => {
                                if args.start {
                                    eprintln!(
                                        "krab-agent: logind is preparing for shutdown, stopping Pods"
                                    );
                                    state.trigger();
                                } else {
                                    eprintln!(
                                        "krab-agent: shutdown was cancelled, reacquiring the inhibitor"
                                    );
                                    drop(inhibitor.take());
                                    match acquire(&manager).await {
                                        Ok(fd) => inhibitor = Some(fd),
                                        Err(e) => {
                                            eprintln!("krab-agent: {e}");
                                            break;
                                        }
                                    }
                                    state.cancel();
                                }
                            }
                        },
                    }
                }
            }
        }
        tokio::time::sleep(RETRY).await;
        loop {
            let reconnected = async {
                let conn = connect(bus.as_deref()).await?;
                open_manager(&conn).await
            }
            .await;
            manager = match reconnected {
                Ok(manager) => manager,
                Err(e) => {
                    eprintln!("krab-agent: logind reconnect: {e}");
                    tokio::time::sleep(RETRY).await;
                    continue;
                }
            };
            if inhibitor.is_none() {
                match acquire(&manager).await {
                    Ok(fd) => inhibitor = Some(fd),
                    Err(e) => {
                        eprintln!("krab-agent: logind reconnect: {e}");
                        tokio::time::sleep(RETRY).await;
                        continue;
                    }
                }
            }
            match manager.preparing_for_shutdown().await {
                Ok(true) => {
                    eprintln!("krab-agent: logind is already preparing for shutdown");
                    state.trigger();
                }
                Ok(false) => {}
                Err(e) => {
                    eprintln!("krab-agent: logind preparing state: {e}");
                    inhibitor = None;
                    tokio::time::sleep(RETRY).await;
                    continue;
                }
            }
            break;
        }
    }
}

pub async fn start(budget: Duration, bus: Option<&str>) -> Result<Arc<ShutdownState>, String> {
    if budget.is_zero() {
        return Err("--shutdown-grace must be a positive number of seconds".into());
    }
    let conn = connect(bus).await?;
    let manager = open_manager(&conn).await?;
    let max = Duration::from_micros(
        manager
            .inhibit_delay_max_usec()
            .await
            .map_err(|e| format!("logind InhibitDelayMaxUSec: {e}"))?,
    );
    if max <= PUBLISH_MARGIN {
        return Err(format!(
            "logind InhibitDelayMaxUSec is {max:?}, it must leave {}s to publish Pod status",
            PUBLISH_MARGIN.as_secs()
        ));
    }
    let budget = if budget + PUBLISH_MARGIN > max {
        let capped = max - PUBLISH_MARGIN;
        eprintln!(
            "krab-agent: shutdown budget {budget:?} exceeds the logind delay {max:?}, using {capped:?}"
        );
        capped
    } else {
        budget
    };
    let state = Arc::new(ShutdownState::new(budget));
    match manager.preparing_for_shutdown().await {
        Ok(true) => {
            eprintln!(
                "krab-agent: logind is already preparing for shutdown, keeping Pod admission closed"
            );
            state.trigger();
        }
        Ok(false) => {}
        Err(e) => return Err(format!("logind preparing state: {e}")),
    }
    let inhibitor = acquire(&manager).await?;
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
    tokio::spawn(monitor(
        state.clone(),
        bus.map(str::to_string),
        manager,
        Some(inhibitor),
        ready_tx,
    ));
    ready_rx
        .await
        .map_err(|_| "the logind monitor stopped".to_string())??;
    Ok(state)
}
