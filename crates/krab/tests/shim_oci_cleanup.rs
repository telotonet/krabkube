#![cfg(target_os = "linux")]

use krab_runtime::{Runtime, native::Native};
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

const ID: &str = "krab_default_p_c";

async fn wait_for(mut condition: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !condition() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
}

async fn exercise(root: &Path, tty: bool) {
    let fake = root.join("youki-fixture");
    let runtime = || Native::new(root, &fake).unwrap();
    let native = runtime();
    let dir = root.join("containers").join(ID);
    fs::create_dir(&dir).unwrap();
    fs::write(
        dir.join("meta.json"),
        format!(
            r#"{{"id":"{ID}","image":"","image_id":"","labels":{{"krab.io/managed":"true"}},
                "created":0,"state":"created","started_at":"","finished_at":"","exit_code":0,
                "restart_count":0,"tty":{tty},"stdin":false,"pid":0,"restart":"Never",
                "aliases":[],"hostname":"","no_new_privs":false,"layers":[]}}"#
        ),
    )
    .unwrap();
    fs::write(
        &fake,
        r#"#!/bin/sh
dir="${2%/youki}/containers/krab_default_p_c"
case "$3" in
    create|run)
        [ "$3" != run ] || echo "$$" > "$8"
        echo "$$" > "$dir/oci-started"
        for attempt in $(seq 1 400); do
            if [ -e "$dir/release" ]; then
                touch "$dir/oci-finished"
                exit 0
            fi
            sleep 0.05
        done
        exit 1
        ;;
    kill)
        touch "$dir/oci-signaled"
        ;;
    delete)
        touch "$dir/delete-called"
        test -e "$dir/oci-finished"
        ;;
    *) exit 1 ;;
esac
"#,
    )
    .unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(dir.join("launch"), "").unwrap();

    let mut launcher = Command::new(env!("CARGO_BIN_EXE_krab"));
    launcher
        .args(["shim", "--youki"])
        .arg(&fake)
        .arg("--root")
        .arg(root.join("youki"))
        .arg("--bundle")
        .arg(dir.join("bundle"))
        .arg("--dir")
        .arg(&dir)
        .arg("--log")
        .arg(root.join("logs/p.log"))
        .args(["--log-max", "4096", "--id", ID])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if tty {
        launcher.arg("--tty");
    }
    assert!(launcher.status().unwrap().success());
    wait_for(|| {
        fs::read_to_string(dir.join("oci-started"))
            .is_ok_and(|pid| pid.trim().parse::<i32>().is_ok())
    })
    .await;
    let oci_record = fs::read_to_string(dir.join("oci.pid")).unwrap();
    let oci_pid = oci_record.split_whitespace().next().unwrap();
    assert_eq!(
        fs::read_to_string(dir.join("oci-started")).unwrap().trim(),
        oci_pid
    );
    let lock = fs::File::options()
        .write(true)
        .open(dir.join("oci.lock"))
        .unwrap();
    lock.try_lock().unwrap();
    lock.unlock().unwrap();
    let pid_record = fs::read_to_string(dir.join("shim.pid")).unwrap();
    let pid = pid_record.split_whitespace().next().unwrap();
    assert!(
        Command::new("kill")
            .args(["-KILL", pid])
            .status()
            .unwrap()
            .success()
    );
    wait_for(|| fs::read_link(format!("/proc/{pid}/exe")).is_err()).await;
    drop(native);

    let native = runtime();
    native.list().await.unwrap();
    wait_for(|| {
        fs::read_to_string(dir.join("meta.json"))
            .unwrap()
            .contains(r#""cleanup_pending":true"#)
            && !dir.join("launch").exists()
    })
    .await;
    assert_eq!(
        native.remove(ID, true).await.unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    assert_eq!(
        native.stop(ID, 1).await.unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    assert!(!dir.join("delete-called").exists());
    assert!(fs::read_link(format!("/proc/{oci_pid}/exe")).is_ok());
    if tty {
        assert!(dir.join("oci-signaled").exists());
    }

    fs::write(dir.join("release"), "").unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match native.stop(ID, 0).await {
                Ok(()) => break,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                Err(error) => panic!("{error}"),
            }
        }
    })
    .await
    .unwrap();
    assert!(dir.join("delete-called").exists());
    assert!(
        !fs::read_to_string(dir.join("meta.json"))
            .unwrap()
            .contains("cleanup_pending")
    );
}

#[tokio::test]
async fn recovery_waits_for_an_oci_command_that_outlives_its_shim() {
    let krab = env!("CARGO_BIN_EXE_krab");
    if std::env::var_os("KRAB_SHIM").as_deref() != Some(krab.as_ref()) {
        let status = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "recovery_waits_for_an_oci_command_that_outlives_its_shim",
            ])
            .env("KRAB_SHIM", krab)
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }

    let root = std::env::temp_dir().join(format!("krab-oci-recovery-{}", std::process::id()));
    fs::create_dir(&root).unwrap();
    exercise(&root.join("no-tty"), false).await;
    exercise(&root.join("tty"), true).await;
    fs::remove_dir_all(root).unwrap();
}
