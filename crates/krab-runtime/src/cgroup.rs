use std::fs;
use std::io::{self, Write};
use std::path::Path;

use serde_json::Value;

#[derive(Clone, Copy, Debug, Default)]
pub struct Usage {
    pub cpu_usec: u64,
    pub mem_bytes: u64,
}

pub fn container_usage(root: &str, id: &str) -> Option<Usage> {
    let mut candidates = vec![
        format!("{root}/system.slice/docker-{id}.scope"),
        format!("{root}/docker/{id}"),
        format!("{root}/kubepods.slice/docker-{id}.scope"),
    ];
    if let Some(p) = native_cgroup_path(id) {
        candidates.push(format!("{root}/{p}"));
    }
    candidates.iter().find_map(|dir| read_dir(dir))
}

pub fn native_cgroup_path(id: &str) -> Option<String> {
    let mut it = id.strip_prefix(crate::NAME_PREFIX)?.splitn(3, '_');
    let (ns, pod, c) = (it.next()?, it.next()?, it.next()?);
    let ok = |s: &str| {
        !s.is_empty()
            && s != "."
            && s != ".."
            && s.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'.'))
    };
    (ok(ns) && ok(pod) && ok(c)).then(|| format!("krab/{ns}_{pod}/{c}"))
}

pub(crate) fn matches_startup_resources(dir: &Path, resources: &Value, page_size: u64) -> bool {
    if page_size == 0 || !dir.is_dir() || !resources.is_object() {
        return false;
    }
    let read = |file: &str| fs::read_to_string(dir.join(file)).ok();
    let memory = resources["memory"]["limit"].as_u64().is_none_or(|limit| {
        let down = limit / page_size * page_size;
        let up = limit.saturating_add(page_size - 1) / page_size * page_size;
        read("memory.max")
            .and_then(|actual| actual.trim().parse::<u64>().ok())
            .is_some_and(|actual| actual == down || actual == up)
    });
    let cpu = &resources["cpu"];
    let quota = cpu["quota"].as_u64().is_none_or(|quota| {
        read("cpu.max").is_some_and(|actual| {
            let mut fields = actual.split_whitespace();
            fields.next().and_then(|value| value.parse::<u64>().ok()) == Some(quota)
                && fields.next().and_then(|value| value.parse::<u64>().ok())
                    == cpu["period"].as_u64()
        })
    });
    let weight = cpu["shares"].as_u64().is_none_or(|shares| {
        read("cpu.weight").and_then(|actual| actual.trim().parse::<u64>().ok())
            == Some(youki_cpu_weight(shares))
    });
    memory && quota && weight
}

fn youki_cpu_weight(shares: u64) -> u64 {
    let log_shares = (shares.clamp(2, 262_144) as f64).log2();
    let exponent = (log_shares * log_shares + 125.0 * log_shares) / 612.0 - 7.0 / 34.0;
    (10f64.powf(exponent).ceil() as u64).clamp(1, 10_000)
}

pub(crate) fn update_cpu_weight(
    dir: &Path,
    resources: &Value,
    page_size: u64,
    commit: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    let shares = resources["cpu"]["shares"]
        .as_u64()
        .ok_or_else(|| io::Error::other("missing CPU shares for update"))?;
    let weight = youki_cpu_weight(shares);
    let path = dir.join("cpu.weight");
    let previous = fs::read_to_string(&path)?;
    let changed = previous.trim().parse::<u64>().map_err(io::Error::other)? != weight;
    let write = |bytes: &[u8]| {
        fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(&path)?
            .write_all(bytes)
    };
    if changed {
        write(weight.to_string().as_bytes())?;
    }
    let result = if matches_startup_resources(dir, resources, page_size) {
        commit()
    } else {
        Err(io::Error::other(
            "cgroup resources did not match the requested update",
        ))
    };
    if let Err(error) = result {
        if changed {
            write(previous.as_bytes()).map_err(|rollback| {
                io::Error::other(format!("{error}; CPU weight rollback failed: {rollback}"))
            })?;
        }
        return Err(error);
    }
    Ok(())
}

pub(crate) fn realign_cpu_weight(dir: &Path, shares: u64) -> io::Result<()> {
    let weight = youki_cpu_weight(shares);
    let path = dir.join("cpu.weight");
    match fs::read_to_string(&path) {
        Ok(current) if current.trim().parse::<u64>() == Ok(weight) => return Ok(()),
        Ok(_) => {}
        Err(error) => return Err(error),
    }
    fs::write(&path, weight.to_string().as_bytes())?;
    let committed: u64 = fs::read_to_string(&path)
        .map_err(io::Error::other)?
        .trim()
        .parse()
        .map_err(io::Error::other)?;
    if committed != weight {
        return Err(io::Error::other(
            "cgroup CPU weight did not match the committed shares",
        ));
    }
    Ok(())
}

fn read_dir(dir: &str) -> Option<Usage> {
    let mem = fs::read_to_string(format!("{dir}/memory.current")).ok()?;
    let cpu = fs::read_to_string(format!("{dir}/cpu.stat")).ok()?;
    let cpu_usec = cpu
        .lines()
        .find_map(|l| l.strip_prefix("usage_usec "))
        .and_then(|v| v.trim().parse().ok())?;
    Some(Usage {
        cpu_usec,
        mem_bytes: mem.trim().parse().ok()?,
    })
}

