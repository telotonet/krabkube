use super::logfile::{self, LogWriter};
use serde::{Deserialize, Serialize};
use std::ffi::OsString;
use std::fs;
use std::io::{self, Read};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, RawFd};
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
    proc_identity(pid).ok().map(|(_, start)| start)
}

fn proc_identity(pid: i32) -> io::Result<(bool, u64)> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat"))?;
    let (_, fields) = stat.rsplit_once(')').ok_or_else(invalid_pid_record)?;
    let mut fields = fields.split_whitespace();
    let state = fields.next().ok_or_else(invalid_pid_record)?;
    let start = fields
        .nth(18)
        .and_then(|s| s.parse().ok())
        .ok_or_else(invalid_pid_record)?;
    Ok((!matches!(state, "Z" | "X"), start))
}

fn invalid_pid_record() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid process identity")
}

fn parse_pid_record(s: &str) -> Option<(i32, u64)> {
    let mut it = s.split_whitespace();
    let pid = it.next()?.parse().ok().filter(|p: &i32| *p > 0)?;
    Some((pid, it.next()?.parse().ok()?))
}

pub fn read_shim_pid(dir: &Path) -> Option<(i32, u64)> {
    parse_pid_record(&fs::read_to_string(dir.join("shim.pid")).ok()?)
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
const OCI_PID: &str = "oci.pid";

pub(super) fn oci_active_error() -> io::Error {
    io::Error::new(
        io::ErrorKind::WouldBlock,
        "waiting for an OCI command to finish",
    )
}

pub(super) fn active_oci(dir: &Path) -> io::Result<Option<String>> {
    let record = match fs::read_to_string(dir.join(OCI_PID)) {
        Ok(record) => record,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let (pid, start) = parse_pid_record(&record).ok_or_else(invalid_pid_record)?;
    let operation = record
        .split_whitespace()
        .nth(2)
        .ok_or_else(invalid_pid_record)?;
    match proc_identity(pid) {
        Ok((true, current)) if current == start => Ok(Some(operation.to_owned())),
        Ok(_) => Ok(None),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

pub(super) fn open_oci_lock(dir: &Path) -> io::Result<fs::File> {
    fs::File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join(OCI_LOCK))
}

fn guarded_oci(a: &Args, operation: &str) -> io::Result<Command> {
    let guard = open_oci_lock(&a.dir)?;
    guard.lock()?;
    if active_oci(&a.dir)?.is_some() {
        return Err(oci_active_error());
    }
    oci_command(
        Path::new("/proc/self/exe"),
        guard,
        &a.dir,
        &a.youki,
        &a.root,
        &[operation],
    )
}

pub(super) fn oci_command(
    executable: &Path,
    guard: fs::File,
    dir: &Path,
    youki: &Path,
    root: &Path,
    args: &[&str],
) -> io::Result<Command> {
    let fd = guard.as_raw_fd().to_string();
    let command_args = [
        fd.as_ref(),
        dir.as_os_str(),
        youki.as_os_str(),
        "--root".as_ref(),
        root.as_os_str(),
    ];
    let mut command = Command::new(executable);
    command
        .args(["shim", "--exec-oci"])
        .args(command_args)
        .args(args);
    #[cfg(all(test, target_os = "linux"))]
    {
        command = Command::new(std::env::current_exe()?);
        let command_args: Vec<_> = command_args
            .iter()
            .map(|arg| arg.to_str().unwrap())
            .chain(args.iter().copied())
            .collect();
        command
            .args([
                "--exact",
                "native::shim::tests::exec_oci_child",
                "--nocapture",
            ])
            .env(
                "KRAB_TEST_OCI_ARGS",
                serde_json::to_string(&command_args).unwrap(),
            );
    }
    #[cfg(all(test, not(target_os = "linux")))]
    {
        command = Command::new(youki);
        command.arg("--root").arg(root).args(args);
    }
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

fn exec_oci(args: &[String]) -> io::Result<()> {
    let [fd, dir, youki, root_flag, root, operation, args @ ..] = args else {
        return Err(invalid_pid_record());
    };
    let fd = fd.parse::<RawFd>().map_err(io::Error::other)?;
    if fd < 3 || unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } == -1 {
        return Err(invalid_pid_record());
    }
    let guard = unsafe { fs::File::from_raw_fd(fd) };
    let pid = std::process::id() as i32;
    let (_, start) = proc_identity(pid)?;
    super::write_atomic(
        &Path::new(dir).join(OCI_PID),
        format!("{pid} {start} {operation}").as_bytes(),
    )?;
    guard.unlock()?;
    drop(guard);
    Err(Command::new(youki)
        .args([root_flag, root, operation])
        .args(args)
        .exec())
}

#[derive(Deserialize)]
pub(super) struct OciState {
    pub status: String,
    pub pid: Option<i64>,
}

pub(super) fn oci_state(root: &Path, id: &str) -> Option<OciState> {
    serde_json::from_slice(&fs::read(root.join(id).join("state.json")).ok()?).ok()
}

fn delete_oci(youki: &impl Fn(&str) -> io::Result<Command>, id: &str) -> bool {
    youki("delete")
        .and_then(|mut command| {
            command
                .args(["--force", id])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
        })
        .is_ok_and(|s| s.success())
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
    let init_pidfile = a.dir.join("init.pid");
    if a.tty {
        let mut child = youki("run")?
            .arg("--keep")
            .arg("--bundle")
            .arg(&a.bundle)
            .arg("--pid-file")
            .arg(&init_pidfile)
            .arg(&a.id)
            .stdin(stdin)
            .stdout(ow)
            .stderr(ew)
            .spawn()?;
        pump(&mut log, [Some(or), Some(er)], || {
            matches!(child.try_wait(), Ok(Some(_)))
        });
        let status = child.wait()?;
        if oci_state(&a.root, &a.id).is_some_and(|s| s.status == "stopped") {
            let _ = fs::rename(&init_pidfile, &pidfile);
        }
        let cleanup_pending = !delete_oci(&youki, &a.id);
        return Ok(Exit::new(status_code(status), cleanup_pending));
    }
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
        let removed = delete_oci(&youki, &a.id);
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
        && flag == "--exec-oci"
    {
        return match exec_oci(rest) {
            Ok(()) => 0,
            Err(error) => {
                eprintln!("krab: OCI command failed: {error}");
                1
            }
        };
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

    #[cfg(target_os = "linux")]
    #[test]
    fn exec_oci_child() {
        if let Ok(args) = std::env::var("KRAB_TEST_OCI_ARGS") {
            let mut args = serde_json::from_str::<Vec<String>>(&args).unwrap();
            args.insert(0, "--exec-oci".into());
            std::process::exit(main(&args));
        }
    }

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
        use std::os::unix::fs::PermissionsExt;
        let d = std::env::temp_dir().join(format!("krab-shim-fail-{}", std::process::id()));
        fs::create_dir(&d).unwrap();
        let fake = d.join("youki-start-failure.sh");
        fs::write(
            &fake,
            include_str!("../../tests/fixtures/youki-start-failure.sh"),
        )
        .unwrap();
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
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
            let mut command = Command::new("/bin/sh");
            command
                .arg(&args.youki)
                .arg("--root")
                .arg(&args.root)
                .arg(operation);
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

    #[test]
    fn tty_exit_preserves_the_workload_code_and_checks_cleanup() {
        let dir = std::env::temp_dir().join(format!("krab-shim-tty-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let a = Args {
            root: dir.join("youki"),
            dir: dir.clone(),
            log: dir.join("container.log"),
            log_max: 4096,
            id: "krab_default_p_c".into(),
            tty: true,
            ..Default::default()
        };
        let state = a.root.join(&a.id);
        fs::create_dir_all(&state).unwrap();
        for (status, code, deleted) in [("created", 1, false), ("stopped", 7, true)] {
            let command = |operation: &str| {
                let mut command = Command::new("/bin/sh");
                if operation == "run" {
                    command
                        .args([
                            "-c",
                            r#"test "$5" = --keep || exit 2
printf '42' > "$9"
printf '{"status":"%s"}' "$2" > "$1/state.json"
exit "$3""#,
                            "youki",
                        ])
                        .arg(&state)
                        .arg(status)
                        .arg(code.to_string())
                        .arg("run");
                } else {
                    assert_eq!(operation, "delete");
                    command
                        .args([
                            "-c",
                            r#"touch "$1/delete-attempted"; test "$2" = yes"#,
                            "youki",
                        ])
                        .arg(&dir)
                        .arg(if deleted { "yes" } else { "no" });
                }
                Ok(command)
            };

            let exit = run(&a, command).unwrap();
            assert_eq!(exit.code, code);
            assert_eq!(exit.cleanup_pending, !deleted);
            assert_eq!(dir.join("pid").exists(), status == "stopped");
            fs::remove_file(dir.join("delete-attempted")).unwrap();
        }
        fs::remove_dir_all(dir).unwrap();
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
