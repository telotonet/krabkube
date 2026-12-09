//! Holder process for a pod's shared PID namespace.
//!
//! A PID namespace, unlike a persisted netns file, only survives while some
//! process inside it runs. A pod that asks for `shareProcessNamespace`
//! therefore gets a small holder, the role the pause container plays upstream:
//! it is PID 1 of the shared namespace and every container of the pod joins it
//! through `{"type": "pid", "path": "/proc/<holder pid>/ns/pid"}`.

use std::collections::BTreeSet;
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

fn recorded_uid(dir: &Path) -> String {
    fs::read_to_string(uid_file(dir))
        .unwrap_or_default()
        .trim()
        .to_string()
}

fn ns_path(pid: u32) -> PathBuf {
    PathBuf::from(format!("/proc/{pid}/ns/pid"))
}

/// The recorded holder pid, but only while a live `krab pause` process carries
/// it: pids get recycled, so the cmdline is checked like the shim identity is.
pub fn live_holder(dir: &Path) -> Option<u32> {
    let pid: u32 = fs::read_to_string(dir.join("pid"))
        .ok()?
        .trim()
        .parse()
        .ok()?;
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        None
    }
    #[cfg(target_os = "linux")]
    {
        let cmdline = fs::read(format!("/proc/{pid}/cmdline")).ok()?;
        let mut argv = cmdline.split(|b| *b == 0);
        let comm = argv.next()?;
        let comm = comm.rsplit(|b| *b == b'/').next().unwrap_or(comm);
        (comm == b"krab" && argv.next() == Some(&b"pause"[..])).then_some(pid)
    }
}

/// The namespace path for the pod key, starting a holder when none is alive.
/// The uid is recorded so pod teardown cannot kill the holder of a pod that
/// was recreated under the same namespace/name in the meantime.
pub fn ensure(root: &Path, key: &str, uid: &str) -> io::Result<PathBuf> {
    let dir = holder_dir(root, key);
    fs::create_dir_all(&dir)?;
    let _guard = super::net::lock_dir(&dir)?;
    let ns = match live_holder(&dir) {
        Some(pid) => ns_path(pid),
        None => {
            let pidfile = dir.join("pid");
            let _ = fs::remove_file(&pidfile);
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
            ns_path(live_holder(&dir).ok_or_else(|| {
                io::Error::other("the shared PID namespace holder exited right after start")
            })?)
        }
    };
    if !uid.is_empty() && recorded_uid(&dir) != uid {
        fs::write(uid_file(&dir), format!("{uid}\n"))?;
    }
    Ok(ns)
}

fn kill_dir(dir: &Path) {
    if let Some(pid) = live_holder(dir) {
        unsafe { libc::kill(pid as i32, libc::SIGKILL) };
    }
    let _ = fs::remove_dir_all(dir);
}

/// Stop the holder of the pod key at pod teardown. A namespace whose pod
/// containers are still running survives the holder, so this belongs to pod
/// teardown, not to a single container's removal. A holder already recorded
/// under a different pod uid belongs to a newer incarnation: leave it alone.
pub fn release(root: &Path, key: &str, uid: &str) {
    let dir = holder_dir(root, key);
    if !dir.exists() {
        return;
    }
    let recorded = recorded_uid(&dir);
    if !recorded.is_empty() && !uid.is_empty() && recorded != uid {
        return;
    }
    kill_dir(&dir);
}

/// Drop holders no live container references any more: the pod they served is
/// gone or the agent was killed before its teardown could run. `keep` holds
/// the holder names collected from the metas adopted at start.
pub fn gc_orphans(root: &Path, keep: &BTreeSet<String>) {
    let Ok(entries) = fs::read_dir(root.join("pidns")) else {
        return;
    };
    for e in entries.flatten() {
        if keep.contains(&e.file_name().to_string_lossy().into_owned()) {
            continue;
        }
        kill_dir(&e.path());
    }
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
        release(&d, "ns/a", "u-old");
        assert!(!holder_dir(&d, "ns/a").exists());
        fs::create_dir_all(holder_dir(&d, "ns/b")).unwrap();
        fs::write(uid_file(&holder_dir(&d, "ns/b")), "u-new\n").unwrap();
        release(&d, "ns/b", "u-old");
        assert!(
            holder_dir(&d, "ns/b").exists(),
            "a holder owned by a recreated pod must survive the old pod's teardown"
        );
        release(&d, "ns/b", "u-new");
        assert!(!holder_dir(&d, "ns/b").exists());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn orphan_holders_are_dropped_and_kept_ones_survive() {
        let d = tmp("gc");
        fs::create_dir_all(holder_dir(&d, "ns/keep")).unwrap();
        fs::create_dir_all(holder_dir(&d, "ns/gone")).unwrap();
        fs::write(holder_dir(&d, "ns/gone").join("pid"), "12345\n").unwrap();
        gc_orphans(&d, &[holder_name("ns/keep")].into_iter().collect());
        assert!(holder_dir(&d, "ns/keep").exists());
        assert!(!holder_dir(&d, "ns/gone").exists());
        let _ = fs::remove_dir_all(&d);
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