pub fn parse_stat_cpu(stat: &str) -> Option<u64> {
    let line = stat.lines().next()?;
    let mut it = line.split_whitespace();
    if it.next()? != "cpu" {
        return None;
    }
    let v: Vec<u64> = it.filter_map(|x| x.parse().ok()).collect();
    if v.len() < 4 {
        return None;
    }
    let busy = v[0]
        + v[1]
        + v[2]
        + v.get(5).copied().unwrap_or(0)
        + v.get(6).copied().unwrap_or(0)
        + v.get(7).copied().unwrap_or(0);
    Some(busy)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_proc_stat() {
        let s = "cpu  100 0 50 800 10 0 5 0 0 0\ncpu0 1 1 1 1\n";
        assert_eq!(parse_stat_cpu(s), Some(155));
    }

    #[test]
    fn startup_verification_requires_the_actual_limits_and_weight() {
        let dir = std::env::temp_dir().join(format!(
            "krab-cgroup-status-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&dir).unwrap();
        let path = dir.as_path();
        let resources = serde_json::json!({
            "memory": {"limit": 16 * 1024 * 1024 + 128},
            "cpu": {"shares": 102, "quota": 50000, "period": 100000},
        });
        fs::write(path.join("memory.max"), "16777216\n").unwrap();
        fs::write(path.join("cpu.max"), "50000 100000\n").unwrap();
        fs::write(path.join("cpu.weight"), "17\n").unwrap();
        assert!(matches_startup_resources(path, &resources, 4096));
        fs::write(path.join("memory.max"), "16781312\n").unwrap();
        assert!(matches_startup_resources(path, &resources, 4096));
        fs::write(path.join("memory.max"), "16785408\n").unwrap();
        assert!(!matches_startup_resources(path, &resources, 4096));
        fs::write(path.join("memory.max"), "16773120\n").unwrap();
        assert!(!matches_startup_resources(path, &resources, 4096));
        fs::write(path.join("memory.max"), "16777217\n").unwrap();
        assert!(!matches_startup_resources(path, &resources, 4096));
        fs::write(path.join("memory.max"), "16781311\n").unwrap();
        assert!(!matches_startup_resources(path, &resources, 4096));
        fs::write(path.join("memory.max"), "16777216\n").unwrap();
        fs::write(path.join("cpu.weight"), "80\n").unwrap();
        assert!(!matches_startup_resources(path, &resources, 4096));
        fs::write(path.join("cpu.weight"), "17\n").unwrap();
        fs::write(path.join("cpu.max"), "max 100000\n").unwrap();
        assert!(!matches_startup_resources(path, &resources, 4096));
        fs::write(path.join("cpu.max"), "50000 100000\n").unwrap();
        fs::write(path.join("memory.max"), "max\n").unwrap();
        assert!(!matches_startup_resources(path, &resources, 4096));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn cpu_weight_update_commits_only_after_readback_and_rolls_back_on_error() {
        let dir = std::env::temp_dir().join(format!(
            "krab-cgroup-resize-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&dir).unwrap();
        let weight = dir.join("cpu.weight");
        fs::write(&weight, "17\n").unwrap();
        fs::write(dir.join("cpu.max"), "50000 100000\n").unwrap();
        let resources =
            serde_json::json!({"cpu": {"shares": 768, "quota": 50000, "period": 100000}});
        let read = || fs::read_to_string(&weight).unwrap();

        assert!(
            update_cpu_weight(&dir, &resources, 4096, || {
                assert_eq!(read().trim(), "80");
                Err(io::Error::other("metadata disk full"))
            })
            .is_err()
        );
        assert_eq!(read().trim(), "17");

        fs::write(dir.join("cpu.max"), "max 100000\n").unwrap();
        assert!(
            update_cpu_weight(&dir, &resources, 4096, || panic!(
                "metadata committed before checking quota"
            ))
            .is_err()
        );
        assert_eq!(read().trim(), "17");

        fs::write(dir.join("cpu.max"), "50000 100000\n").unwrap();
        update_cpu_weight(&dir, &resources, 4096, || Ok(())).unwrap();
        assert_eq!(read().trim(), "80");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn cpu_weight_realign_writes_the_committed_shares_once() {
        let dir = std::env::temp_dir().join(format!(
            "krab-cgroup-realign-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&dir).unwrap();
        let weight = dir.join("cpu.weight");

        assert!(realign_cpu_weight(&dir, 102).is_err());
        assert!(!weight.exists());

        fs::write(&weight, "80\n").unwrap();
        realign_cpu_weight(&dir, 102).unwrap();
        assert_eq!(fs::read_to_string(&weight).unwrap().trim(), "17");

        realign_cpu_weight(&dir, 102).unwrap();
        assert_eq!(fs::read_to_string(&weight).unwrap().trim(), "17");

        fs::write(&weight, "not-a-weight\n").unwrap();
        realign_cpu_weight(&dir, 102).unwrap();
        assert_eq!(fs::read_to_string(&weight).unwrap().trim(), "17");

        fs::remove_dir_all(&dir).unwrap();
        assert!(realign_cpu_weight(&dir, 102).is_err());
    }
}
