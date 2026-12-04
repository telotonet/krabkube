use super::{
    AccessMode, MountCapability, MountIdentity, PublishRequest, RuntimeCapability, StageRequest,
    VolumePaths, check_max_len, connect_driver, directories::walk_protected_dirs,
    node_get_capabilities, node_publish_volume, node_stage_volume, node_unpublish_volume,
    node_unstage_volume, plugin_name,
};
use krab_runtime::native::registry::sha256_hex;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::net::UnixStream;
use tokio::sync::Mutex;

const DEADLINE: Duration = Duration::from_secs(10);
const STATE_LIMIT: usize = 1 << 20;
const STATE_FILE: &str = "state.json";

pub struct NodeVolumes {
    root: PathBuf,
    driver: String,
    driver_dir: PathBuf,
    managed_root: PathBuf,
    socket: PathBuf,
    boot_id: String,
    mount_namespace: u64,
    lock: Mutex<()>,
    _lease: File,
}

#[derive(Serialize, Deserialize)]
struct VolumeState {
    volume_id: String,
    fs_type: Option<String>,
    stage: Option<Stage>,
    publications: BTreeMap<String, Publication>,
}

#[derive(Serialize, Deserialize)]
struct Stage {
    ready: bool,
    mount: Option<RecordedMount>,
}

#[derive(Serialize, Deserialize)]
struct Publication {
    readonly: bool,
    mount: Option<RecordedMount>,
}

#[derive(Serialize, Deserialize)]
struct RecordedMount {
    boot_id: String,
    #[serde(default)]
    mount_namespace: Option<u64>,
    identity: MountIdentity,
}

