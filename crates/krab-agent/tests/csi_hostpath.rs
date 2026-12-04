#![cfg(all(target_os = "linux", feature = "csi"))]

use krab_agent::csi::{
    AccessMode, MountCapability, NodeVolumes, PublishRequest, RuntimeCapability, StageRequest,
    VolumePaths, connect_driver, node_get_capabilities, node_get_info, node_publish_volume,
    node_stage_volume, node_unpublish_volume, node_unstage_volume,
};
use std::io::ErrorKind;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;
use std::time::Duration;
use tokio::net::UnixStream;

const DEADLINE: Duration = Duration::from_secs(10);
const DRIVER: &str = "hostpath.csi.k8s.io";
const VOLUME: &str = "fixture-volume";

fn mount_capability() -> MountCapability<'static> {
    MountCapability {
        fs_type: None,
        volume_mount_group: None,
        mount_flags: &[],
        access_mode: AccessMode::SingleNodeWriter,
    }
}

async fn connect(socket: &Path) -> UnixStream {
    connect_driver(socket, DEADLINE)
        .await
        .expect("connect to CSI driver")
}

#[tokio::test]
#[ignore = "requires the Linux CSI hostpath fixture"]
async fn hostpath_shared_stage_and_two_publications() {
    let dir = std::env::var_os("KRAB_CSI_FIXTURE").expect("CSI fixture directory");
    let dir = Path::new(&dir);
    let socket = dir.join("driver.sock");
    let root = dir.join("agent-volumes");
    let writer = VolumePaths::new(&root, DRIVER, VOLUME, "writer").unwrap();
    let reader = VolumePaths::new(&root, DRIVER, VOLUME, "reader").unwrap();
    let staging = writer.staging_target();
    assert_eq!(staging, reader.staging_target());
    assert!(staging.len() > 128);
    writer.prepare_targets().unwrap();
    reader.prepare_targets().unwrap();
    assert!(writer.staging_mount().unwrap().is_none());
    assert!(writer.publish_mount().unwrap().is_none());
    assert_eq!(
        node_get_info(connect(&socket).await, DEADLINE)
            .await
            .unwrap()
            .node_id,
        "krab-csi-fixture",
    );
    let capabilities = node_get_capabilities(connect(&socket).await, DEADLINE)
        .await
        .unwrap();
    assert!(capabilities.contains(&RuntimeCapability::StageTargetPath));

    let stage = StageRequest {
        volume_id: VOLUME,
        staging_target_path: staging,
        capability: mount_capability(),
    };
    for _ in 0..2 {
        node_stage_volume(connect(&socket).await, DEADLINE, &stage)
            .await
            .unwrap();
    }

    for (paths, readonly) in [(&writer, false), (&reader, true)] {
        let request = PublishRequest {
            volume_id: VOLUME,
            target_path: paths.publish_target(),
            staging_target_path: Some(staging),
            capability: mount_capability(),
            readonly,
        };
        node_publish_volume(connect(&socket).await, DEADLINE, &request)
            .await
            .unwrap();
        assert!(paths.publish_mount().unwrap().is_some());
    }

    let writer_file = Path::new(writer.publish_target()).join("from-writer");
    let reader_file = Path::new(reader.publish_target()).join("from-writer");
    std::fs::write(&writer_file, "persistent data").unwrap();
    assert_eq!(
        std::fs::read_to_string(&reader_file).unwrap(),
        "persistent data"
    );
    let write_error = std::fs::write(&reader_file, "should fail").unwrap_err();
    assert_eq!(write_error.kind(), ErrorKind::ReadOnlyFilesystem);

    node_unpublish_volume(
        connect(&socket).await,
        DEADLINE,
        VOLUME,
        writer.publish_target(),
    )
    .await
    .unwrap();
    assert!(writer.publish_mount().unwrap().is_none());
    assert!(!Path::new(writer.publish_target()).exists());
    assert_eq!(
        std::fs::read_to_string(&reader_file).unwrap(),
        "persistent data"
    );
    node_unpublish_volume(
        connect(&socket).await,
        DEADLINE,
        VOLUME,
        reader.publish_target(),
    )
    .await
    .unwrap();
    assert!(reader.publish_mount().unwrap().is_none());
    assert!(!Path::new(reader.publish_target()).exists());
    node_unstage_volume(connect(&socket).await, DEADLINE, VOLUME, staging)
        .await
        .unwrap();
}

