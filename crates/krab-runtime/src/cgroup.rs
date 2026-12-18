use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use serde_json::Value;

pub const CPU_PERIOD_US: i64 = 100_000;
pub const CPU_MIN_PERIOD_US: i64 = 1_000;
pub const CPU_MAX_PERIOD_US: i64 = 1_000_000;
pub const CPU_UNLIMITED: i64 = -1;

static CFS_PERIOD_US: std::sync::atomic::AtomicI64 =
    std::sync::atomic::AtomicI64::new(CPU_PERIOD_US);

pub fn cfs_period_us() -> i64 {
    CFS_PERIOD_US.load(std::sync::atomic::Ordering::Relaxed)
}

pub fn set_cfs_period_us(period_us: i64) -> Result<(), String> {
    if !(CPU_MIN_PERIOD_US..=CPU_MAX_PERIOD_US).contains(&period_us) {
        return Err(format!(
            "must be between {} and {} microseconds",
            CPU_MIN_PERIOD_US, CPU_MAX_PERIOD_US
        ));
    }
    CFS_PERIOD_US.store(period_us, std::sync::atomic::Ordering::Relaxed);
    Ok(())
}

pub fn cpu_quota(nano_cpus: i64) -> i64 {
    cpu_quota_with_period(nano_cpus, cfs_period_us())
}

pub fn cpu_quota_with_period(nano_cpus: i64, period_us: i64) -> i64 {
    (nano_cpus.saturating_mul(period_us) / 1_000_000_000).max(1000)
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Usage {
    pub cpu_usec: u64,
    pub mem_bytes: u64,
    pub working_set_bytes: u64,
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
    let name = id.strip_prefix(crate::NAME_PREFIX)?;
    if let Some(name) = name.strip_prefix(crate::NATIVE_UID_NAME_PREFIX) {
        let (pod, container) = name.split_once('_')?;
        let digest = pod.len() == 64
            && pod
                .bytes()
                .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'));
        return (digest && crate::policy::dns_label(container))
            .then(|| format!("krab/_uid_{pod}/{container}"));
    }
    let mut it = name.splitn(3, '_');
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
    let memory = &resources["memory"];
    let memory_limit = if memory["limit"].as_i64() == Some(-1) {
        read_optional(&dir.join("memory.max"))
            .is_ok_and(|value| value.is_none_or(|actual| actual.trim() == "max"))
    } else {
        memory["limit"].as_u64().is_none_or(|limit| {
            let down = limit / page_size * page_size;
            let up = limit.saturating_add(page_size - 1) / page_size * page_size;
            read("memory.max")
                .and_then(|actual| actual.trim().parse::<u64>().ok())
                .is_some_and(|actual| actual == down || actual == up)
        })
    };
    let swap = swap_max(memory).is_none_or(|expected| {
        read_optional(&dir.join("memory.swap.max"))
            .is_ok_and(|value| value.is_none_or(|actual| actual.trim() == expected))
    });
    let cpu = &resources["cpu"];
    let quota = cpu["quota"].is_null()
        || cpu_max(cpu)
            .is_some_and(|max| read("cpu.max").is_some_and(|actual| actual.trim() == max));
    let weight = cpu["shares"].as_u64().is_none_or(|shares| {
        read("cpu.weight").and_then(|actual| actual.trim().parse::<u64>().ok())
            == Some(youki_cpu_weight(shares))
    });
    memory_limit && swap && quota && weight
}

fn youki_cpu_weight(shares: u64) -> u64 {
    let log_shares = (shares.clamp(2, 262_144) as f64).log2();
    let exponent = (log_shares * log_shares + 125.0 * log_shares) / 612.0 - 7.0 / 34.0;
    (10f64.powf(exponent).ceil() as u64).clamp(1, 10_000)
}

fn cpu_max(cpu: &Value) -> Option<String> {
    let quota = cpu["quota"].as_i64()?;
    let period = cpu["period"].as_u64()?;
    let limit = if quota == CPU_UNLIMITED {
        "max".into()
    } else {
        quota.to_string()
    };
    Some(format!("{limit} {period}"))
}

fn swap_max(memory: &Value) -> Option<&'static str> {
    match (memory["limit"].as_i64()?, memory["swap"].as_i64()?) {
        (-1, -1) => Some("max"),
        (limit, swap) if limit > 0 && limit == swap => Some("0"),
        _ => None,
    }
}

