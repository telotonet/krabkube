//! Holder process for a pod's shared PID namespace.
//!
//! A PID namespace, unlike a persisted netns file, only survives while some
//! process inside it runs. A pod that asks for `shareProcessNamespace`
//! therefore gets a small holder, the role the pause container plays upstream:
//! it is PID 1 of the shared namespace and every container of the pod joins it
//! through `{"type": "pid", "path": "/proc/<holder pid>/ns/pid"}`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub fn holder_name(key: &str) -> String {
    format!("krab-pid-{}", super::net::hash10(key))
}

pub fn holder_dir(root: &Path, key: &str) -> PathBuf {
    root.join("pidns").join(holder_name(key))
}

fn uid_file(dir: &Path) -> PathBuf {
    dir.join("uid")
}

fn recorded_uid(dir: &Path) -> io::Result<String> {
    match fs::read_to_string(uid_file(dir)) {
        Ok(uid) => Ok(uid.trim().to_string()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(e),
    }
}

fn lock(root: &Path) -> io::Result<fs::File> {
    let file = fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(root.join("pidns/.lock"))?;
    file.lock()?;
    Ok(file)
}

fn ns_path(pid: u32) -> PathBuf {
    PathBuf::from(format!("/proc/{pid}/ns/pid"))
}

/// The recorded holder pid, but only while a live `krab pause` process carries
/// it: pids get recycled, so the cmdline is checked like the shim identity is.
pub fn live_holder(dir: &Path) -> Option<u32> {
    let pidfile = dir.join("pid");
    let pid: u32 = fs::read_to_string(&pidfile).ok()?.trim().parse().ok()?;
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        None
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::ffi::OsStrExt;

        let cmdline = fs::read(format!("/proc/{pid}/cmdline")).ok()?;
        let mut argv = cmdline.split(|b| *b == 0);
        let comm = argv.next()?;
        let comm = comm.rsplit(|b| *b == b'/').next().unwrap_or(comm);
        (comm == b"krab"
            && argv.next() == Some(&b"pause"[..])
            && argv.next() == Some(pidfile.as_os_str().as_bytes()))
        .then_some(pid)
    }
}

