use super::logfile::{self, LogWriter};
use serde::{Deserialize, Serialize};
use std::ffi::OsString;
use std::fs;
use std::io::{self, Read};
use std::os::fd::{AsFd, AsRawFd, RawFd};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Args {
    pub youki: PathBuf,
    pub root: PathBuf,
    pub bundle: PathBuf,
    pub dir: PathBuf,
    pub log: PathBuf,
    pub log_max: u64,
    pub id: String,
    pub stdin: bool,
    pub tty: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Exit {
    pub code: i64,
    pub finished_at: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cleanup_pending: bool,
}

impl Exit {
    pub fn new(code: i64, cleanup_pending: bool) -> Self {
        Self {
            code,
            finished_at: logfile::now_ts(),
            cleanup_pending,
        }
    }
}

impl Args {
    pub fn to_args(&self) -> Vec<OsString> {
        let mut v: Vec<OsString> = Vec::new();
        for (k, p) in [
            ("--youki", &self.youki),
            ("--root", &self.root),
            ("--bundle", &self.bundle),
            ("--dir", &self.dir),
            ("--log", &self.log),
        ] {
            v.push(k.into());
            v.push(p.into());
        }
        v.extend(["--log-max".into(), self.log_max.to_string().into()]);
        v.extend(["--id".into(), self.id.clone().into()]);
        if self.stdin {
            v.push("--stdin".into());
        }
        if self.tty {
            v.push("--tty".into());
        }
        v
    }

    pub fn parse(a: &[String]) -> Option<Self> {
        let mut out = Args::default();
        let mut it = a.iter();
        while let Some(k) = it.next() {
            match k.as_str() {
                "--stdin" => out.stdin = true,
                "--tty" => out.tty = true,
                _ => {
                    let v = it.next()?;
                    match k.as_str() {
                        "--youki" => out.youki = v.into(),
                        "--root" => out.root = v.into(),
                        "--bundle" => out.bundle = v.into(),
                        "--dir" => out.dir = v.into(),
                        "--log" => out.log = v.into(),
                        "--log-max" => out.log_max = v.parse().ok()?,
                        "--id" => out.id = v.clone(),
                        _ => return None,
                    }
                }
            }
        }
        (!out.id.is_empty() && out.dir.is_absolute()).then_some(out)
    }
}

pub fn proc_starttime(pid: i32) -> Option<u64> {
    let s = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    s.rsplit_once(')')?
        .1
        .split_whitespace()
        .nth(19)?
        .parse()
        .ok()
}

pub fn read_shim_pid(dir: &Path) -> Option<(i32, u64)> {
    let s = fs::read_to_string(dir.join("shim.pid")).ok()?;
    let mut it = s.split_whitespace();
    let pid = it.next()?.parse().ok().filter(|p: &i32| *p > 0)?;
    Some((pid, it.next()?.parse().ok()?))
}

pub fn read_exit(dir: &Path) -> Option<Exit> {
    serde_json::from_slice(&fs::read(dir.join("exit")).ok()?).ok()
}

fn write_exit(dir: &Path, exit: &Exit) -> io::Result<()> {
    let data = serde_json::to_vec(exit).map_err(io::Error::other)?;
    if exit.cleanup_pending {
        return super::write_atomic(&dir.join("exit"), &data);
    }
    let tmp = dir.join("exit.tmp");
    fs::write(&tmp, data)?;
    fs::rename(&tmp, dir.join("exit"))
}

fn decode(st: libc::c_int) -> i64 {
    if libc::WIFEXITED(st) {
        libc::WEXITSTATUS(st) as i64
    } else if libc::WIFSIGNALED(st) {
        128 + libc::WTERMSIG(st) as i64
    } else {
        -1
    }
}

fn status_code(st: std::process::ExitStatus) -> i64 {
    use std::os::unix::process::ExitStatusExt;
    match (st.code(), st.signal()) {
        (Some(c), _) => c as i64,
        (None, Some(s)) => 128 + s as i64,
        _ => -1,
    }
}

fn pump(log: &mut LogWriter, mut r: [Option<io::PipeReader>; 2], mut done: impl FnMut() -> bool) {
    let mut buf = vec![0u8; 8192];
    let mut until: Option<Instant> = None;
    while r.iter().any(Option::is_some) {
        if until.is_none() && done() {
            until = Some(Instant::now() + Duration::from_secs(2));
        }
        if until.is_some_and(|t| Instant::now() >= t) {
            break;
        }
        let mut p: Vec<libc::pollfd> = r
            .iter()
            .flatten()
            .map(|f| libc::pollfd {
                fd: f.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            })
            .collect();
        let n = unsafe { libc::poll(p.as_mut_ptr(), p.len() as libc::nfds_t, 500) };
        if n < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        let mut k = 0;
        for (i, slot) in r.iter_mut().enumerate() {
            let Some(f) = slot else { continue };
            let re = p[k].revents;
            k += 1;
            if re == 0 {
                continue;
            }
            match f.read(&mut buf) {
                Ok(0) => *slot = None,
                Ok(n) => {
                    let _ = log.write(i, &buf[..n]);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => *slot = None,
            }
        }
    }
    let _ = log.flush_partial();
}

fn reap(pid: i32, code: &mut Option<i64>) {
    let mut st = 0;
    if code.is_none() && unsafe { libc::waitpid(pid, &mut st, libc::WNOHANG) } == pid {
        *code = Some(decode(st));
    }
}

pub(super) const OCI_LOCK: &str = "oci.lock";

fn guarded_oci(a: &Args, operation: &str) -> io::Result<Command> {
    let guard = fs::File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .open(a.dir.join(OCI_LOCK))?;
    guard.lock()?;
    let mut command = Command::new("/proc/self/exe");
    command
        .args(["shim", "--wait-oci", &guard.as_raw_fd().to_string()])
        .arg(&a.youki)
        .arg("--root")
        .arg(&a.root)
        .arg(operation);
    unsafe {
        command.pre_exec(move || {
            if libc::fcntl(guard.as_raw_fd(), libc::F_SETFD, 0) == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    Ok(command)
}

fn wait_oci(args: &[String]) -> i32 {
    let [fd, youki, args @ ..] = args else {
        return 2;
    };
    let Ok(fd) = fd.parse::<RawFd>() else {
        return 2;
    };
    if fd < 3 || unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } == -1 {
        return 2;
    }
    Command::new(youki)
        .args(args)
        .status()
        .map_or(1, |status| status_code(status) as i32)
}

fn run(a: &Args, youki: impl Fn(&str) -> io::Result<Command>) -> io::Result<Exit> {
    let mut log = LogWriter::open(&a.log, a.log_max)?;
    let (or, ow) = io::pipe()?;
    let (er, ew) = io::pipe()?;
    let (stdin, _hold) = if a.stdin {
        let (r, w) = io::pipe()?;
        (Stdio::from(r), Some(w))
    } else {
        (Stdio::null(), None)
    };
    let pidfile = a.dir.join("pid");
    if a.tty {
        let mut child = youki("run")?
            .arg("--bundle")
            .arg(&a.bundle)
            .arg("--pid-file")
            .arg(&pidfile)
            .arg(&a.id)
            .stdin(stdin)
            .stdout(ow)
            .stderr(ew)
            .spawn()?;
        pump(&mut log, [Some(or), Some(er)], || {
            matches!(child.try_wait(), Ok(Some(_)))
        });
        let status = child.wait()?;
        let cleanup_pending = !status.success() && !pidfile.try_exists()?;
        return Ok(Exit::new(status_code(status), cleanup_pending));
    }
    let init_pidfile = a.dir.join("init.pid");
    let st = youki("create")?
        .arg("--bundle")
        .arg(&a.bundle)
        .arg("--pid-file")
        .arg(&init_pidfile)
        .arg(&a.id)
        .stdin(stdin)
        .stdout(ow)
        .stderr(ew)
        .status()?;
    let pid = fs::read_to_string(&init_pidfile)
        .ok()
        .and_then(|s| s.trim().parse::<i32>().ok())
        .filter(|p| *p > 0);
    let started = st.success()
        && pid.is_some()
        && youki("start")
            .and_then(|mut command| {
                command
                    .arg(&a.id)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
            })
            .is_ok_and(|s| s.success())
        && fs::rename(init_pidfile, pidfile).is_ok();
    let Some(pid) = pid.filter(|_| started) else {
        let removed = youki("delete")
            .and_then(|mut command| {
                command
                    .args(["--force", &a.id])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
            })
            .is_ok_and(|s| s.success());
        pump(&mut log, [Some(or), Some(er)], || true);
        return Ok(Exit::new(
            if st.success() { 1 } else { status_code(st) },
            !removed,
        ));
    };
    let mut code = None;
    pump(&mut log, [Some(or), Some(er)], || {
        reap(pid, &mut code);
        code.is_some()
    });
    if code.is_none() {
        let mut s = 0;
        if unsafe { libc::waitpid(pid, &mut s, 0) } == pid {
            code = Some(decode(s));
        }
    }
    Ok(Exit::new(code.unwrap_or(-1), false))
}

#[cfg(target_os = "linux")]
fn set_subreaper() {
    unsafe {
        libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0);
    }
}

#[cfg(not(target_os = "linux"))]
fn set_subreaper() {}

pub fn main(args: &[String]) -> i32 {
    if let Some((flag, rest)) = args.split_first()
        && flag == "--wait-oci"
    {
        return wait_oci(rest);
    }
    let (args, launch_guard) = match args.split_last() {
        Some((flag, rest)) if flag == "--launch-guard" => (rest, true),
        _ => (args, false),
    };
    let Some(a) = Args::parse(args) else {
        eprintln!(
            "usage: krab shim --youki P --root P --bundle P --dir P --log P --log-max N --id ID [--stdin] [--tty] [--launch-guard]"
        );
        return 2;
    };
    match unsafe { libc::fork() } {
        -1 => return 1,
        0 => {}
        _ => return 0,
    }
    unsafe {
        libc::setsid();
    }
    set_subreaper();
    let me = std::process::id() as i32;
    let Some(start) = proc_starttime(me) else {
        return 1;
    };
    if fs::write(a.dir.join("shim.pid"), format!("{me} {start}")).is_err() {
        return 1;
    }
    if launch_guard
        && io::stdin()
            .as_fd()
            .try_clone_to_owned()
            .and_then(|fd| fs::File::from(fd).unlock())
            .is_err()
    {
        return 1;
    }
    let exit =
        run(&a, |operation| guarded_oci(&a, operation)).unwrap_or_else(|_| Exit::new(-1, true));
    if write_exit(&a.dir, &exit).is_err() {
        return 1;
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn args_roundtrip() {
        let a = Args {
            youki: "/usr/bin/youki".into(),
            root: "/r/youki".into(),
            bundle: "/r/c/x/bundle".into(),
            dir: "/r/c/x".into(),
            log: "/r/logs/x.log".into(),
            log_max: 4096,
            id: "krab_default_p_c".into(),
            stdin: true,
            tty: false,
        };
        let s: Vec<String> = a
            .to_args()
            .into_iter()
            .map(|x| x.into_string().unwrap())
            .collect();
        assert_eq!(Args::parse(&s), Some(a));
        assert_eq!(Args::parse(&["--id".into()]), None);
        assert_eq!(Args::parse(&["--bogus".into(), "x".into()]), None);
        assert_eq!(
            Args::parse(&["--id".into(), "x".into(), "--dir".into(), "rel".into()]),
            None
        );
    }

    #[test]
    fn failed_oci_start_keeps_the_pid_private_and_reports_failed_cleanup() {
        let d = std::env::temp_dir().join(format!("krab-shim-fail-{}", std::process::id()));
        fs::create_dir(&d).unwrap();
        let fake =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/youki-start-failure.sh");
        let args = Args {
            youki: fake,
            root: d.clone(),
            dir: d.clone(),
            log: d.join("container.log"),
            log_max: 4096,
            id: "krab_default_p_c".into(),
            ..Default::default()
        };
        let command = |operation: &str| {
            let mut command = Command::new(&args.youki);
            command.arg("--root").arg(&args.root).arg(operation);
            Ok(command)
        };
        let exit = run(&args, command).unwrap();
        assert_eq!(exit.code, 1);
        assert!(exit.cleanup_pending);
        assert!(d.join("start-failed").exists());
        assert!(!d.join("pid").exists());
        write_exit(&d, &exit).unwrap();
        assert_eq!(read_exit(&d), Some(exit));

        fs::write(d.join("allow-delete"), "").unwrap();
        let exit = run(&args, command).unwrap();
        assert_eq!(exit.code, 1);
        assert!(!exit.cleanup_pending);
        fs::remove_dir_all(d).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn shim_runs_container_writes_logs_and_exit_code() {
        use std::os::unix::fs::PermissionsExt;
        let d = std::env::temp_dir().join(format!("krab-shim-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        let fake = d.join("youki");
        fs::write(
            &fake,
            "#!/bin/sh\nshift 2\ncase \"$1\" in\ncreate) sh -c 'read x < \"$0\"; echo hello; echo oops >&2; exit 7' \"$5.go\" & echo $! > \"$5\" ;;\nstart) echo > \"$2.go\" ;;\nesac\n",
        )
        .unwrap();
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
        set_subreaper();
        let a = Args {
            youki: fake,
            root: d.join("root"),
            bundle: d.join("bundle"),
            dir: d.clone(),
            log: d.join("c.log"),
            log_max: 1 << 20,
            id: d.join("init.pid").to_string_lossy().into_owned(),
            stdin: false,
            tty: false,
        };
        std::process::Command::new("mkfifo")
            .arg(d.join("init.pid.go"))
            .status()
            .unwrap();
        let exit = run(&a, |operation| {
            let mut command = Command::new(&a.youki);
            command.arg("--root").arg(&a.root).arg(operation);
            Ok(command)
        })
        .unwrap();
        assert_eq!(exit.code, 7);
        assert!(!exit.cleanup_pending);
        assert!(d.join("pid").exists());
        let log = fs::read_to_string(d.join("c.log")).unwrap();
        assert!(log.contains(" stdout F hello\n"), "{log}");
        assert!(log.contains(" stderr F oops\n"), "{log}");
        write_exit(&d, &exit).unwrap();
        assert_eq!(read_exit(&d), Some(exit));
        fs::remove_dir_all(&d).unwrap();
    }
}
