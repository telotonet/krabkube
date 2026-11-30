use krab_store::MemStore;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn writer_bin() -> PathBuf {
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let out = Command::new(cargo)
        .args([
            "build",
            "--example",
            "crash_writer",
            "-p",
            "krab-store",
            "--message-format=json",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| l.contains("crash_writer"))
        .find_map(|l| {
            let i = l.find("\"executable\":\"")? + "\"executable\":\"".len();
            let rest = &l[i..];
            Some(PathBuf::from(&rest[..rest.find('"')?]))
        })
        .expect("crash_writer executable")
}

fn run(mode: &str, iterations: usize, strict: bool) {
    let dir = std::env::temp_dir().join(format!("krab-kill9-{mode}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("store.redb");
    let mut seed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .subsec_nanos() as u64;
    static WRITER: OnceLock<PathBuf> = OnceLock::new();
    let bin = WRITER.get_or_init(writer_bin);
    let mut prev_rev = 1;
    for _ in 0..iterations {
        let mut child = Command::new(bin)
            .arg(&path)
            .arg(mode)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let first = lines.next().unwrap_or_else(|| {
            panic!(
                "crash_writer exited before starting {mode}: {:?}",
                child.wait()
            );
        });
        let mut confirmed: u64 = first.unwrap().parse().unwrap();
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let delay = 5 + (seed >> 33) % 120;
        let reader = std::thread::spawn(move || {
            for l in lines.map_while(Result::ok) {
                if let Ok(r) = l.parse::<u64>() {
                    confirmed = r;
                }
            }
            confirmed
        });
        std::thread::sleep(Duration::from_millis(delay));
        child.kill().unwrap();
        child.wait().unwrap();
        let confirmed = reader.join().unwrap();

        let s = MemStore::open(&path, 1 << 20, 16).unwrap();
        let rev = s.rev();
        if strict {
            assert!(
                rev >= confirmed,
                "lost confirmed rev {confirmed}, have {rev}"
            );
        }
        assert!(rev >= prev_rev);
        let items = s.list("k").items;
        assert_eq!(items.len() as u64, rev - 1, "hole or extra key");
        for r in 2..=rev {
            let v = s.get(&format!("k{}", r - 2)).expect("missing key");
            assert!(v.starts_with(format!("{r}:").as_bytes()), "corrupt value");
        }
        prev_rev = rev;
    }
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn kill9_immediate_30() {
    run("immediate", 30, true);
}

#[test]
fn kill9_eventual_10() {
    run("eventual", 10, false);
}