fn read_optional(path: &Path) -> io::Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn check_memory_reduction(dir: &Path, limit: u64, applied: Option<u64>) -> io::Result<()> {
    if applied.is_none_or(|applied| limit < applied) {
        let current = fs::read_to_string(dir.join("memory.current"))?;
        let usage = current.trim().parse::<u64>().map_err(io::Error::other)?;
        if usage >= limit {
            return Err(io::Error::other(format!(
                "attempting to set memory limit ({limit}) below current usage ({usage})"
            )));
        }
    }
    Ok(())
}

fn memory_resize_target(
    dir: &Path,
    memory: &Value,
    page_size: u64,
) -> io::Result<(String, Option<String>)> {
    if memory["limit"].as_i64() == Some(-1) {
        let swap = read_optional(&dir.join("memory.swap.max"))?.map(|_| "max".to_string());
        return Ok(("max".to_string(), swap));
    }
    let limit = memory["limit"]
        .as_u64()
        .filter(|&value| page_size > 0 && value >= page_size)
        .ok_or_else(|| io::Error::other("invalid memory limit for resize"))?;
    let limit = limit / page_size * page_size;
    let applied = match read_optional(&dir.join("memory.max"))?
        .map(|value| value.trim().to_owned())
        .as_deref()
    {
        None | Some("max") => None,
        Some(value) => Some(value.parse::<u64>().map_err(io::Error::other)?),
    };
    check_memory_reduction(dir, limit, applied)?;
    let swap = read_optional(&dir.join("memory.swap.max"))?
        .map(|_| -> io::Result<String> {
            let current = fs::read_to_string(dir.join("memory.swap.current"))?;
            if current.trim() != "0" {
                return Err(io::Error::other("cannot disable swap while it is in use"));
            }
            Ok("0".into())
        })
        .transpose()?;
    Ok((limit.to_string(), swap))
}

fn write_value(path: &Path, value: &str) -> io::Result<()> {
    let flags = if path.ends_with("memory.max") {
        libc::O_NONBLOCK
    } else {
        0
    };
    fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .custom_flags(flags)
        .open(path)?
        .write_all(value.as_bytes())
}

fn restore_memory_limit(dir: &Path, value: &str) -> io::Result<()> {
    let path = dir.join("memory.max");
    if let Ok(limit) = value.trim().parse::<u64>() {
        let current = fs::read_to_string(&path)?;
        check_memory_reduction(dir, limit, current.trim().parse().ok())?;
    }
    write_value(&path, value)
}

pub(crate) fn update_resources(
    dir: &Path,
    resources: &Value,
    page_size: u64,
    change_quota: bool,
    change_memory: bool,
    commit: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    let shares = resources["cpu"]["shares"]
        .as_u64()
        .ok_or_else(|| io::Error::other("missing CPU shares for update"))?;
    let weight = youki_cpu_weight(shares);
    let max = if change_quota {
        Some(
            cpu_max(&resources["cpu"])
                .ok_or_else(|| io::Error::other("missing CPU quota for update"))?,
        )
    } else {
        None
    };
    let (memory, swap) = if change_memory {
        let (limit, swap) = memory_resize_target(dir, &resources["memory"], page_size)?;
        (Some(limit), swap)
    } else {
        (None, None)
    };
    let mut previous = Vec::new();
    let result = (|| {
        for (file, value) in [
            ("cpu.weight", Some(weight.to_string())),
            ("cpu.max", max),
            ("memory.swap.max", swap),
            ("memory.max", memory),
        ] {
            if let Some(value) = value {
                let path = dir.join(file);
                let before = fs::read_to_string(&path)?;
                if before.trim() != value {
                    write_value(&path, &value)?;
                    previous.push((path, before));
                }
            }
        }
        if !matches_startup_resources(dir, resources, page_size) {
            return Err(io::Error::other(
                "cgroup resources did not match the requested update",
            ));
        }
        commit()
    })();
    if let Err(error) = result {
        let mut rollback_error = None;
        for (path, value) in previous.iter().rev() {
            let restored = if path.ends_with("memory.max") {
                restore_memory_limit(dir, value)
            } else {
                write_value(path, value)
            };
            if let Err(failure) = restored {
                rollback_error.get_or_insert(failure);
            }
        }
        if let Some(failure) = rollback_error {
            return Err(io::Error::other(format!(
                "{error}; cgroup resource rollback failed: {failure}"
            )));
        }
        return Err(error);
    }
    Ok(())
}

