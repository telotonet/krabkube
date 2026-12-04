use super::{CSI_STRING_LIMIT, CsiError, check_limited, check_path};
use krab_runtime::native::registry::sha256_hex;
use std::path::{Component, Path};

#[cfg(target_os = "linux")]
use std::path::PathBuf;

pub struct VolumePaths {
    #[cfg(target_os = "linux")]
    pub(super) managed_root: PathBuf,
    staging_target: String,
    publish_target: String,
}

impl VolumePaths {
    pub fn new(
        volume_root: &Path,
        driver: &str,
        volume_id: &str,
        pod_uid: &str,
    ) -> Result<Self, CsiError> {
        let root = volume_root
            .to_str()
            .ok_or_else(|| CsiError::Invalid("volume_root must be UTF-8".into()))?;
        check_path(root, "volume_root")?;
        if volume_root.components().any(|c| c == Component::ParentDir) {
            return Err(CsiError::Invalid("volume_root must not contain ..".into()));
        }
        check_limited(volume_id, CSI_STRING_LIMIT, "volume_id")?;
        if driver.is_empty() {
            return Err(CsiError::Invalid("driver is required".into()));
        }
        if pod_uid.is_empty() {
            return Err(CsiError::Invalid("pod_uid is required".into()));
        }

        let driver_key = sha256_hex(driver.as_bytes());
        let volume_key = sha256_hex(volume_id.as_bytes());
        let pod_key = sha256_hex(pod_uid.as_bytes());
        let root = root.trim_end_matches('/');
        let volume_dir = format!("{root}/.csi/{driver_key}/{volume_key}");
        let staging_target = format!("{volume_dir}/stage");
        let publish_target = format!("{volume_dir}/pods/{pod_key}/mount");
        check_path(&staging_target, "staging_target_path")?;
        check_path(&publish_target, "target_path")?;
        Ok(Self {
            #[cfg(target_os = "linux")]
            managed_root: volume_root.join(".csi"),
            staging_target,
            publish_target,
        })
    }

    pub fn staging_target(&self) -> &str {
        &self.staging_target
    }

    pub fn publish_target(&self) -> &str {
        &self.publish_target
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    #[test]
    fn layout_is_stable_and_publish_targets_are_per_pod() {
        let root = Path::new("/var/lib/krab/volumes/");
        let paths = VolumePaths::new(root, "driver", "volume", "pod").unwrap();
        let same_volume = VolumePaths::new(root, "driver", "volume", "other-pod").unwrap();
        let dir = concat!(
            "/var/lib/krab/volumes/.csi/",
            "b4def8217cadae26d4da633fd2a4e58e326cbb5d570afdc3989484da07af3579/",
            "62d7a6b1211d627650e2bf0c869b69b564e2cd74290ae1dd78ae4b5e20b0cfe7"
        );

        assert_eq!(paths.staging_target(), format!("{dir}/stage"));
        assert_eq!(paths.staging_target(), same_volume.staging_target());
        assert_eq!(
            paths.publish_target(),
            format!(
                "{dir}/pods/425c89ed5bb78a7623fae60fd8a6f648488168740fe82cf6ad34caa4d07aa972/mount"
            ),
        );
        assert_ne!(paths.publish_target(), same_volume.publish_target(),);
    }

    #[test]
    fn opaque_identifiers_stay_below_the_managed_root() {
        let root = Path::new("/volumes");
        let paths =
            VolumePaths::new(root, "/other-driver", "../volume/磁盘", "../../outside").unwrap();
        for path in [paths.staging_target(), paths.publish_target()] {
            let relative = Path::new(path).strip_prefix(root.join(".csi")).unwrap();
            assert!(
                relative
                    .components()
                    .all(|c| matches!(c, Component::Normal(_)))
            );
            assert!(!path.contains("outside"));
        }

        for (driver, volume_id) in [
            ("/other-driver", "another-volume"),
            ("driver", "../volume/磁盘"),
        ] {
            let other = VolumePaths::new(root, driver, volume_id, "pod").unwrap();
            assert_ne!(paths.staging_target(), other.staging_target());
            assert_ne!(paths.publish_target(), other.publish_target());
        }
    }

    #[test]
    fn invalid_roots_and_identifiers_are_rejected() {
        for root in [
            Path::new("relative"),
            Path::new("/volumes/../other"),
            Path::new("/volumes\0"),
            Path::new(OsStr::from_bytes(b"/volumes/\xff")),
        ] {
            assert!(VolumePaths::new(root, "driver", "volume", "pod").is_err());
        }

        let root = Path::new("/volumes");
        assert!(VolumePaths::new(root, "", "volume", "pod").is_err());
        assert!(VolumePaths::new(root, "driver", "", "pod").is_err());
        assert!(VolumePaths::new(root, "driver", &"é".repeat(64), "pod").is_ok());
        assert!(VolumePaths::new(root, "driver", &"é".repeat(65), "pod").is_err());
        assert!(VolumePaths::new(root, "driver", "volume", "").is_err());
    }

    #[test]
    fn both_paths_must_fit_linux_limits_before_use() {
        let short = VolumePaths::new(Path::new("/"), "driver", "volume", "pod").unwrap();
        let remaining = super::super::PATH_LIMIT - short.publish_target().len();
        let root = format!(
            "{}/{}",
            format!("/{}", "x".repeat(255)).repeat(remaining / 256),
            "x".repeat(remaining % 256 - 1),
        );
        let paths = VolumePaths::new(Path::new(&root), "driver", "volume", "pod").unwrap();
        assert_eq!(paths.publish_target().len(), 4095);
        assert!(paths.staging_target().len() < 4095);

        let err = VolumePaths::new(Path::new(&(root + "x")), "driver", "volume", "pod")
            .err()
            .unwrap();
        assert_eq!(
            err,
            CsiError::Invalid("target_path exceeds 4095 bytes".into())
        );
        let too_long = format!("/{}", "é".repeat(128));
        assert!(VolumePaths::new(Path::new(&too_long), "driver", "volume", "pod").is_err());
    }
}
