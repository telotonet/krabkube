use std::io;
use std::path::{Path, PathBuf};

pub const MEMORY_EMPTY_DIR: &str = ".memory-emptydir";
pub const POD_CERTIFICATES: &str = ".pod-certificates";

pub fn systemd_empty_dir() -> bool {
    std::env::var_os("KRAB_SYSTEMD_EMPTYDIR").is_some_and(|v| v == "1")
}

fn mountinfo() -> io::Result<String> {
    #[cfg(target_os = "linux")]
    return std::fs::read_to_string("/proc/self/mountinfo");
    #[cfg(not(target_os = "linux"))]
    Ok(String::new())
}

fn unescape(s: &str) -> String {
    s.replace("\\040", " ")
        .replace("\\011", "\t")
        .replace("\\012", "\n")
        .replace("\\134", "\\")
}

pub fn mount_points_under(mountinfo: &str, dir: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = mountinfo
        .lines()
        .filter_map(|l| l.split(' ').nth(4))
        .map(|p| PathBuf::from(unescape(p)))
        .filter(|p| p.starts_with(dir) && p != dir)
        .collect();
    v.sort_by(|a, b| {
        b.components()
            .count()
            .cmp(&a.components().count())
            .then_with(|| a.cmp(b))
    });
    v.dedup();
    v
}

#[cfg(target_os = "linux")]
mod imp {
    use std::ffi::CString;
    use std::fs;
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    use std::path::{Path, PathBuf};
    use std::process::Command;

    const MANAGED_TMPFS: &str = "krab-empty-dir-systemd";

    fn cstr(s: &[u8]) -> io::Result<CString> {
        CString::new(s).map_err(|_| io::Error::other("path contains NUL"))
    }

    fn openat2(dir: &OwnedFd, name: &str, dir_only: bool) -> io::Result<OwnedFd> {
        let c = cstr(name.as_bytes())?;
        let mut flags = libc::O_PATH | libc::O_CLOEXEC;
        if dir_only {
            flags |= libc::O_DIRECTORY;
        }
        let mut how: libc::open_how = unsafe { std::mem::zeroed() };
        how.flags = flags as u64;
        how.resolve =
            libc::RESOLVE_BENEATH | libc::RESOLVE_NO_SYMLINKS | libc::RESOLVE_NO_MAGICLINKS;
        let fd = unsafe {
            libc::syscall(
                libc::SYS_openat2,
                dir.as_raw_fd(),
                c.as_ptr(),
                &how as *const libc::open_how,
                std::mem::size_of::<libc::open_how>(),
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(unsafe { OwnedFd::from_raw_fd(fd as i32) })
    }

    fn fstat(fd: &OwnedFd) -> io::Result<libc::stat> {
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(fd.as_raw_fd(), &mut st) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(st)
    }

    fn create_file(dir: &OwnedFd, name: &CString) -> libc::c_int {
        let fd = unsafe {
            libc::openat(
                dir.as_raw_fd(),
                name.as_ptr(),
                libc::O_CREAT | libc::O_EXCL | libc::O_WRONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o666,
            )
        };
        if fd < 0 {
            return -1;
        }
        unsafe { libc::close(fd) };
        0
    }

    pub fn open_beneath(base: &Path, sub: &str, is_dir: bool) -> io::Result<OwnedFd> {
        let b = cstr(base.as_os_str().as_bytes())?;
        let fd = unsafe {
            libc::open(
                b.as_ptr(),
                libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let mut cur = unsafe { OwnedFd::from_raw_fd(fd) };
        let parts: Vec<&str> = sub.split('/').collect();
        for (i, p) in parts.iter().enumerate() {
            if p.is_empty() || *p == "." || *p == ".." {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "bad subPath component",
                ));
            }
            let want_dir = i + 1 < parts.len() || is_dir;
            let next = match openat2(&cur, p, want_dir) {
                Err(e) if e.raw_os_error() == Some(libc::ENOENT) => {
                    let c = cstr(p.as_bytes())?;
                    let made = if want_dir {
                        unsafe { libc::mkdirat(cur.as_raw_fd(), c.as_ptr(), 0o755) }
                    } else {
                        create_file(&cur, &c)
                    };
                    if made != 0 {
                        let e = io::Error::last_os_error();
                        if e.raw_os_error() != Some(libc::EEXIST) {
                            return Err(e);
                        }
                    }
                    openat2(&cur, p, want_dir)?
                }
                r => r?,
            };
            if fstat(&next)?.st_mode & libc::S_IFMT == libc::S_IFLNK {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "symlink in subPath",
                ));
            }
            cur = next;
        }
        Ok(cur)
    }