/// The namespace path for the pod key, starting a holder when none is alive.
/// The uid is recorded so pod teardown cannot kill the holder of a pod that
/// was recreated under the same namespace/name in the meantime.
pub fn ensure(root: &Path, key: &str, uid: &str) -> io::Result<PathBuf> {
    if uid.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a shared PID namespace requires a pod UID",
        ));
    }
    fs::create_dir_all(root.join("pidns"))?;
    let _guard = lock(root)?;
    let dir = holder_dir(root, key);
    fs::create_dir_all(&dir)?;
    let owner = recorded_uid(&dir)?;
    if dir.join("retired").try_exists()? || (!owner.is_empty() && owner != uid) {
        return Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            format!("waiting for the previous shared PID namespace of pod {key} to be released"),
        ));
    }
    match live_holder(&dir) {
        Some(pid) if owner == uid => Ok(ns_path(pid)),
        Some(_) => Err(io::Error::other(format!(
            "the shared PID namespace of pod {key} has no recorded owner"
        ))),
        None => {
            let pidfile = dir.join("pid");
            let _ = fs::remove_file(&pidfile);
            if owner.is_empty() {
                super::write_atomic(&uid_file(&dir), uid.as_bytes())?;
            }
            let out = Command::new(std::env::current_exe()?)
                .arg("pause")
                .arg(&pidfile)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .output()?;
            if !out.status.success() {
                return Err(io::Error::other(format!(
                    "cannot start the shared PID namespace holder: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                )));
            }
            Ok(ns_path(live_holder(&dir).ok_or_else(|| {
                io::Error::other("the shared PID namespace holder exited right after start")
            })?))
        }
    }
}

fn kill_dir(dir: &Path) -> io::Result<()> {
    if let Some(pid) = live_holder(dir)
        && unsafe { libc::kill(pid as i32, libc::SIGKILL) } != 0
    {
        let e = io::Error::last_os_error();
        if e.raw_os_error() != Some(libc::ESRCH) {
            return Err(e);
        }
    }
    fs::remove_dir_all(dir)
}

/// Stop the holder of the pod key at pod teardown. A namespace whose pod
/// containers are still running survives the holder, so this belongs to pod
/// teardown, not to a single container's removal. A holder already recorded
/// under a different pod uid belongs to a newer incarnation: leave it alone.
pub fn release(root: &Path, key: &str, uid: &str, defer: bool) -> io::Result<()> {
    let dir = holder_dir(root, key);
    if uid.is_empty() || !dir.try_exists()? {
        return Ok(());
    }
    let _guard = lock(root)?;
    if recorded_uid(&dir)? != uid {
        return Ok(());
    }
    super::write_atomic(&dir.join("retired"), b"")?;
    if defer { Ok(()) } else { kill_dir(&dir) }
}

pub fn gc(
    root: &Path,
    assigned: Option<&BTreeMap<String, String>>,
    keep: impl FnOnce() -> BTreeSet<String>,
) -> io::Result<()> {
    if !root.join("pidns").try_exists()? {
        return Ok(());
    }
    let _guard = lock(root)?;
    let keep = keep();
    let assigned: BTreeSet<_> = assigned
        .into_iter()
        .flatten()
        .map(|(key, uid)| (holder_name(key), uid.as_str()))
        .collect();
    let mut result = Ok(());
    for entry in fs::read_dir(root.join("pidns"))? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if !entry.file_type()?.is_dir() || keep.contains(&name) {
            continue;
        }
        let dir = entry.path();
        if !dir.join("retired").try_exists()?
            && assigned.contains(&(name, recorded_uid(&dir)?.as_str()))
        {
            continue;
        }
        if let Err(e) = kill_dir(&dir) {
            result = Err(e);
        }
    }
    result
}

/// `krab pause <pidfile>`: become PID 1 of a fresh PID namespace and park there.
pub fn main(args: &[String]) -> i32 {
    let Some(pidfile) = args.first() else {
        eprintln!("usage: krab pause <pidfile>");
        return 2;
    };
    start(pidfile)
}

#[cfg(target_os = "linux")]
fn start(pidfile: &str) -> i32 {
    if unsafe { libc::unshare(libc::CLONE_NEWPID) } != 0 {
        eprintln!(
            "unshare(CLONE_NEWPID) failed: {}",
            io::Error::last_os_error()
        );
        return 1;
    }
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        eprintln!("fork failed: {}", io::Error::last_os_error());
        return 1;
    }
    if pid == 0 {
        detach_stdio();
        loop {
            unsafe { libc::pause() };
        }
    }
    let tmp = format!("{pidfile}.tmp");
    if let Err(e) = fs::write(&tmp, format!("{pid}\n")).and_then(|_| fs::rename(&tmp, pidfile)) {
        unsafe { libc::kill(pid as i32, libc::SIGKILL) };
        eprintln!("cannot record the holder pid: {e}");
        return 1;
    }
    0
}

#[cfg(not(target_os = "linux"))]
fn start(_pidfile: &str) -> i32 {
    eprintln!("a shared PID namespace holder requires linux");
    1
}

