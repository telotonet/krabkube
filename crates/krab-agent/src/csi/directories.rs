use super::{CsiError, VolumePaths, check_path};
use serde::{Deserialize, Serialize};
use std::fs::{self, DirBuilder, File, Metadata, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt};
use std::path::{Component, Path};
use std::time::Duration;
use tokio::net::UnixStream;

#[derive(Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct MountIdentity {
    mount_id: u64,
    device: u64,
    inode: u64,
    #[serde(default)]
    readonly: Option<bool>,
}

impl MountIdentity {
    pub(super) fn matches(&self, visible: &Self, same_namespace: bool) -> bool {
        (!same_namespace || self.mount_id == visible.mount_id)
            && self.device == visible.device
            && self.inode == visible.inode
            && self
                .readonly
                .is_none_or(|readonly| visible.readonly == Some(readonly))
    }

    pub(super) fn readonly(&self) -> bool {
        self.readonly == Some(true)
    }
}

impl VolumePaths {
    pub fn prepare_targets(&self) -> io::Result<()> {
        let stage = Path::new(self.staging_target());
        let target = Path::new(self.publish_target());
        walk_protected_dirs(parent(stage)?, Some(&self.managed_root), true)?;
        walk_protected_dirs(parent(target)?, Some(&self.managed_root), true)?;
        if mount_at(stage)?.is_none() {
            ensure_protected_dir(stage, false, true)?;
        }
        mount_at(target)?;
        Ok(())
    }

    pub fn staging_mount(&self) -> io::Result<Option<MountIdentity>> {
        self.checked_mount(self.staging_target())
    }

    pub fn publish_mount(&self) -> io::Result<Option<MountIdentity>> {
        self.checked_mount(self.publish_target())
    }

    fn checked_mount(&self, path: &str) -> io::Result<Option<MountIdentity>> {
        let path = Path::new(path);
        match walk_protected_dirs(parent(path)?, Some(&self.managed_root), false) {
            Ok(()) => mount_at(path),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }
}

pub async fn connect_driver(socket: &Path, deadline: Duration) -> Result<UnixStream, CsiError> {
    let path = socket
        .to_str()
        .ok_or_else(|| CsiError::Invalid("socket path must be UTF-8".into()))?;
    check_path(path, "socket path")?;
    let transport = |e: io::Error| CsiError::Transport(e.to_string());
    walk_protected_dirs(parent(socket).map_err(transport)?, None, false).map_err(transport)?;
    let socket_meta = fs::symlink_metadata(socket).map_err(transport)?;
    if !socket_meta.file_type().is_socket()
        || socket_meta.uid() != 0
        || socket_meta.mode() & 0o022 != 0
    {
        return Err(CsiError::Invalid(
            "socket must be a root-owned Unix socket without group or public write permission"
                .into(),
        ));
    }
    let stream = tokio::time::timeout(deadline, UnixStream::connect(socket))
        .await
        .map_err(|_| CsiError::Deadline)?
        .map_err(transport)?;
    if stream.peer_cred().map_err(transport)?.uid() != 0 {
        return Err(CsiError::Invalid("socket peer must run as root".into()));
    }
    Ok(stream)
}

fn parent(path: &Path) -> io::Result<&Path> {
    path.parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "CSI path has no parent"))
}

pub(super) fn walk_protected_dirs(
    path: &Path,
    managed_root: Option<&Path>,
    create: bool,
) -> io::Result<()> {
    if !path.is_absolute() || path.components().any(|part| part == Component::ParentDir) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "CSI directory must be absolute and contain no ..",
        ));
    }
    let mut current = std::path::PathBuf::new();
    for component in path.components() {
        current.push(component);
        let allow_sticky = managed_root.is_none_or(|root| !current.starts_with(root));
        ensure_protected_dir(&current, allow_sticky, create)?;
    }
    Ok(())
}

fn ensure_protected_dir(path: &Path, allow_sticky: bool, create: bool) -> io::Result<()> {
    let mut created = false;
    let meta = match fs::symlink_metadata(path) {
        Err(e) if create && e.kind() == io::ErrorKind::NotFound => {
            match DirBuilder::new().mode(0o700).create(path) {
                Ok(()) => created = true,
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e),
            }
            fs::symlink_metadata(path)?
        }
        result => result?,
    };
    check_protected_dir(path, &meta, allow_sticky)?;
    if created {
        File::open(parent(path)?)?.sync_all()?;
    }
    Ok(())
}

fn check_protected_dir(path: &Path, meta: &Metadata, allow_sticky: bool) -> io::Result<()> {
    let mode = meta.mode();
    let protected = mode & 0o022 == 0 || (allow_sticky && mode & 0o1000 != 0);
    if !meta.is_dir() || meta.uid() != 0 || !protected {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("unprotected CSI directory: {}", path.display()),
        ));
    }
    Ok(())
}

fn mount_at(path: &Path) -> io::Result<Option<MountIdentity>> {
    let (fd, mount_id) = match directory_mount(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        result => result?,
    };
    let (_, parent_mount_id) = directory_mount(parent(path)?)?;
    let meta = fd.metadata()?;
    if mount_id == parent_mount_id {
        check_protected_dir(path, &meta, false)?;
        return Ok(None);
    }
    let mut stats = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    if unsafe { libc::fstatvfs(fd.as_raw_fd(), stats.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(Some(MountIdentity {
        mount_id,
        device: meta.dev(),
        inode: meta.ino(),
        readonly: Some(unsafe { stats.assume_init() }.f_flag & libc::ST_RDONLY != 0),
    }))
}

fn directory_mount(path: &Path) -> io::Result<(File, u64)> {
    let fd = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)?;
    let info = fs::read_to_string(format!("/proc/self/fdinfo/{}", fd.as_raw_fd()))?;
    let id = info
        .lines()
        .find_map(|line| line.strip_prefix("mnt_id:"))
        .and_then(|id| id.trim().parse().ok())
        .ok_or_else(|| io::Error::other("mount ID missing from proc fdinfo"))?;
    Ok((fd, id))
}