    pub fn pin(base: &Path, sub: &str, target: &Path, is_dir: bool) -> io::Result<()> {
        let fd = open_beneath(base, sub, is_dir)?;
        let is_dir = fstat(&fd)?.st_mode & libc::S_IFMT == libc::S_IFDIR;
        if let Some(p) = target.parent() {
            fs::create_dir_all(p)?;
        }
        let t = cstr(target.as_os_str().as_bytes())?;
        unsafe {
            libc::umount2(t.as_ptr(), libc::MNT_DETACH);
        }
        match fs::symlink_metadata(target) {
            Ok(m) if m.is_dir() == is_dir && !m.file_type().is_symlink() => {}
            Ok(_) => return Err(io::Error::other("subPath mount target has the wrong type")),
            Err(_) if is_dir => fs::create_dir(target)?,
            Err(_) => {
                fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(target)?;
            }
        }
        let src = cstr(format!("/proc/self/fd/{}", fd.as_raw_fd()).as_bytes())?;
        if unsafe {
            libc::mount(
                src.as_ptr(),
                t.as_ptr(),
                std::ptr::null(),
                libc::MS_BIND,
                std::ptr::null(),
            )
        } != 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub fn umount(target: &Path) -> io::Result<()> {
        let t = cstr(target.as_os_str().as_bytes())?;
        if unsafe { libc::umount2(t.as_ptr(), libc::MNT_DETACH) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub fn ensure_tmpfs(target: &Path, size: Option<u64>, gid: Option<u32>) -> io::Result<PathBuf> {
        let target = fs::canonicalize(target)?;
        let systemd = super::systemd_empty_dir();
        let expected = if systemd {
            MANAGED_TMPFS
        } else {
            "krab-empty-dir"
        };
        if let Some(source) = mounted_tmpfs(&super::mountinfo()?, &target)? {
            if source == expected {
                return Ok(target);
            }
            return Err(io::Error::other("emptyDir mount target is already in use"));
        }
        let mut options = String::from("mode=1777");
        if let Some(gid) = gid {
            options = format!("mode=2770,gid={gid}");
        }
        if let Some(size) = size {
            options.push_str(&format!(",size={size}"));
        }
        if systemd {
            let options = format!("--options=nosuid,nodev,noexec,{options}");
            command(
                Command::new("systemd-mount")
                    .args([
                        "--system",
                        "--no-ask-password",
                        "--collect",
                        "--type=tmpfs",
                        "--property=TimeoutSec=10s",
                        &options,
                        "--",
                        MANAGED_TMPFS,
                    ])
                    .arg(&target),
            )?;
            if mounted_tmpfs(&super::mountinfo()?, &target)? == Some(MANAGED_TMPFS) {
                return Ok(target);
            }
            let _ = stop_systemd_mount(&target);
            return Err(io::Error::other(
                "emptyDir mount is not visible from the agent namespace",
            ));
        }
        let options = cstr(options.as_bytes())?;
        let mount_path = cstr(target.as_os_str().as_bytes())?;
        if unsafe {
            libc::mount(
                c"krab-empty-dir".as_ptr(),
                mount_path.as_ptr(),
                c"tmpfs".as_ptr(),
                libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC,
                options.as_ptr().cast(),
            )
        } != 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(target)
    }

    fn mounted_tmpfs<'a>(info: &'a str, target: &Path) -> io::Result<Option<&'a str>> {
        let mut mounts = info
            .lines()
            .filter_map(|line| line.split_once(" - "))
            .filter(|(mount, _)| {
                mount
                    .split_ascii_whitespace()
                    .nth(4)
                    .is_some_and(|p| Path::new(&super::unescape(p)) == target)
            });
        let Some((mount, fs)) = mounts.next() else {
            return Ok(None);
        };
        if mounts.next().is_some() || mount.split_ascii_whitespace().nth(3) != Some("/") {
            return Err(io::Error::other("emptyDir mount target is already in use"));
        }
        let mount_id = mount
            .split_ascii_whitespace()
            .next()
            .and_then(|id| id.parse().ok());
        let path = cstr(target.as_os_str().as_bytes())?;
        let mut stat: libc::statx = unsafe { std::mem::zeroed() };
        if unsafe {
            libc::statx(
                libc::AT_FDCWD,
                path.as_ptr(),
                libc::AT_NO_AUTOMOUNT | libc::AT_SYMLINK_NOFOLLOW,
                libc::STATX_MNT_ID,
                &mut stat,
            )
        } != 0
        {
            return Err(io::Error::last_os_error());
        }
        if stat.stx_mask & libc::STATX_MNT_ID == 0 || mount_id != Some(stat.stx_mnt_id) {
            return Err(io::Error::other("emptyDir mount is not the visible mount"));
        }
        let mut fs = fs.split_ascii_whitespace();
        if fs.next() == Some("tmpfs") {
            return Ok(fs.next());
        }
        Err(io::Error::other("emptyDir mount target is already in use"))
    }

    pub fn tmpfs_mounted(target: &Path) -> bool {
        match super::mountinfo() {
            Ok(info) => mounted_tmpfs(&info, target).is_ok_and(|src| src.is_some()),
            Err(_) => true,
        }
    }

    fn command(cmd: &Command) -> io::Result<String> {
        let name = cmd.get_program().to_string_lossy().into_owned();
        let out = Command::new("timeout")
            .args(["--kill-after=2s", "20s"])
            .arg(cmd.get_program())
            .args(cmd.get_args())
            .output()?;
        if !out.status.success() {
            return Err(io::Error::other(format!(
                "{name} {}: {}",
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        String::from_utf8(out.stdout).map_err(io::Error::other)
    }

    fn stop_systemd_mount(target: &Path) -> io::Result<()> {
        let unit = command(
            Command::new("systemd-escape")
                .args(["--path", "--suffix=mount", "--"])
                .arg(target),
        )?;
        let unit = unit.trim();
        let properties = command(Command::new("systemctl").args([
            "--system",
            "--no-ask-password",
            "show",
            "--property=Transient,What,Where,Type",
            "--",
            unit,
        ]))?;
        let has = |property: &str| properties.lines().any(|line| line == property);
        if !has("Transient=yes")
            || !has("Type=tmpfs")
            || !has(&format!("What={MANAGED_TMPFS}"))
            || !has(&format!("Where={}", target.display()))
        {
            return Err(io::Error::other("emptyDir mount is not owned by the agent"));
        }
        command(Command::new("systemctl").args([
            "--system",
            "--no-ask-password",
            "stop",
            "--",
            unit,
        ]))?;
        Ok(())
    }

    pub fn unmount_under(info: &str, path: &Path) -> io::Result<()> {
        if path
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|p| p == super::MEMORY_EMPTY_DIR || p == super::POD_CERTIFICATES)
            && info
                .lines()
                .filter_map(|line| line.split_once(" - "))
                .any(|(mount, fs)| {
                    fs.starts_with("tmpfs krab-empty-dir-systemd ")
                        && mount
                            .split_ascii_whitespace()
                            .nth(4)
                            .is_some_and(|p| Path::new(&super::unescape(p)) == path)
                })
        {
            if mounted_tmpfs(info, path)? != Some(MANAGED_TMPFS) {
                return Err(io::Error::other("emptyDir mount target is already in use"));
            }
            stop_systemd_mount(path)
        } else {
            umount(path)
        }
    }
}

#[cfg(target_os = "linux")]
pub use imp::{ensure_tmpfs, open_beneath, pin, tmpfs_mounted};

#[cfg(not(target_os = "linux"))]
pub fn ensure_tmpfs(_target: &Path, _size: Option<u64>, _gid: Option<u32>) -> io::Result<PathBuf> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "tmpfs requires Linux",
    ))
}

#[cfg(not(target_os = "linux"))]
pub fn tmpfs_mounted(_target: &Path) -> bool {
    true
}

#[cfg(not(target_os = "linux"))]
pub fn pin(_base: &Path, _sub: &str, _target: &Path, _is_dir: bool) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "subPath requires Linux",
    ))
}