#[tokio::test]
#[ignore = "requires the Linux CSI hostpath fixture"]
async fn rejects_unprotected_targets_and_socket_paths() {
    let dir = std::env::var_os("KRAB_CSI_FIXTURE").expect("CSI fixture directory");
    let dir = Path::new(&dir);
    let work = dir.join("unprotected");
    let outside = dir.join("outside");
    std::fs::create_dir(&outside).unwrap();
    symlink(&outside, &work).unwrap();

    let paths = VolumePaths::new(&work, DRIVER, VOLUME, "pod").unwrap();
    assert_eq!(
        paths.prepare_targets().unwrap_err().kind(),
        ErrorKind::PermissionDenied,
    );
    assert!(!outside.join(".csi").exists());

    std::fs::remove_file(&work).unwrap();
    std::fs::create_dir(&work).unwrap();
    std::fs::set_permissions(&work, std::fs::Permissions::from_mode(0o777)).unwrap();
    assert_eq!(
        paths.prepare_targets().unwrap_err().kind(),
        ErrorKind::PermissionDenied,
    );
    assert!(!work.join(".csi").exists());

    let socket_link = dir.join("driver-link.sock");
    symlink(dir.join("driver.sock"), &socket_link).unwrap();
    assert!(connect_driver(&socket_link, DEADLINE).await.is_err());
}

#[tokio::test]
#[ignore = "requires the Linux CSI hostpath fixture"]
async fn recovers_publications_and_cleans_up_only_inactive_pods() {
    let dir = std::env::var_os("KRAB_CSI_FIXTURE").expect("CSI fixture directory");
    let dir = Path::new(&dir);
    let root = dir.join("managed-volumes");
    let socket = dir.join("driver.sock");
    let open = || NodeVolumes::new(root.clone(), DRIVER.into(), socket.clone());
    let node = open().unwrap();
    assert!(open().is_err());

    let writer = node.publish(VOLUME, "writer", None, false).await.unwrap();
    let reader = node.publish(VOLUME, "reader", None, true).await.unwrap();
    std::fs::write(Path::new(&writer).join("from-writer"), "persistent data").unwrap();
    drop(node);

    let node = open().unwrap();
    assert_eq!(
        node.publish(VOLUME, "writer", None, false).await.unwrap(),
        writer
    );
    assert!(node.publish(VOLUME, "writer", None, true).await.is_err());
    node.retain(|pod| pod == "reader").await.unwrap();
    assert!(!Path::new(&writer).exists());
    assert_eq!(
        std::fs::read_to_string(Path::new(&reader).join("from-writer")).unwrap(),
        "persistent data",
    );
    drop(node);

    let node = open().unwrap();
    node.retain(|_| false).await.unwrap();
    assert!(!Path::new(&reader).exists());
    node.retain(|_| false).await.unwrap();
}

#[tokio::test]
#[ignore = "requires the Linux CSI hostpath fixture"]
async fn adopts_the_same_backing_mount_in_a_new_namespace() {
    let dir = std::env::var_os("KRAB_CSI_FIXTURE").expect("CSI fixture directory");
    let dir = Path::new(&dir);
    let root = dir.join("mount-ns-volumes");
    let socket = dir.join("driver.sock");
    let open = || NodeVolumes::new(root.clone(), DRIVER.into(), socket.clone());
    let node = open().unwrap();
    let target = node.publish(VOLUME, "pod", None, true).await.unwrap();
    let Some(parent_namespace) = std::env::var_os("KRAB_CSI_PARENT_MOUNT_NS") else {
        let namespace = std::fs::read_link("/proc/self/ns/mnt").unwrap();
        drop(node);
        let status = std::process::Command::new("unshare")
            .args(["--mount", "--propagation", "private"])
            .arg(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "adopts_the_same_backing_mount_in_a_new_namespace",
            ])
            .env("KRAB_CSI_PARENT_MOUNT_NS", namespace)
            .status()
            .unwrap();
        assert!(status.success());
        open().unwrap().retain(|_| false).await.unwrap();
        return;
    };
    assert_ne!(
        std::fs::read_link("/proc/self/ns/mnt").unwrap(),
        Path::new(&parent_namespace),
    );
    assert!(Path::new(&target).is_dir());
}

#[tokio::test]
#[ignore = "requires the Linux CSI hostpath fixture"]
async fn rejects_another_driver_at_the_configured_socket() {
    let dir = std::env::var_os("KRAB_CSI_FIXTURE").expect("CSI fixture directory");
    let dir = Path::new(&dir);
    let node = NodeVolumes::new(
        dir.join("other-driver-volumes"),
        "other.csi.example".into(),
        dir.join("driver.sock"),
    )
    .unwrap();
    let error = node.publish(VOLUME, "pod", None, false).await.unwrap_err();
    assert_eq!(
        error.to_string(),
        "CSI socket reports a different driver name"
    );
}