impl NodeVolumes {
    pub fn new(root: PathBuf, driver: String, socket: PathBuf) -> io::Result<Self> {
        VolumePaths::new(&root, &driver, "preflight", "preflight").map_err(io::Error::other)?;
        let managed_root = root.join(".csi");
        let driver_dir = managed_root.join(sha256_hex(driver.as_bytes()));
        walk_protected_dirs(&driver_dir, Some(&managed_root), true)?;
        let lease = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .mode(0o600)
            .open(managed_root.join(".lock"))?;
        if !lease.metadata()?.is_file() {
            return Err(io::Error::other("CSI lease is not a regular file"));
        }
        if unsafe { libc::flock(lease.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let boot_id = fs::read_to_string("/proc/sys/kernel/random/boot_id")?
            .trim()
            .to_string();
        Ok(Self {
            root,
            driver,
            driver_dir,
            managed_root,
            socket,
            boot_id,
            mount_namespace: fs::metadata("/proc/self/ns/mnt")?.ino(),
            lock: Mutex::new(()),
            _lease: lease,
        })
    }

    pub async fn publish(
        &self,
        volume_id: &str,
        pod_uid: &str,
        fs_type: Option<&str>,
        readonly: bool,
    ) -> io::Result<String> {
        if let Some(fs_type) = fs_type {
            check_max_len(fs_type, super::CSI_STRING_LIMIT, "fs_type").map_err(io::Error::other)?;
        }
        let paths = self.paths(volume_id, pod_uid)?;
        let _guard = self.lock.lock().await;
        paths.prepare_targets()?;
        let dir = state_dir(&paths);
        let stage_mount = paths.staging_mount()?;
        let target_mount = paths.publish_mount()?;
        let saved_state = read_state(dir)?;
        let new_volume = saved_state.is_none();
        let mut state = match saved_state {
            Some(state) => {
                if state.volume_id != volume_id || state.fs_type.as_deref() != fs_type {
                    return Err(io::Error::other(
                        "CSI volume state differs from the request",
                    ));
                }
                state
            }
            None => {
                if stage_mount.is_some() || target_mount.is_some() {
                    return Err(io::Error::other("unexpected mount at an unused CSI target"));
                }
                self.check_driver().await?;
                let caps = node_get_capabilities(self.connect().await?, DEADLINE)
                    .await
                    .map_err(io::Error::other)?;
                VolumeState {
                    volume_id: volume_id.into(),
                    fs_type: fs_type.map(str::to_string),
                    stage: caps
                        .contains(&RuntimeCapability::StageTargetPath)
                        .then_some(Stage {
                            ready: false,
                            mount: None,
                        }),
                    publications: BTreeMap::new(),
                }
            }
        };
        match state.publications.get(pod_uid) {
            Some(publication) if publication.readonly != readonly => {
                return Err(io::Error::other("CSI publication read-only mode changed"));
            }
            Some(publication) => {
                self.verify_mount(publication.mount.as_ref(), target_mount.as_ref())?;
            }
            None if target_mount.is_some() => {
                return Err(io::Error::other(
                    "unexpected mount at an unused CSI publish target",
                ));
            }
            None => {
                state.publications.insert(
                    pod_uid.into(),
                    Publication {
                        readonly,
                        mount: None,
                    },
                );
                write_state(dir, &state)?;
            }
        }
        if let Some(mount) = &target_mount {
            check_readonly(mount, readonly)?;
        }
        let already_published =
            target_mount.is_some() && state.publications[pod_uid].mount.is_some();
        let should_stage = state.stage.as_ref().is_some_and(|stage| {
            !stage.ready || (stage_mount.is_none() && (!already_published || stage.mount.is_some()))
        });
        if !new_volume && (!already_published || should_stage) {
            self.check_driver().await?;
        }
        if let Some(stage) = &state.stage {
            self.verify_stage(stage, stage_mount.as_ref())?;
            if should_stage {
                if stage.ready {
                    state.stage = Some(Stage {
                        ready: false,
                        mount: None,
                    });
                    write_state(dir, &state)?;
                }
                let request = StageRequest {
                    volume_id,
                    staging_target_path: paths.staging_target(),
                    capability: capability(fs_type),
                };
                node_stage_volume(self.connect().await?, DEADLINE, &request)
                    .await
                    .map_err(io::Error::other)?;
                let mount = paths.staging_mount()?.map(|identity| self.record(identity));
                state.stage = Some(Stage { ready: true, mount });
                write_state(dir, &state)?;
            }
        } else if stage_mount.is_some() {
            return Err(io::Error::other(
                "unexpected mount at a CSI volume without staging",
            ));
        }
        if already_published {
            return Ok(paths.publish_target().into());
        }
        if state.publications[pod_uid].mount.is_some() {
            state.publications.insert(
                pod_uid.into(),
                Publication {
                    readonly,
                    mount: None,
                },
            );
            write_state(dir, &state)?;
        }

        let request = PublishRequest {
            volume_id,
            target_path: paths.publish_target(),
            staging_target_path: state.stage.as_ref().map(|_| paths.staging_target()),
            capability: capability(fs_type),
            readonly,
        };
        node_publish_volume(self.connect().await?, DEADLINE, &request)
            .await
            .map_err(io::Error::other)?;
        let identity = paths.publish_mount()?.ok_or_else(|| {
            io::Error::other("CSI driver returned success without a visible publish mount")
        })?;
        check_readonly(&identity, readonly)?;
        state.publications.insert(
            pod_uid.into(),
            Publication {
                readonly,
                mount: Some(self.record(identity)),
            },
        );
        write_state(dir, &state)?;
        Ok(paths.publish_target().into())
    }

    pub async fn retain(&self, is_active: impl Fn(&str) -> bool + Send + Sync) -> io::Result<()> {
        let _guard = self.lock.lock().await;
        walk_protected_dirs(&self.driver_dir, Some(&self.managed_root), false)?;
        let mut failure = None;
        for entry in fs::read_dir(&self.driver_dir)? {
            let result = self.retain_volume(&entry?.path(), &is_active).await;
            if let Err(error) = result {
                failure.get_or_insert(error);
            }
        }
        failure.map_or(Ok(()), Err)
    }

    async fn retain_volume(&self, dir: &Path, is_active: impl Fn(&str) -> bool) -> io::Result<()> {
        walk_protected_dirs(dir, Some(&self.managed_root), false)?;
        let Some(mut state) = read_state(dir)? else {
            return Ok(());
        };
        let paths = self.paths(&state.volume_id, "staging")?;
        if state_dir(&paths) != dir {
            return Err(io::Error::other(
                "CSI state does not match the volume directory",
            ));
        }
        let inactive: Vec<String> = state
            .publications
            .keys()
            .filter(|pod_uid| !is_active(pod_uid))
            .cloned()
            .collect();
        if !inactive.is_empty() || (state.publications.is_empty() && state.stage.is_some()) {
            self.check_driver().await?;
        }
        for pod_uid in inactive {
            if is_active(&pod_uid) {
                continue;
            }
            let paths = self.paths(&state.volume_id, &pod_uid)?;
            let mount = paths.publish_mount()?;
            self.verify_mount(state.publications[&pod_uid].mount.as_ref(), mount.as_ref())?;
            node_unpublish_volume(
                self.connect().await?,
                DEADLINE,
                &state.volume_id,
                paths.publish_target(),
            )
            .await
            .map_err(io::Error::other)?;
            if paths.publish_mount()?.is_some() {
                return Err(io::Error::other(
                    "CSI driver left a mount at the publish target",
                ));
            }
            let target = Path::new(paths.publish_target());
            remove_empty_dir(target)?;
            remove_empty_dir(target.parent().unwrap())?;
            state.publications.remove(&pod_uid);
            write_state(dir, &state)?;
        }
        if state.publications.is_empty() {
            if let Some(stage) = &state.stage {
                let mount = paths.staging_mount()?;
                self.verify_stage(stage, mount.as_ref())?;
                node_unstage_volume(
                    self.connect().await?,
                    DEADLINE,
                    &state.volume_id,
                    paths.staging_target(),
                )
                .await
                .map_err(io::Error::other)?;
                if paths.staging_mount()?.is_some() {
                    return Err(io::Error::other(
                        "CSI driver left a mount at the staging target",
                    ));
                }
            }
            remove_empty_dir(Path::new(paths.staging_target()))?;
            remove_empty_dir(&dir.join("pods"))?;
            fs::remove_file(dir.join(STATE_FILE))?;
            File::open(dir)?.sync_all()?;
            remove_empty_dir(dir)?;
            File::open(&self.driver_dir)?.sync_all()?;
        }
        Ok(())
    }

    fn verify_stage(&self, stage: &Stage, visible: Option<&MountIdentity>) -> io::Result<()> {
        if stage.ready && stage.mount.is_none() && visible.is_some() {
            return Err(io::Error::other(
                "unexpected mount at the CSI staging target",
            ));
        }
        self.verify_mount(stage.mount.as_ref(), visible)
    }

    fn verify_mount(
        &self,
        recorded: Option<&RecordedMount>,
        visible: Option<&MountIdentity>,
    ) -> io::Result<()> {
        if let (Some(recorded), Some(visible)) = (recorded, visible) {
            let same_namespace = recorded
                .mount_namespace
                .is_none_or(|id| id == self.mount_namespace);
            if recorded.boot_id != self.boot_id
                || !recorded.identity.matches(visible, same_namespace)
            {
                return Err(io::Error::other(
                    "visible CSI mount identity differs from recorded state",
                ));
            }
        }
        Ok(())
    }

    fn record(&self, identity: MountIdentity) -> RecordedMount {
        RecordedMount {
            boot_id: self.boot_id.clone(),
            mount_namespace: Some(self.mount_namespace),
            identity,
        }
    }

    fn paths(&self, volume_id: &str, pod_uid: &str) -> io::Result<VolumePaths> {
        VolumePaths::new(&self.root, &self.driver, volume_id, pod_uid).map_err(io::Error::other)
    }

    async fn check_driver(&self) -> io::Result<()> {
        let name = plugin_name(self.connect().await?, DEADLINE)
            .await
            .map_err(io::Error::other)?;
        if name != self.driver {
            return Err(io::Error::other(
                "CSI socket reports a different driver name",
            ));
        }
        Ok(())
    }

    async fn connect(&self) -> io::Result<UnixStream> {
        connect_driver(&self.socket, DEADLINE)
            .await
            .map_err(io::Error::other)
    }
}

fn check_readonly(mount: &MountIdentity, readonly: bool) -> io::Result<()> {
    if mount.readonly() != readonly {
        return Err(io::Error::other(
            "visible CSI mount read-only mode differs from the request",
        ));
    }
    Ok(())
}

fn capability(fs_type: Option<&str>) -> MountCapability<'_> {
    MountCapability {
        fs_type,
        volume_mount_group: None,
        mount_flags: &[],
        access_mode: AccessMode::SingleNodeWriter,
    }
}

fn state_dir(paths: &VolumePaths) -> &Path {
    Path::new(paths.staging_target()).parent().unwrap()
}

fn remove_empty_dir(path: &Path) -> io::Result<()> {
    match fs::remove_dir(path) {
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::DirectoryNotEmpty
            ) =>
        {
            Ok(())
        }
        result => result,
    }
}

fn read_state(dir: &Path) -> io::Result<Option<VolumeState>> {
    let path = dir.join(STATE_FILE);
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("CSI state is not a regular file"));
    }
    let mut contents = Vec::new();
    file.take((STATE_LIMIT + 1) as u64)
        .read_to_end(&mut contents)?;
    if contents.len() > STATE_LIMIT {
        return Err(io::Error::other("CSI volume state exceeds its size limit"));
    }
    serde_json::from_slice(&contents)
        .map(Some)
        .map_err(io::Error::other)
}

fn write_state(dir: &Path, state: &VolumeState) -> io::Result<()> {
    let contents = serde_json::to_vec(state).map_err(io::Error::other)?;
    if contents.len() > STATE_LIMIT {
        return Err(io::Error::other("CSI volume state exceeds its size limit"));
    }
    let tmp = dir.join("state.tmp");
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .mode(0o600)
        .open(&tmp)?;
    file.write_all(&contents)?;
    file.sync_all()?;
    fs::rename(tmp, dir.join(STATE_FILE))?;
    File::open(dir)?.sync_all()
}
