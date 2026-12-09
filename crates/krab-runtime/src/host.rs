use std::fs;

#[derive(Clone, Debug, Default)]
pub struct HostInfo {
    pub hostname: String,
    pub os_image: String,
    pub kernel: String,
    pub arch: &'static str,
    pub cpus: u64,
    pub mem_total_kib: u64,
    pub nodefs_total_kib: u64,
    pub machine_id: String,
    pub boot_id: String,
}

pub fn host_info() -> HostInfo {
    let hostname = fs::read_to_string("/etc/hostname")
        .map(|s| s.trim().to_string())
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| std::env::var("HOSTNAME").ok())
        .unwrap_or_else(|| "krab-node".into());
    let os_image = fs::read_to_string("/etc/os-release")
        .ok()
        .and_then(|s| {
            s.lines()
                .find_map(|l| l.strip_prefix("PRETTY_NAME="))
                .map(|v| v.trim_matches('"').to_string())
        })
        .unwrap_or_else(|| std::env::consts::OS.to_string());
    let kernel = fs::read_to_string("/proc/sys/kernel/osrelease")
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    let arch = match std::env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "amd64",
        o => o,
    };
    let cpus = std::thread::available_parallelism()
        .map(|n| n.get() as u64)
        .unwrap_or(1);
    HostInfo {
        hostname: sanitize(&hostname),
        os_image,
        kernel,
        arch,
        cpus,
        mem_total_kib: meminfo().0,
        nodefs_total_kib: ["/var/lib", "/"]
            .iter()
            .find_map(|p| disk_total_bytes(p))
            .map(|b| b / 1024)
            .unwrap_or(0),
        machine_id: fs::read_to_string("/etc/machine-id")
            .map(|s| s.trim().to_string())
            .unwrap_or_default(),
        boot_id: fs::read_to_string("/proc/sys/kernel/random/boot_id")
            .map(|s| s.trim().to_string())
            .unwrap_or_default(),
    }
}

pub fn sanitize(s: &str) -> String {
    let out: String = s
        .to_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '.' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let t = out.trim_matches(|c| c == '-' || c == '.');
    if t.is_empty() {
        "unnamed".into()
    } else {
        t.chars().take(63).collect()
    }
}

pub fn meminfo() -> (u64, u64) {
    let s = fs::read_to_string("/proc/meminfo").unwrap_or_default();
    let get = |k: &str| {
        s.lines()
            .find_map(|l| l.strip_prefix(k))
            .and_then(|v| {
                v.trim_start_matches(':')
                    .split_whitespace()
                    .next()
                    .and_then(|x| x.parse::<u64>().ok())
            })
            .unwrap_or(0)
    };
    (get("MemTotal"), get("MemAvailable"))
}

/// Memory capacity in bytes as published in `node.Status.Capacity.memory`: the
/// same cached `MemTotal` the agent reports, so QoS math matches what a
/// controller sees on the Node object.
pub fn mem_capacity_bytes() -> i64 {
    static KI: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *KI.get_or_init(|| meminfo().0) as i64 * 1024
}

pub fn disk_free_percent(path: &str) -> Option<u64> {
    let c = std::ffi::CString::new(path).ok()?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 || st.f_blocks == 0 {
        return None;
    }
    Some(st.f_bavail as u64 * 100 / st.f_blocks as u64)
}

pub fn disk_total_bytes(path: &str) -> Option<u64> {
    let c = std::ffi::CString::new(path).ok()?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 || st.f_blocks == 0 || st.f_frsize == 0 {
        return None;
    }
    Some(st.f_blocks as u64 * st.f_frsize as u64)
}

pub struct FsStats {
    pub capacity_bytes: u64,
    pub available_bytes: u64,
    pub used_bytes: u64,
    pub inodes: u64,
    pub inodes_free: u64,
}

pub fn fs_stats(path: &str) -> Option<FsStats> {
    let c = std::ffi::CString::new(path).ok()?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 || st.f_blocks == 0 || st.f_frsize == 0 {
        return None;
    }
    let bs = st.f_frsize as u64;
    let blocks = st.f_blocks as u64;
    let free = st.f_bfree as u64;
    Some(FsStats {
        capacity_bytes: blocks * bs,
        available_bytes: st.f_bavail as u64 * bs,
        used_bytes: blocks.saturating_sub(free) * bs,
        inodes: st.f_files as u64,
        inodes_free: st.f_ffree as u64,
    })
}

pub fn threads_used_percent() -> Option<u64> {
    let total: u64 = fs::read_to_string("/proc/loadavg")
        .ok()?
        .split_whitespace()
        .nth(3)?
        .split('/')
        .nth(1)?
        .parse()
        .ok()?;
    let max: u64 = fs::read_to_string("/proc/sys/kernel/pid_max")
        .ok()?
        .trim()
        .parse()
        .ok()?;
    (max > 0).then(|| total * 100 / max)
}

pub fn cpu_busy_ticks() -> Option<u64> {
    crate::cgroup::parse_stat_cpu(&fs::read_to_string("/proc/stat").ok()?)
}

pub fn rss_kib() -> u64 {
    fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find_map(|l| l.strip_prefix("VmRSS:"))
                .and_then(|v| v.split_whitespace().next().and_then(|x| x.parse().ok()))
        })
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fs_stats_reads_a_real_filesystem() {
        let st = fs_stats(std::env::temp_dir().to_str().unwrap()).unwrap();
        assert!(st.capacity_bytes > 0);
        assert!(st.available_bytes <= st.capacity_bytes);
        assert!(st.used_bytes <= st.capacity_bytes);
    }

    #[test]
    fn fs_stats_rejects_a_missing_path() {
        assert!(fs_stats("/nonexistent-krab-fs-stats").is_none());
    }
}
