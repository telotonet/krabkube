use super::{CSI_STRING_LIMIT, CsiError, check_limited, check_path};
use krab_runtime::native::registry::sha256_hex;
use std::path::{Component, Path};

pub struct VolumePaths {
    volume_dir: String,
}

impl VolumePaths {
    pub fn new(volume_root: &Path, driver: &str, volume_id: &str) -> Result<Self, CsiError> {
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

        let driver_key = sha256_hex(driver.as_bytes());
        let volume_key = sha256_hex(volume_id.as_bytes());
        let root = root.trim_end_matches('/');
        Ok(Self {
            volume_dir: format!("{root}/.csi/{driver_key}/{volume_key}"),
        })
    }

    pub fn staging_target(&self) -> Result<String, CsiError> {
        let target = format!("{}/stage", self.volume_dir);
        check_path(&target, "staging_target_path")?;
        Ok(target)
    }

    pub fn publish_target(&self, pod_uid: &str) -> Result<String, CsiError> {
        if pod_uid.is_empty() {
            return Err(CsiError::Invalid("pod_uid is required".into()));
        }
        let pod_key = sha256_hex(pod_uid.as_bytes());
        let target = format!("{}/pods/{pod_key}/mount", self.volume_dir);
        check_path(&target, "target_path")?;
        Ok(target)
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
        let paths = VolumePaths::new(root, "driver", "volume").unwrap();
        let same_volume = VolumePaths::new(root, "driver", "volume").unwrap();
        let dir = concat!(
            "/var/lib/krab/volumes/.csi/",
            "b4def8217cadae26d4da633fd2a4e58e326cbb5d570afdc3989484da07af3579/",
            "62d7a6b1211d627650e2bf0c869b69b564e2cd74290ae1dd78ae4b5e20b0cfe7"
        );

        assert_eq!(paths.staging_target().unwrap(), format!("{dir}/stage"));
        assert_eq!(
            paths.staging_target().unwrap(),
            same_volume.staging_target().unwrap()
        );
        assert_eq!(
            paths.publish_target("pod").unwrap(),
            format!(
                "{dir}/pods/425c89ed5bb78a7623fae60fd8a6f648488168740fe82cf6ad34caa4d07aa972/mount"
            ),
        );
        assert_ne!(
            paths.publish_target("pod").unwrap(),
            same_volume.publish_target("other-pod").unwrap(),
        );
    }

    #[test]
    fn opaque_identifiers_stay_below_the_managed_root() {
        let root = Path::new("/volumes");
        let paths = VolumePaths::new(root, "/other-driver", "../volume/磁盘").unwrap();
        for path in [
            paths.staging_target().unwrap(),
            paths.publish_target("../../outside").unwrap(),
        ] {
            let relative = Path::new(&path).strip_prefix(root.join(".csi")).unwrap();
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
            let other = VolumePaths::new(root, driver, volume_id).unwrap();
            assert_ne!(
                paths.staging_target().unwrap(),
                other.staging_target().unwrap()
            );
            assert_ne!(
                paths.publish_target("pod").unwrap(),
                other.publish_target("pod").unwrap()
            );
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
            assert!(VolumePaths::new(root, "driver", "volume").is_err());
        }

        let root = Path::new("/volumes");
        assert!(VolumePaths::new(root, "", "volume").is_err());
        assert!(VolumePaths::new(root, "driver", "").is_err());
        assert!(VolumePaths::new(root, "driver", &"é".repeat(64)).is_ok());
        assert!(VolumePaths::new(root, "driver", &"é".repeat(65)).is_err());
        let paths = VolumePaths::new(root, "driver", "volume").unwrap();
        assert!(paths.publish_target("").is_err());
    }

    #[test]
    fn generated_paths_obey_the_rpc_byte_limit() {
        let paths = VolumePaths::new(Path::new("/"), "driver", "volume").unwrap();
        let publish_suffix = paths.publish_target("pod").unwrap();
        let remaining = super::super::PATH_LIMIT - publish_suffix.len();
        let root = format!("/{}", "x".repeat(remaining - 1));
        let paths = VolumePaths::new(Path::new(&root), "driver", "volume").unwrap();
        assert_eq!(
            paths.publish_target("pod").unwrap().len(),
            super::super::PATH_LIMIT,
        );

        let paths = VolumePaths::new(Path::new(&(root + "x")), "driver", "volume").unwrap();
        assert!(paths.staging_target().is_ok());
        assert!(paths.publish_target("pod").is_err());
    }
}