/// The holder outlives the process that forked it, so the log pipes inherited
/// from the agent must go back to their reader.
#[cfg(target_os = "linux")]
fn detach_stdio() {
    let null = unsafe { libc::open(c"/dev/null".as_ptr(), libc::O_RDWR) };
    if null < 0 {
        return;
    }
    for fd in 0..3 {
        unsafe { libc::dup2(null, fd) };
    }
    if null > 2 {
        unsafe { libc::close(null) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("krab-pause-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn holder_names_are_stable_and_scoped() {
        assert_eq!(holder_name("ns/a"), holder_name("ns/a"));
        assert_ne!(holder_name("ns/a"), holder_name("ns/b"));
        assert!(holder_name("ns/a").starts_with("krab-pid-"));
        assert!(holder_name(&"x".repeat(300)).starts_with("krab-pid-"));
    }

    #[test]
    fn only_a_live_krab_pause_pid_counts_as_holder() {
        let d = tmp("live");
        assert_eq!(live_holder(&d), None);
        fs::write(d.join("pid"), "not-a-pid\n").unwrap();
        assert_eq!(live_holder(&d), None);
        // Above the highest pid_max: never a live process.
        fs::write(d.join("pid"), "4294967295\n").unwrap();
        assert_eq!(live_holder(&d), None);
        // The test binary is alive but is not a `krab pause` process; on Linux
        // this is what blocks a recycled pid from pointing at a stranger.
        fs::write(d.join("pid"), format!("{}\n", std::process::id())).unwrap();
        assert_eq!(live_holder(&d), None);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn release_keeps_a_holder_recorded_for_a_newer_pod_uid() {
        let d = tmp("release");
        release(&d, "ns/a", "u-old", false).unwrap();
        assert!(!holder_dir(&d, "ns/a").exists());
        fs::create_dir_all(holder_dir(&d, "ns/b")).unwrap();
        fs::write(uid_file(&holder_dir(&d, "ns/b")), "u-new\n").unwrap();
        release(&d, "ns/b", "u-old", false).unwrap();
        assert!(
            holder_dir(&d, "ns/b").exists(),
            "a holder owned by a recreated pod must survive the old pod's teardown"
        );
        release(&d, "ns/b", "u-new", false).unwrap();
        assert!(!holder_dir(&d, "ns/b").exists());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn ensure_preserves_the_recorded_owner_until_release() {
        let d = tmp("owner");
        let dir = holder_dir(&d, "ns/a");
        fs::create_dir_all(&dir).unwrap();
        fs::write(uid_file(&dir), "u-old\n").unwrap();
        let error = ensure(&d, "ns/a", "u-new").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
        assert_eq!(recorded_uid(&dir).unwrap(), "u-old");
        let error = ensure(&d, "ns/a", "").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        release(&d, "ns/a", "u-old", true).unwrap();
        let error = ensure(&d, "ns/a", "u-old").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn orphan_holders_are_dropped_and_kept_ones_survive() {
        let d = tmp("gc");
        fs::create_dir_all(holder_dir(&d, "ns/keep")).unwrap();
        fs::create_dir_all(holder_dir(&d, "ns/gone")).unwrap();
        fs::write(holder_dir(&d, "ns/gone").join("pid"), "12345\n").unwrap();
        gc(&d, None, || BTreeSet::from([holder_name("ns/keep")])).unwrap();
        assert!(holder_dir(&d, "ns/keep").exists());
        assert!(!holder_dir(&d, "ns/gone").exists());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn reconciliation_keeps_holders_only_for_the_assigned_uid_without_containers() {
        let d = tmp("assigned");
        let active = holder_dir(&d, "ns/active");
        let stale = holder_dir(&d, "ns/stale");
        for dir in [&active, &stale] {
            fs::create_dir_all(dir).unwrap();
            fs::write(uid_file(dir), "old-uid\n").unwrap();
        }
        let assigned = BTreeMap::from([
            ("ns/active".into(), "old-uid".into()),
            ("ns/stale".into(), "new-uid".into()),
        ]);
        gc(&d, Some(&assigned), BTreeSet::new).unwrap();
        assert!(active.exists());
        assert!(!stale.exists());
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn pause_without_a_pidfile_is_a_usage_error() {
        assert_eq!(main(&[]), 2);
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn pause_refuses_non_linux_platforms() {
        assert_eq!(main(&["/tmp/krab-pause-pid".into()]), 1);
    }
}