fn diverged(path: &Path, matches: impl FnOnce(&str) -> bool) -> io::Result<bool> {
    match fs::read_to_string(path) {
        Ok(current) => Ok(!matches(current.trim())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Err(io::Error::other(format!(
            "{} is missing from the container cgroup",
            path.display()
        ))),
        Err(error) => Err(error),
    }
}

pub(crate) fn realign_startup_resources(
    dir: &Path,
    resources: &Value,
    page_size: u64,
) -> io::Result<()> {
    if page_size == 0 {
        return Err(io::Error::other("could not read the page size"));
    }
    if let Some(shares) = resources["cpu"]["shares"].as_u64() {
        let weight = youki_cpu_weight(shares);
        let path = dir.join("cpu.weight");
        if diverged(&path, |actual| actual.parse::<u64>() == Ok(weight))? {
            fs::write(&path, weight.to_string().as_bytes())?;
        }
    }
    let memory = &resources["memory"];
    if memory["limit"].as_i64() == Some(-1) {
        let path = dir.join("memory.max");
        if read_optional(&path)?.is_some_and(|actual| actual.trim() != "max") {
            write_value(&path, "max")?;
        }
    } else if let Some(limit) = memory["limit"].as_u64() {
        let down = limit / page_size * page_size;
        let up = limit.saturating_add(page_size - 1) / page_size * page_size;
        let path = dir.join("memory.max");
        if diverged(&path, |actual| {
            actual
                .parse::<u64>()
                .is_ok_and(|actual| actual == down || actual == up)
        })? {
            restore_memory_limit(dir, &down.to_string())?;
        }
    }
    if let Some(expected) = swap_max(memory) {
        let path = dir.join("memory.swap.max");
        if read_optional(&path)?.is_some_and(|actual| actual.trim() != expected) {
            write_value(&path, expected)?;
        }
    }
    if let Some(max) = cpu_max(&resources["cpu"]) {
        let path = dir.join("cpu.max");
        if diverged(&path, |actual| actual == max)? {
            fs::write(&path, max.as_bytes())?;
        }
    }
    if matches_startup_resources(dir, resources, page_size) {
        Ok(())
    } else {
        Err(io::Error::other(
            "cgroup resources still did not match the committed startup contract",
        ))
    }
}

fn read_dir(dir: &str) -> Option<Usage> {
    let mem = fs::read_to_string(format!("{dir}/memory.current")).ok()?;
    let mem_bytes: u64 = mem.trim().parse().ok()?;
    let cpu = fs::read_to_string(format!("{dir}/cpu.stat")).ok()?;
    let cpu_usec = cpu
        .lines()
        .find_map(|l| l.strip_prefix("usage_usec "))
        .and_then(|v| v.trim().parse().ok())?;
    let inactive_file = fs::read_to_string(format!("{dir}/memory.stat"))
        .ok()
        .and_then(|stat| {
            stat.lines()
                .find_map(|line| line.strip_prefix("inactive_file "))
                .and_then(|value| value.trim().parse().ok())
        })
        .unwrap_or(0);
    Some(Usage {
        cpu_usec,
        mem_bytes,
        working_set_bytes: mem_bytes.saturating_sub(inactive_file),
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
    fn container_working_set_excludes_inactive_file_memory() {
        let root = std::env::temp_dir().join(format!(
            "krab-cgroup-working-set-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let dir = root.join("docker/test");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("cpu.stat"), "usage_usec 123\n").unwrap();
        fs::write(dir.join("memory.current"), "4096\n").unwrap();
        for (stat, expected) in [
            (None, 4096),
            (Some("file 4096\ninactive_file 1024\n"), 3072),
            (Some("inactive_file 8192\n"), 0),
            (Some("inactive_file invalid\n"), 4096),
            (Some("inactive_anon 1024\n"), 4096),
        ] {
            if let Some(stat) = stat {
                fs::write(dir.join("memory.stat"), stat).unwrap();
            }
            let usage = container_usage(root.to_str().unwrap(), "test").unwrap();
            assert_eq!(usage.cpu_usec, 123);
            assert_eq!(usage.mem_bytes, 4096);
            assert_eq!(usage.working_set_bytes, expected, "{stat:?}");
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn parses_proc_stat() {
        let s = "cpu  100 0 50 800 10 0 5 0 0 0\ncpu0 1 1 1 1\n";
        assert_eq!(parse_stat_cpu(s), Some(155));
    }

    #[test]
    fn cpu_quota_keeps_every_whole_milli() {
        assert_eq!(cpu_quota(1_001_000_000), 100_100);
        assert_eq!(cpu_quota(750_000_000), 75_000);
        assert_eq!(cpu_quota(1_000_000), 1_000);
        assert_eq!(cpu_quota(0), 1_000);
    }

    #[test]
    fn cpu_quota_scales_with_the_configured_period_like_kubelet() {
        assert_eq!(cpu_quota_with_period(1_001_000_000, 100_000), 100_100);
        assert_eq!(cpu_quota_with_period(1_001_000_000, 50_000), 50_050);
        assert_eq!(cpu_quota_with_period(2_000_000_000, 500_000), 1_000_000);
        assert_eq!(cpu_quota_with_period(500_000_000, 200_000), 100_000);
        assert_eq!(cpu_quota_with_period(1_000_000, 1_000), 1_000);
        assert_eq!(cpu_quota_with_period(50_000_000, 1_000), 1_000);
    }

    #[test]
    fn cfs_period_outside_the_kubelet_range_is_rejected() {
        for period in [0, -1, 999, 1_000_001, i64::MAX] {
            assert!(set_cfs_period_us(period).is_err());
        }
        assert_eq!(cfs_period_us(), CPU_PERIOD_US);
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
            update_resources(&dir, &resources, 4096, false, false, || {
                assert_eq!(read().trim(), "80");
                Err(io::Error::other("metadata disk full"))
            })
            .is_err()
        );
        assert_eq!(read().trim(), "17");

        fs::write(dir.join("cpu.max"), "max 100000\n").unwrap();
        assert!(
            update_resources(&dir, &resources, 4096, false, false, || panic!(
                "metadata committed before checking quota"
            ))
            .is_err()
        );
        assert_eq!(read().trim(), "17");

        fs::write(dir.join("cpu.max"), "50000 100000\n").unwrap();
        update_resources(&dir, &resources, 4096, false, false, || Ok(())).unwrap();
        assert_eq!(read().trim(), "80");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn cpu_quota_and_weight_commit_together_and_recover_an_unlimited_quota() {
        let dir = std::env::temp_dir().join(format!(
            "krab-cgroup-quota-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&dir).unwrap();
        let old = serde_json::json!({"cpu": {
            "shares": 102, "quota": CPU_UNLIMITED, "period": CPU_PERIOD_US
        }});
        let new = serde_json::json!({"cpu": {
            "shares": 768, "quota": 75000, "period": CPU_PERIOD_US
        }});
        fs::write(dir.join("cpu.weight"), "17\n").unwrap();
        fs::write(dir.join("cpu.max"), "max 100000\n").unwrap();

        assert!(
            update_resources(&dir, &new, 4096, true, false, || {
                assert!(matches_startup_resources(&dir, &new, 4096));
                Err(io::Error::other("metadata disk full"))
            })
            .is_err()
        );
        assert!(matches_startup_resources(&dir, &old, 4096));

        update_resources(&dir, &new, 4096, true, false, || Ok(())).unwrap();
        assert!(!matches_startup_resources(&dir, &old, 4096));
        realign_startup_resources(&dir, &old, 4096).unwrap();
        assert!(matches_startup_resources(&dir, &old, 4096));
        update_resources(&dir, &new, 4096, true, false, || Ok(())).unwrap();
        update_resources(&dir, &old, 4096, true, false, || Ok(())).unwrap();
        assert!(matches_startup_resources(&dir, &old, 4096));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn clearing_a_memory_limit_raises_it_to_unlimited() {
        let dir = std::env::temp_dir().join(format!(
            "krab-cgroup-memory-clear-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("cpu.weight"), "80\n").unwrap();
        fs::write(dir.join("memory.current"), "4096\n").unwrap();
        fs::write(dir.join("memory.max"), "16777216\n").unwrap();
        fs::write(dir.join("memory.swap.current"), "0\n").unwrap();
        fs::write(dir.join("memory.swap.max"), "0\n").unwrap();
        let old = serde_json::json!({"cpu": {"shares": 768}, "memory": {
            "limit": 16 * 1024 * 1024 + 128, "swap": 16 * 1024 * 1024 + 128
        }});
        let cleared =
            serde_json::json!({"cpu": {"shares": 768}, "memory": {"limit": -1, "swap": -1}});
        assert!(
            update_resources(&dir, &cleared, 4096, false, true, || {
                assert!(matches_startup_resources(&dir, &cleared, 4096));
                Err(io::Error::other("metadata disk full"))
            })
            .is_err()
        );
        assert!(matches_startup_resources(&dir, &old, 4096));
        assert_eq!(
            fs::read_to_string(dir.join("memory.max")).unwrap().trim(),
            "16777216"
        );
        assert_eq!(
            fs::read_to_string(dir.join("memory.swap.max"))
                .unwrap()
                .trim(),
            "0"
        );

        update_resources(&dir, &cleared, 4096, false, true, || Ok(())).unwrap();
        assert_eq!(
            fs::read_to_string(dir.join("memory.max")).unwrap().trim(),
            "max"
        );
        assert_eq!(
            fs::read_to_string(dir.join("memory.swap.max"))
                .unwrap()
                .trim(),
            "max"
        );
        assert!(matches_startup_resources(&dir, &cleared, 4096));

        fs::remove_file(dir.join("memory.swap.max")).unwrap();
        fs::write(dir.join("memory.max"), "52428800\n").unwrap();
        update_resources(&dir, &cleared, 4096, false, true, || Ok(())).unwrap();
        assert_eq!(
            fs::read_to_string(dir.join("memory.max")).unwrap().trim(),
            "max"
        );
        assert!(!dir.join("memory.swap.max").exists());
        assert!(matches_startup_resources(&dir, &cleared, 4096));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn memory_limit_admission_and_rollback_preserve_the_old_unlimited_contract() {
        let dir = std::env::temp_dir().join(format!(
            "krab-cgroup-memory-resize-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("cpu.weight"), "17\n").unwrap();
        fs::write(dir.join("memory.current"), "16777216\n").unwrap();
        fs::write(dir.join("memory.max"), "max\n").unwrap();
        fs::write(dir.join("memory.swap.current"), "0\n").unwrap();
        fs::write(dir.join("memory.swap.max"), "max\n").unwrap();
        let old = serde_json::json!({"cpu": {"shares": 102}, "memory":{"limit": -1,"swap":-1}});
        let new = serde_json::json!({"cpu": {"shares": 768}, "memory":{
            "limit": 16 * 1024 * 1024 + 128, "swap": 16 * 1024 * 1024 + 128
        }});
        let must_not_commit = || panic!("an unsafe memory limit reached the checkpoint");
        assert!(update_resources(&dir, &new, 4096, false, true, must_not_commit).is_err());
        assert!(matches_startup_resources(&dir, &old, 4096));
        fs::write(dir.join("memory.current"), "4096\n").unwrap();
        fs::write(dir.join("memory.swap.current"), "4096\n").unwrap();
        assert!(update_resources(&dir, &new, 4096, false, true, must_not_commit).is_err());
        assert!(matches_startup_resources(&dir, &old, 4096));

        fs::write(dir.join("memory.swap.current"), "0\n").unwrap();
        let memory_max = dir.join("memory.max");
        fs::remove_file(&memory_max).unwrap();
        let error = update_resources(&dir, &new, 4096, false, true, must_not_commit).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert_eq!(fs::read_to_string(dir.join("cpu.weight")).unwrap(), "17\n");
        assert_eq!(
            fs::read_to_string(dir.join("memory.swap.max")).unwrap(),
            "max\n"
        );
        fs::write(&memory_max, "max\n").unwrap();

        assert!(
            update_resources(&dir, &new, 4096, false, true, || {
                assert!(matches_startup_resources(&dir, &new, 4096));
                Err(io::Error::other("metadata disk full"))
            })
            .is_err()
        );
        assert!(matches_startup_resources(&dir, &old, 4096));
        update_resources(&dir, &new, 4096, false, true, || Ok(())).unwrap();
        assert!(matches_startup_resources(&dir, &new, 4096));

        let swap_max = dir.join("memory.swap.max");
        fs::write(&swap_max, "max\n").unwrap();
        let error = update_resources(&dir, &new, 4096, false, false, || {
            panic!("resources committed with a mismatched swap limit")
        })
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "cgroup resources did not match the requested update"
        );
        assert!(!matches_startup_resources(&dir, &new, 4096));

        fs::write(&swap_max, "0\n").unwrap();
        realign_startup_resources(&dir, &old, 4096).unwrap();
        assert!(matches_startup_resources(&dir, &old, 4096));
        fs::write(&swap_max, "0\n").unwrap();
        assert!(!matches_startup_resources(&dir, &old, 4096));

        fs::remove_file(swap_max).unwrap();
        fs::remove_file(dir.join("memory.swap.current")).unwrap();
        assert!(matches_startup_resources(&dir, &old, 4096));
        update_resources(&dir, &new, 4096, false, true, || Ok(())).unwrap();
        assert!(matches_startup_resources(&dir, &new, 4096));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn changing_an_applied_memory_limit_gates_only_the_way_down() {
        let dir = std::env::temp_dir().join(format!(
            "krab-cgroup-memory-round-trip-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("cpu.weight"), "17\n").unwrap();
        fs::write(dir.join("memory.max"), "52428800\n").unwrap();
        fs::write(dir.join("memory.current"), "31457280\n").unwrap();
        let with_limit =
            |limit: u64| serde_json::json!({"cpu": {"shares": 102}, "memory": {"limit": limit}});
        let read_max = || {
            fs::read_to_string(dir.join("memory.max"))
                .unwrap()
                .trim()
                .to_owned()
        };

        update_resources(
            &dir,
            &with_limit(70 * 1024 * 1024),
            4096,
            false,
            true,
            || Ok(()),
        )
        .unwrap();
        assert_eq!(read_max(), "73400320");
        assert!(matches_startup_resources(
            &dir,
            &with_limit(70 * 1024 * 1024),
            4096
        ));

        fs::write(dir.join("memory.current"), "73400320\n").unwrap();
        update_resources(
            &dir,
            &with_limit(70 * 1024 * 1024 + 512),
            4096,
            false,
            true,
            || Ok(()),
        )
        .unwrap();
        assert_eq!(read_max(), "73400320");

        let refused = || panic!("a refused shrink reached the checkpoint");
        let message = update_resources(
            &dir,
            &with_limit(50 * 1024 * 1024),
            4096,
            false,
            true,
            refused,
        )
        .expect_err("a limit below usage must not be written")
        .to_string();
        assert_eq!(
            message,
            "attempting to set memory limit (52428800) below current usage (73400320)"
        );
        assert_eq!(read_max(), "73400320");

        fs::write(dir.join("memory.current"), "41943040\n").unwrap();
        update_resources(
            &dir,
            &with_limit(50 * 1024 * 1024),
            4096,
            false,
            true,
            || Ok(()),
        )
        .unwrap();
        assert_eq!(read_max(), "52428800");
        assert!(matches_startup_resources(
            &dir,
            &with_limit(50 * 1024 * 1024),
            4096
        ));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn recovery_waits_to_restore_a_memory_limit_below_current_usage() {
        let dir = std::env::temp_dir().join(format!(
            "krab-cgroup-memory-recovery-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&dir).unwrap();
        let weight = dir.join("cpu.weight");
        let memory_max = dir.join("memory.max");
        let memory_current = dir.join("memory.current");
        fs::write(&weight, "17\n").unwrap();
        fs::write(&memory_max, "52428800\n").unwrap();
        fs::write(&memory_current, "41943040\n").unwrap();
        let old = serde_json::json!({"cpu": {"shares": 102}, "memory": {"limit": 52428800}});
        let new = serde_json::json!({"cpu": {"shares": 1024}, "memory": {"limit": 73400320}});

        let error = update_resources(&dir, &new, 4096, false, true, || {
            assert!(matches_startup_resources(&dir, &new, 4096));
            fs::write(&memory_current, "62914560\n").unwrap();
            Err(io::Error::other("metadata disk full"))
        })
        .unwrap_err();
        let refused = "attempting to set memory limit (52428800) below current usage (62914560)";
        assert_eq!(
            error.to_string(),
            format!("metadata disk full; cgroup resource rollback failed: {refused}")
        );
        assert_eq!(fs::read_to_string(&weight).unwrap(), "17\n");
        assert_eq!(fs::read_to_string(&memory_max).unwrap(), "73400320");
        assert!(!matches_startup_resources(&dir, &old, 4096));

        let error = realign_startup_resources(&dir, &old, 4096).unwrap_err();
        assert_eq!(error.to_string(), refused);
        assert_eq!(fs::read_to_string(&memory_max).unwrap(), "73400320");

        fs::write(&memory_current, "41943040\n").unwrap();
        realign_startup_resources(&dir, &old, 4096).unwrap();
        assert!(matches_startup_resources(&dir, &old, 4096));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn realign_startup_resources_repairs_the_whole_committed_contract() {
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
        let resources = serde_json::json!({
            "memory": {"limit": 16 * 1024 * 1024 + 128},
            "cpu": {"shares": 102, "quota": 50000, "period": 100000},
        });

        assert!(realign_startup_resources(&dir, &resources, 4096).is_err());
        assert!(!weight.exists());

        // A committed file the cgroup does not have is refused, never created:
        // each file has its own leg (a hand-rolled "write then read back"
        // would create it and silently pass). Repairing the files checked
        // before the missing one may already have happened when it is refused.
        fs::write(&weight, "17\n").unwrap();
        assert!(realign_startup_resources(&dir, &resources, 4096).is_err());
        assert!(!dir.join("memory.max").exists());
        assert!(!dir.join("cpu.max").exists());
        fs::write(dir.join("memory.max"), "16777216\n").unwrap();
        assert!(realign_startup_resources(&dir, &resources, 4096).is_err());
        assert!(!dir.join("cpu.max").exists());

        fs::write(dir.join("cpu.max"), "50000 100000\n").unwrap();
        realign_startup_resources(&dir, &resources, 4096).unwrap();
        assert_eq!(fs::read_to_string(&weight).unwrap().trim(), "17");
        assert_eq!(
            fs::read_to_string(dir.join("memory.max")).unwrap().trim(),
            "16777216"
        );

        fs::write(&weight, "80\n").unwrap();
        fs::write(dir.join("memory.max"), "1\n").unwrap();
        fs::write(dir.join("cpu.max"), "1 2\n").unwrap();
        realign_startup_resources(&dir, &resources, 4096).unwrap();
        assert_eq!(fs::read_to_string(&weight).unwrap().trim(), "17");
        assert_eq!(
            fs::read_to_string(dir.join("memory.max")).unwrap().trim(),
            "16777216"
        );
        assert_eq!(
            fs::read_to_string(dir.join("cpu.max")).unwrap().trim(),
            "50000 100000"
        );

        fs::write(&weight, "not-a-weight\n").unwrap();
        realign_startup_resources(&dir, &resources, 4096).unwrap();
        assert_eq!(fs::read_to_string(&weight).unwrap().trim(), "17");

        fs::remove_dir_all(&dir).unwrap();
        assert!(realign_startup_resources(&dir, &resources, 4096).is_err());
    }

    #[test]
    fn native_cgroup_path_only_accepts_ids_naming_a_managed_cgroup() {
        assert_eq!(
            native_cgroup_path("krab_default_web_nginx").as_deref(),
            Some("krab/default_web/nginx")
        );
        for bad in [
            "",                             // no prefix at all
            "docker_deadbeef",              // not a native id
            "krab_default_web",             // no container part
            "krab__web_nginx",              // empty namespace
            "krab_default__nginx",          // empty pod
            "krab_._web_nginx",             // "." component
            "krab_.._web_nginx",            // parent directory
            "krab_default_.._nginx",        // parent directory, later part
            "krab_default_web_Nginx",       // uppercase
            "krab_default_web_ng inx",      // whitespace
            "krab_default_web_ng/inx",      // path separator
            "krab_default_web_ng\\b_nginx", // backslash
        ] {
            assert_eq!(native_cgroup_path(bad), None, "must reject {bad:?}");
        }
        // A container part with further underscores splits short of the id:
        // the third splitn part would carry '_' and is rejected.
        assert_eq!(native_cgroup_path("krab_default_web_ng_b"), None);
    }

    #[test]
    fn new_native_ids_use_pod_identity_and_share_a_cgroup_parent() {
        use crate::native_container_name;

        let id = native_container_name("default", "web", "pod-uid", "app");
        assert_eq!(
            id,
            "krab_uid__8890890fc522246f95431785de08cdf08052bb7e67e36f59d8847ecd652f51ef_app"
        );
        let cgroup = native_cgroup_path(&id).unwrap();
        let sidecar = native_cgroup_path(&native_container_name(
            "default", "web", "pod-uid", "sidecar",
        ))
        .unwrap();
        assert_eq!(Path::new(&cgroup).parent(), Path::new(&sidecar).parent());
        for (ns, pod, uid) in [
            ("other", "web", "pod-uid"),
            ("default", "other", "pod-uid"),
            ("default", "web", "replacement-uid"),
        ] {
            assert_ne!(id, native_container_name(ns, pod, uid, "app"));
        }
        let long = native_container_name(&"n".repeat(63), &"p".repeat(253), "uid", &"c".repeat(63));
        assert_eq!(long.len(), 138);
        assert!(native_cgroup_path(&long).is_some());
    }

    #[test]
    fn uid_container_ids_group_by_pod_digest() {
        let pod = "a".repeat(64);
        let replacement = "b".repeat(64);
        for (pod, container) in [(&pod, "app"), (&pod, "sidecar"), (&replacement, "app")] {
            assert_eq!(
                native_cgroup_path(&format!("krab_uid__{pod}_{container}")),
                Some(format!("krab/_uid_{pod}/{container}"))
            );
        }
        for bad in [
            format!("krab_uid__{}_app", "a".repeat(63)),
            format!("krab_uid__{}_app", "A".repeat(64)),
            format!("krab_uid__{}_app", "g".repeat(64)),
            format!("krab_uid__{pod}_"),
            format!("krab_uid__{pod}_.."),
            format!("krab_uid__{pod}_../app"),
            format!("krab_uid__{pod}_app_extra"),
            format!("krab_uid__{pod}_{}", "c".repeat(64)),
        ] {
            assert_eq!(native_cgroup_path(&bad), None, "must reject {bad:?}");
        }
        assert_eq!(
            native_cgroup_path("krab_uid_web_app").as_deref(),
            Some("krab/uid_web/app")
        );
    }
}
