use std::fs;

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
}