pub fn unpin_under(dir: &Path) -> io::Result<()> {
    let info = mountinfo()?;
    for p in mount_points_under(&info, dir) {
        #[cfg(target_os = "linux")]
        imp::unmount_under(&info, &p)?;
        #[cfg(not(target_os = "linux"))]
        let _ = p;
    }
    Ok(())
}

pub fn remove_dir_safely(dir: &Path) -> io::Result<()> {
    let dir = match std::fs::symlink_metadata(dir) {
        Ok(m) if m.is_dir() => std::fs::canonicalize(dir)?,
        Ok(_) => return std::fs::remove_dir_all(dir),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    let dir = dir.as_path();
    unpin_under(dir)?;
    let info = mountinfo()?;
    if !mount_points_under(&info, dir).is_empty() {
        return Err(io::Error::other(format!(
            "{} still has mounts",
            dir.display()
        )));
    }
    match std::fs::remove_dir_all(dir) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_nested_mounts_deepest_first() {
        let info = "22 1 0:21 / /r/u1 rw - ext4 /dev/sda rw\n\
                    23 22 0:21 /x /r/u1/subpaths/c/0 rw - ext4 /dev/sda rw\n\
                    24 22 0:21 /y /r/u1/subpaths/c/0/deep\\040er rw - ext4 /dev/sda rw\n\
                    25 1 0:21 /z /r/u10/subpaths/c/0 rw - ext4 /dev/sda rw\n";
        assert_eq!(
            mount_points_under(info, Path::new("/r/u1")),
            [
                PathBuf::from("/r/u1/subpaths/c/0/deep er"),
                PathBuf::from("/r/u1/subpaths/c/0")
            ]
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn open_beneath_rejects_symlinks_and_creates_dirs() {
        use std::os::fd::AsRawFd;
        let d = std::env::temp_dir().join(format!("krab-subpath-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("vol/real")).unwrap();
        std::fs::create_dir_all(d.join("outside")).unwrap();
        std::os::unix::fs::symlink(d.join("outside"), d.join("vol/link")).unwrap();
        std::os::unix::fs::symlink("../outside", d.join("vol/real/up")).unwrap();
        let vol = d.join("vol");
        for bad in ["link", "link/x", "real/up", "real/up/x", "..", "real/../.."] {
            assert!(open_beneath(&vol, bad, true).is_err(), "{bad}");
            assert!(open_beneath(&vol, bad, false).is_err(), "{bad}");
        }
        assert!(!d.join("outside/x").exists());
        let fd = open_beneath(&vol, "real/a/b", true).unwrap();
        let got = std::fs::read_link(format!("/proc/self/fd/{}", fd.as_raw_fd())).unwrap();
        assert_eq!(got, vol.join("real/a/b"));
        assert!(vol.join("real/a/b").is_dir());
        let fd = open_beneath(&vol, "miss/x/file", false).unwrap();
        let got = std::fs::read_link(format!("/proc/self/fd/{}", fd.as_raw_fd())).unwrap();
        assert_eq!(got, vol.join("miss/x/file"));
        assert!(vol.join("miss/x").is_dir());
        assert_eq!(std::fs::metadata(vol.join("miss/x/file")).unwrap().len(), 0);
        std::fs::write(vol.join("miss/x/file"), b"v").unwrap();
        drop(fd);
        let fd = open_beneath(&vol, "miss/x/file", false).unwrap();
        let got = std::fs::read_link(format!("/proc/self/fd/{}", fd.as_raw_fd())).unwrap();
        assert_eq!(got, vol.join("miss/x/file"));
        if crate::native::sys::is_root() {
            let t = d.join("pins/c/0");
            pin(&vol, "real/a", &t, true).unwrap();
            std::fs::write(d.join("vol/real/a/f"), b"x").unwrap();
            assert_eq!(std::fs::read(t.join("f")).unwrap(), b"x");
            let tf = d.join("pins/c/1");
            pin(&vol, "miss/x/file", &tf, false).unwrap();
            assert_eq!(std::fs::read(&tf).unwrap(), b"v");
            std::fs::write(&tf, b"w").unwrap();
            assert_eq!(std::fs::read(vol.join("miss/x/file")).unwrap(), b"w");
            remove_dir_safely(&d.join("pins")).unwrap();
            assert!(d.join("vol/real/a/f").exists());
        }
        std::fs::remove_dir_all(&d).unwrap();
    }
}
