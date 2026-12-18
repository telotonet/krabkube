#[path = "ipam6.rs"]
mod ipam6;

use crate::PortSpec;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::io::{self, Write};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, UdpSocket};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use tokio::net::{TcpSocket, TcpStream};

const NETNS_DIR: &str = "/run/netns";
const DEFAULT_BLOCK: [&str; 9] = [
    "0.0.0.0/8",
    "10.0.0.0/8",
    "100.64.0.0/10",
    "127.0.0.0/8",
    "169.254.0.0/16",
    "172.16.0.0/12",
    "192.168.0.0/16",
    "224.0.0.0/4",
    "240.0.0.0/4",
];
const DEFAULT_BLOCK6: [&str; 6] = [
    "::/128",
    "::1/128",
    "100::/64",
    "fc00::/7",
    "fe80::/10",
    "ff00::/8",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Subnet {
    pub base: u32,
    pub prefix: u8,
}

impl Subnet {
    pub fn parse(s: &str) -> io::Result<Self> {
        let bad = || io::Error::new(io::ErrorKind::InvalidInput, format!("bad subnet {s:?}"));
        let (a, p) = s.split_once('/').unwrap_or((s, "32"));
        let ip: Ipv4Addr = a.parse().map_err(|_| bad())?;
        let prefix: u8 = p.parse().map_err(|_| bad())?;
        if prefix > 32 {
            return Err(bad());
        }
        let n = Subnet {
            base: u32::from(ip),
            prefix,
        };
        Ok(Subnet {
            base: n.base & n.mask(),
            prefix,
        })
    }

    pub fn parse_pod(s: &str) -> io::Result<Self> {
        let n = Self::parse(s)?;
        if !(8..=29).contains(&n.prefix) || n.to_string() != s {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("pod subnet {s:?} must be a network address with prefix /8../29"),
            ));
        }
        Ok(n)
    }

    fn mask(&self) -> u32 {
        if self.prefix == 0 {
            0
        } else {
            u32::MAX << (32 - self.prefix)
        }
    }

    fn broadcast(&self) -> u32 {
        self.base | !self.mask()
    }

    pub fn gateway(&self) -> Ipv4Addr {
        Ipv4Addr::from(self.base + 1)
    }

    pub fn contains(&self, ip: Ipv4Addr) -> bool {
        u32::from(ip) & self.mask() == self.base
    }

    pub fn overlaps(&self, o: &Subnet) -> bool {
        let m = self.mask() & o.mask();
        self.base & m == o.base & m
    }
}

impl fmt::Display for Subnet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", Ipv4Addr::from(self.base), self.prefix)
    }
}

/// An IPv6 network used only as literal route and rule text, so parsing
/// rejects host bits: `nft` sets and `ip -6 route` take network addresses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Subnet6 {
    pub base: u128,
    pub prefix: u8,
}

impl Subnet6 {
    pub fn parse(s: &str) -> Option<Self> {
        let (address, prefix) = s.split_once('/')?;
        let prefix = prefix.parse::<u8>().ok()?;
        if prefix > 128 {
            return None;
        }
        let base = u128::from(address.parse::<Ipv6Addr>().ok()?);
        (base & !Self::mask(prefix) == 0).then_some(Self { base, prefix })
    }

    fn mask(prefix: u8) -> u128 {
        if prefix == 0 {
            0
        } else {
            u128::MAX << (128 - prefix)
        }
    }

    pub fn contains(&self, ip: Ipv6Addr) -> bool {
        u128::from(ip) & Self::mask(self.prefix) == self.base
    }

    pub fn overlaps(&self, o: &Subnet6) -> bool {
        self.contains(Ipv6Addr::from(o.base)) || o.contains(Ipv6Addr::from(self.base))
    }
}

impl fmt::Display for Subnet6 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", Ipv6Addr::from(self.base), self.prefix)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct NetConfig {
    pub bridge: String,
    pub subnet: Subnet,
    pub pod6: Option<String>,
    pub allow: Vec<Subnet>,
    pub cluster: Vec<Subnet>,
    pub cluster6: Vec<Subnet6>,
    pub ingress: Vec<String>,
    pub dns: bool,
    pub trust: Vec<Subnet>,
    pub host_ports: Vec<u16>,
}

impl NetConfig {
    pub fn new(bridge: &str, subnet: &str) -> io::Result<Self> {
        if bridge.is_empty()
            || bridge.len() > 15
            || bridge.starts_with('.')
            || !bridge
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("bad bridge name {bridge:?}: 1-15 chars of [A-Za-z0-9._-]"),
            ));
        }
        Ok(Self {
            bridge: bridge.into(),
            subnet: Subnet::parse_pod(subnet)?,
            pod6: None,
            allow: Vec::new(),
            cluster: Vec::new(),
            cluster6: Vec::new(),
            ingress: Vec::new(),
            trust: Vec::new(),
            host_ports: Vec::new(),
            dns: false,
        })
    }

    pub fn with_host_ports(mut self, ports: &[u16]) -> Self {
        self.host_ports = ports.to_vec();
        self
    }

    pub fn with_pod6(mut self, cidr: &str) -> io::Result<Self> {
        ipam6::Cidr::parse(cidr)?;
        self.pod6 = Some(cidr.to_string());
        Ok(self)
    }

    pub fn with_trust(mut self, cidrs: &[String]) -> io::Result<Self> {
        for c in cidrs {
            let n = Subnet::parse(c)?;
            if (c.contains('/') || n.prefix != 32) && n.to_string() != *c {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("--native-trust-cidr {c:?} must be a network address"),
                ));
            }
            self.trust.push(n);
        }
        Ok(self)
    }

    pub fn with_cluster(mut self, cidr: &str, ingress: &[String], dns: bool) -> io::Result<Self> {
        let n = Subnet::parse(cidr)?;
        if n.to_string() != cidr
            || n.prefix > self.subnet.prefix
            || !n.contains(Ipv4Addr::from(self.subnet.base))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "--cluster-cidr {cidr:?} must be a network address containing the pod subnet"
                ),
            ));
        }
        for i in ingress {
            if i.is_empty()
                || i.len() > 15
                || !i
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("bad ingress interface name {i:?}"),
                ));
            }
        }
        self.allow.push(n);
        self.cluster.push(n);
        self.ingress = ingress.to_vec();
        self.dns = dns;
        Ok(self)
    }

    /// The IPv6 counterpart of `with_cluster`: the cluster-wide pod IPv6
    /// supernet that contains this node's pod IPv6 subnet. Cross-node pod
    /// IPv6 traffic is only admitted and left un-NATed inside it, the same
    /// containment the v4 cluster CIDR gives the WireGuard mesh.
    pub fn with_cluster6(mut self, cidr: &str) -> io::Result<Self> {
        let n = Subnet6::parse(cidr).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("--cluster-cidr6 {cidr:?} must be a network address like fd00:10:244::/48"),
            )
        })?;
        let pod = self
            .pod6
            .as_deref()
            .and_then(Subnet6::parse)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "--cluster-cidr6 requires --native-pod6-cidr",
                )
            })?;
        if n.prefix > pod.prefix || !n.contains(Ipv6Addr::from(pod.base)) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "--cluster-cidr6 {cidr:?} must be a network address containing the pod IPv6 subnet"
                ),
            ));
        }
        self.cluster6.push(n);
        Ok(self)
    }

    pub fn dns_ip(&self) -> Option<Ipv4Addr> {
        self.dns.then(|| self.subnet.gateway())
    }

    pub fn pod6_subnet(&self) -> Option<Subnet6> {
        self.pod6.as_deref().and_then(Subnet6::parse)
    }

    pub fn dns6_ip(&self) -> Option<Ipv6Addr> {
        self.dns
            .then(|| self.pod6.as_deref().and_then(ipam6::gateway_of))
            .flatten()
    }

    pub fn with_allow(mut self, cidrs: &[String]) -> io::Result<Self> {
        for c in cidrs {
            let n = Subnet::parse(c)?;
            if (c.contains('/') || n.prefix != 32) && n.to_string() != *c {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("--native-allow-cidr {c:?} must be a network address"),
                ));
            }
            self.allow.push(n);
        }
        Ok(self)
    }

    pub fn table(&self) -> String {
        format!("krab_{}", self.bridge)
    }

    pub fn may_reach(&self, ip: Ipv4Addr) -> bool {
        self.allow.iter().any(|n| n.contains(ip))
            || !DEFAULT_BLOCK
                .iter()
                .filter_map(|c| Subnet::parse(c).ok())
                .any(|n| n.contains(ip))
    }
}

impl Default for NetConfig {
    fn default() -> Self {
        Self::new("krab0", "10.88.0.0/16").expect("default network config")
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct PodNet {
    ip: Option<Ipv4Addr>,
    members: BTreeSet<String>,
    #[serde(default)]
    uid: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostPort {
    pub proto: String,
    pub host_port: u16,
    pub host_ip: Option<Ipv4Addr>,
    pub pod_ip: Ipv4Addr,
    pub pod_port: u16,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct State {
    subnet: String,
    last: u32,
    pods: BTreeMap<String, PodNet>,
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    pending_setup: BTreeSet<String>,
    ports: BTreeMap<String, Vec<HostPort>>,
    parked: BTreeMap<String, Vec<HostPort>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ipam6: Option<ipam6::Allocations>,
}

impl State {
    fn allocate(&mut self, net: &Subnet) -> io::Result<Ipv4Addr> {
        let used: BTreeSet<u32> = self
            .pods
            .values()
            .filter_map(|p| p.ip.map(u32::from))
            .collect();
        let (lo, hi) = (net.base + 2, net.broadcast() - 1);
        let size = hi - lo + 1;
        let start = if (lo..=hi).contains(&self.last) {
            self.last - lo + 1
        } else {
            0
        };
        for i in 0..size {
            let ip = lo + (start + i) % size;
            if !used.contains(&ip) {
                self.last = ip;
                return Ok(Ipv4Addr::from(ip));
            }
        }
        Err(io::Error::other(format!("pod subnet {net} is exhausted")))
    }

    fn pod_of(&self, id: &str) -> Option<String> {
        self.pods
            .iter()
            .find(|(_, p)| p.members.contains(id))
            .map(|(k, _)| k.clone())
    }

    fn reserve(&mut self, key: &str, id: &str, uid: &str, net: &Subnet) -> io::Result<Ipv4Addr> {
        if self
            .pods
            .get(key)
            .is_some_and(|p| p.uid != uid && (!p.uid.is_empty() || !p.members.is_empty()))
        {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "previous pod still owns the network reservation",
            ));
        }
        let ip = match self.pods.get(key).and_then(|p| p.ip) {
            Some(ip) => ip,
            None => self.allocate(net)?,
        };
        let p = self.pods.entry(key.to_string()).or_default();
        p.ip = Some(ip);
        if !uid.is_empty() {
            p.uid = uid.to_string();
        }
        p.members.insert(id.to_string());
        Ok(ip)
    }

    fn dial_ip(&self, key: &str, id: &str, uid: &str) -> Option<Ipv4Addr> {
        self.pods
            .get(key)
            .filter(|p| {
                p.uid == uid && p.members.contains(id) && !self.pending_setup.contains(key)
            })?
            .ip
    }

    fn restore_owners(&mut self, owners: &BTreeMap<String, String>) -> io::Result<()> {
        for p in self.pods.values_mut() {
            for uid in p.members.iter().filter_map(|id| owners.get(id)) {
                if p.uid.is_empty() {
                    p.uid.clone_from(uid);
                } else if p.uid != *uid {
                    return Err(io::Error::other(
                        "pod network has inconsistent container owners",
                    ));
                }
            }
        }
        Ok(())
    }

    fn drop_member(&mut self, key: &str, id: &str) -> bool {
        let gone = match self.pods.get_mut(key) {
            Some(p) => {
                p.members.remove(id);
                if p.members.is_empty() && p.uid.is_empty() {
                    self.pods.remove(key);
                    true
                } else {
                    false
                }
            }
            None => false,
        };
        if gone && let Some(a) = self.ipam6.as_mut() {
            a.remove(key);
        }
        gone
    }

    fn can_forget(&self, key: &str, uid: &str) -> bool {
        self.pods
            .get(key)
            .is_some_and(|p| !uid.is_empty() && p.uid == uid && p.members.is_empty())
    }

    fn forget_key(&mut self, key: &str, uid: &str) -> Option<PodNet> {
        if !self.can_forget(key, uid) {
            return None;
        }
        if let Some(a) = self.ipam6.as_mut() {
            a.remove(key);
        }
        self.pods.remove(key)
    }

    fn prune_empty(&mut self) {
        let dead: Vec<String> = self
            .pods
            .iter()
            .filter(|(_, p)| p.members.is_empty() && p.uid.is_empty())
            .map(|(k, _)| k.clone())
            .collect();
        for k in dead {
            if let Some(a) = self.ipam6.as_mut() {
                a.remove(&k);
            }
            self.pods.remove(&k);
        }
    }

    fn stale_reservations(&self, assigned: &BTreeMap<String, String>) -> Vec<(String, String)> {
        self.pods
            .iter()
            .filter(|(k, p)| {
                p.members.is_empty()
                    && !p.uid.is_empty()
                    && assigned.get(*k).is_none_or(|u| u != &p.uid)
            })
            .map(|(k, p)| (k.clone(), p.uid.clone()))
            .collect()
    }

    fn all_ports(&self) -> Vec<HostPort> {
        self.ports.values().flatten().cloned().collect()
    }
}

pub struct Attach {
    pub ip: Ipv4Addr,
    pub ip6: Option<Ipv6Addr>,
    pub netns: PathBuf,
}

pub enum Hold {
    Tcp(TcpListener),
    Udp(UdpSocket),
}

pub fn hold_port(r: &HostPort) -> io::Result<Hold> {
    let addr = SocketAddr::from((r.host_ip.unwrap_or(Ipv4Addr::UNSPECIFIED), r.host_port));
    let res = if r.proto == "udp" {
        UdpSocket::bind(addr).map(Hold::Udp)
    } else {
        TcpListener::bind(addr).map(Hold::Tcp)
    };
    res.map_err(|e| {
        io::Error::new(
            e.kind(),
            format!(
                "hostPort {}/{}: cannot reserve {addr} on the host: {e}",
                r.host_port, r.proto
            ),
        )
    })
}

pub fn lock_dir(dir: &Path) -> io::Result<fs::File> {
    let f = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join("lock"))?;
    if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            format!(
                "{} is locked by another krab instance using the same --native-root; stop it first",
                dir.display()
            ),
        ));
    }
    Ok(f)
}

pub fn should_restore(current: &str) -> bool {
    current.trim() == "1"
}

#[derive(Default, Serialize, Deserialize)]
struct V6Sysctls {
    forwarding: BTreeMap<String, String>,
    accept_ra: BTreeMap<String, String>,
}

pub struct Net {
    cfg: NetConfig,
    ip_bin: PathBuf,
    nft_bin: PathBuf,
    state_path: PathBuf,
    sysctl_path: PathBuf,
    sysctl6_path: PathBuf,
    owner: String,
    st: Mutex<State>,
    op: Mutex<()>,
    holds: Mutex<BTreeMap<String, Vec<Hold>>>,
    local_nets: Mutex<Vec<Subnet>>,
    node_ips: Mutex<BTreeSet<Ipv4Addr>>,
    _lock: fs::File,
}

pub(crate) fn hash10(key: &str) -> String {
    super::registry::sha256_hex(key.as_bytes())[..10].to_string()
}

pub fn netns_name(key: &str) -> String {
    format!("krab-{}", hash10(key))
}

pub fn veth_name(key: &str) -> String {
    format!("kv{}", hash10(key))
}

pub fn policy_table(bridge: &str) -> String {
    if bridge == "krab0" {
        "krab_np".to_string()
    } else {
        let encoded: String = bridge.bytes().map(|b| format!("{b:02x}")).collect();
        format!("krabnp_{encoded}")
    }
}

#[cfg(target_os = "linux")]
fn netns_sockets(ns: &fs::File) -> io::Result<(TcpSocket, TcpSocket)> {
    if unsafe { libc::setns(ns.as_raw_fd(), libc::CLONE_NEWNET) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((TcpSocket::new_v4()?, TcpSocket::new_v4()?))
}

#[cfg(not(target_os = "linux"))]
fn netns_sockets(_ns: &fs::File) -> io::Result<(TcpSocket, TcpSocket)> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "netns dialing requires linux",
    ))
}

pub fn netns_path(key: &str) -> PathBuf {
    Path::new(NETNS_DIR).join(netns_name(key))
}

pub fn which(name: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .map(|d| d.join(name))
        .find(|p| fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0))
}

fn run(bin: &Path, args: &[&str]) -> io::Result<String> {
    let out = Command::new(bin).args(args).stdin(Stdio::null()).output()?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Err(io::Error::other(format!(
            "{} {}: {}",
            bin.display(),
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        )))
    }
}

fn delete_veth_if_present(
    path: &Path,
    delete: impl FnOnce() -> io::Result<String>,
) -> io::Result<()> {
    if path.try_exists()?
        && let Err(error) = delete()
        && !matches!(path.try_exists(), Ok(false))
    {
        return Err(error);
    }
    Ok(())
}

fn write_atomic(path: &Path, data: &[u8]) -> io::Result<()> {
    let tmp = path.with_extension("tmp");
    {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
    }
    fs::rename(&tmp, path)?;
    if let Some(d) = path.parent()
        && let Ok(d) = fs::File::open(d)
    {
        let _ = d.sync_all();
    }
    Ok(())
}

pub fn parse_addrs(out: &str) -> Vec<(Subnet, String)> {
    let mut v = Vec::new();
    for l in out.lines() {
        let t: Vec<&str> = l.split_whitespace().collect();
        let Some(i) = t.iter().position(|x| *x == "inet") else {
            continue;
        };
        let dev = t.get(1).map(|d| d.trim_end_matches(':')).unwrap_or("");
        if let Some(n) = t.get(i + 1).and_then(|c| Subnet::parse(c).ok()) {
            v.push((n, format!("address {} on {dev}", t[i + 1])));
        }
    }
    v
}

const ROUTE_TYPES: [&str; 10] = [
    "unicast",
    "local",
    "broadcast",
    "multicast",
    "throw",
    "unreachable",
    "prohibit",
    "blackhole",
    "nat",
    "anycast",
];

pub fn parse_routes(out: &str) -> Vec<(Subnet, String)> {
    let mut v = Vec::new();
    for l in out.lines() {
        let mut t: Vec<&str> = l.split_whitespace().collect();
        if t.first().is_some_and(|x| ROUTE_TYPES.contains(x)) {
            t.remove(0);
        }
        let Some(dst) = t.first() else { continue };
        if *dst == "default" {
            continue;
        }
        if let Ok(n) = Subnet::parse(dst) {
            v.push((n, format!("route {}", t.join(" "))));
        }
    }
    v
}

pub fn default_devs(out: &str) -> Vec<String> {
    let mut v = Vec::new();
    for l in out.lines() {
        let t: Vec<&str> = l.split_whitespace().collect();
        if let Some(i) = t.iter().position(|x| *x == "dev")
            && let Some(d) = t.get(i + 1)
            && !v.iter().any(|x: &String| x == d)
        {
            v.push(d.to_string());
        }
    }
    v
}

pub fn own_entry(what: &str, bridge: &str) -> bool {
    let t: Vec<&str> = what.split_whitespace().collect();
    t.windows(2)
        .any(|w| (w[0] == "on" || w[0] == "dev") && w[1] == bridge)
}

pub fn host_entry(what: &str, bridge: &str, ingress: &[String]) -> bool {
    own_entry(what, bridge) || ingress.iter().any(|i| own_entry(what, i))
}

fn kept_pods(pods: &BTreeMap<String, PodNet>, running: &BTreeSet<String>) -> BTreeSet<String> {
    pods.iter()
        .filter(|(_, p)| p.members.iter().any(|m| running.contains(m)))
        .map(|(k, _)| k.clone())
        .collect()
}

pub fn check_overlap(net: &Subnet, existing: &[(Subnet, String)]) -> io::Result<()> {
    match existing.iter().find(|(n, _)| n.overlaps(net)) {
        Some((_, what)) => Err(io::Error::new(
            io::ErrorKind::AddrInUse,
            format!("pod subnet {net} overlaps host {what}; choose another --native-subnet"),
        )),
        None => Ok(()),
    }
}

pub fn foreign_forward_blocks(ruleset: &str, own: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let (mut table, mut chain, mut fwd) = (String::new(), String::new(), false);
    let br = format!("iifname \"{}\"", own.strip_prefix("krab_").unwrap_or(own));
    let mut allowed = false;
    for l in ruleset.lines() {
        let t = l.trim();
        if let Some(r) = t.strip_prefix("table ") {
            table = r.trim_end_matches('{').trim().to_string();
            fwd = false;
        } else if let Some(r) = t.strip_prefix("chain ") {
            chain = r.trim_end_matches('{').trim().to_string();
            fwd = false;
            allowed = false;
        } else if t.contains("hook forward") {
            fwd = true;
        }
        if !fwd || table == format!("inet {own}") {
            continue;
        }
        if t.starts_with(&br) && t.split_whitespace().any(|w| w == "accept") {
            allowed = true;
        }
        if !allowed
            && t.split_whitespace()
                .any(|w| matches!(w.trim_end_matches(';'), "drop" | "reject"))
        {
            let what = format!("table {table} chain {chain}");
            if !out.contains(&what) {
                out.push(what);
            }
        }
    }
    out
}

pub fn foreign_dnat_ports(ruleset: &str, own: &str) -> Vec<(String, u16, u16)> {
    let mut out = Vec::new();
    let mut table = String::new();
    for l in ruleset.lines() {
        let t = l.trim();
        if let Some(r) = t.strip_prefix("table ") {
            table = r.trim_end_matches('{').trim().to_string();
            continue;
        }
        if table == format!("inet {own}") {
            continue;
        }
        let w: Vec<&str> = t.split_whitespace().collect();
        if !w.iter().any(|x| matches!(*x, "dnat" | "redirect")) {
            continue;
        }
        for i in 1..w.len() {
            if w[i] != "dport" {
                continue;
            }
            let proto = match w[i - 1] {
                "tcp" | "udp" => w[i - 1].to_string(),
                _ => "any".to_string(),
            };
            let mut items = Vec::new();
            if w.get(i + 1) == Some(&"{") {
                for x in &w[i + 2..] {
                    if *x == "}" {
                        break;
                    }
                    items.push(x.trim_end_matches(','));
                }
            } else if let Some(x) = w.get(i + 1) {
                items.push(x);
            }
            for it in items {
                let (a, b) = it.split_once('-').unwrap_or((it, it));
                if let (Ok(a), Ok(b)) = (a.parse::<u16>(), b.parse::<u16>()) {
                    out.push((proto.clone(), a, b));
                }
            }
        }
    }
    out
}

pub fn parse_listeners(text: &str, udp: bool) -> Vec<(Option<Ipv4Addr>, u16)> {
    let mut v = Vec::new();
    for l in text.lines().skip(1) {
        let t: Vec<&str> = l.split_whitespace().collect();
        let (Some(local), Some(st)) = (t.get(1), t.get(3)) else {
            continue;
        };
        if *st != if udp { "07" } else { "0A" } {
            continue;
        }
        let Some((a, p)) = local.split_once(':') else {
            continue;
        };
        let Ok(port) = u16::from_str_radix(p, 16) else {
            continue;
        };
        let addr = match a.len() {
            8 => u32::from_str_radix(a, 16)
                .ok()
                .map(|x| Ipv4Addr::from(u32::from_be(x))),
            32 if a.bytes().all(|b| b == b'0') => None,
            32 if &a[..24] == "0000000000000000FFFF0000" => u32::from_str_radix(&a[24..], 16)
                .ok()
                .map(|x| Ipv4Addr::from(u32::from_be(x))),
            32 => continue,
            _ => continue,
        };
        let addr = addr.filter(|a| !a.is_unspecified());
        v.push((addr, port));
    }
    v
}

fn conflicts(a: Option<Ipv4Addr>, b: Option<Ipv4Addr>) -> bool {
    a.is_none() || b.is_none() || a == b
}

pub fn port_rules(
    id: &str,
    pod_ip: Ipv4Addr,
    ports: &[PortSpec],
    local: &[Ipv4Addr],
) -> io::Result<Vec<HostPort>> {
    let mut v: Vec<HostPort> = Vec::new();
    for p in ports {
        let Some(hp) = p.host_port.filter(|x| *x > 0) else {
            continue;
        };
        let proto = match p.protocol.to_ascii_uppercase().as_str() {
            "" | "TCP" => "tcp",
            "UDP" => "udp",
            other => {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    format!("{id}: hostPort {hp}/{other} is not supported"),
                ));
            }
        };
        let host_ip = match p.host_ip.as_deref().map(str::trim) {
            None | Some("") | Some("0.0.0.0") => None,
            Some(s) => {
                let ip: Ipv4Addr = s.parse().map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("{id}: hostIP {s:?} must be an IPv4 address"),
                    )
                })?;
                if !local.contains(&ip) {
                    return Err(io::Error::new(
                        io::ErrorKind::AddrNotAvailable,
                        format!("{id}: hostIP {ip} is not an address of this host"),
                    ));
                }
                Some(ip)
            }
        };
        let r = HostPort {
            proto: proto.into(),
            host_port: hp,
            host_ip,
            pod_ip,
            pod_port: p.container_port,
        };
        if v.iter()
            .any(|x| x.proto == r.proto && x.host_port == hp && conflicts(x.host_ip, host_ip))
        {
            return Err(io::Error::new(
                io::ErrorKind::AddrInUse,
                format!("{id}: hostPort {hp}/{proto} is listed twice"),
            ));
        }
        v.push(r);
    }
    Ok(v)
}

pub fn check_ports(
    rules: &[HostPort],
    taken: &[HostPort],
    listen_tcp: &[(Option<Ipv4Addr>, u16)],
    listen_udp: &[(Option<Ipv4Addr>, u16)],
    foreign: &[(String, u16, u16)],
) -> io::Result<()> {
    for r in rules {
        if foreign
            .iter()
            .any(|(p, a, b)| (p == &r.proto || p == "any") && (*a..=*b).contains(&r.host_port))
        {
            return Err(io::Error::new(
                io::ErrorKind::AddrInUse,
                format!(
                    "hostPort {}/{} is already forwarded by a foreign firewall DNAT rule",
                    r.host_port, r.proto
                ),
            ));
        }
        if taken.iter().any(|t| {
            t.proto == r.proto && t.host_port == r.host_port && conflicts(t.host_ip, r.host_ip)
        }) {
            return Err(io::Error::new(
                io::ErrorKind::AddrInUse,
                format!(
                    "hostPort {}/{} is already used by another krab pod",
                    r.host_port, r.proto
                ),
            ));
        }
        let listen = if r.proto == "udp" {
            listen_udp
        } else {
            listen_tcp
        };
        if let Some((a, _)) = listen
            .iter()
            .find(|(a, p)| *p == r.host_port && conflicts(*a, r.host_ip))
        {
            return Err(io::Error::new(
                io::ErrorKind::AddrInUse,
                format!(
                    "hostPort {}/{} is already in use on the host ({}:{}), refusing to take it over",
                    r.host_port,
                    r.proto,
                    a.map(|x| x.to_string()).unwrap_or_else(|| "*".into()),
                    r.host_port
                ),
            ));
        }
    }
    Ok(())
}

pub fn nft_script(
    cfg: &NetConfig,
    uplinks: &[String],
    local_nets: &[Subnet],
    ports: &[HostPort],
    node_ips: &[Ipv4Addr],
) -> String {
    let br = &cfg.bridge;
    let table = cfg.table();
    let mut dnat = String::new();
    for p in ports {
        let m = match p.host_ip {
            Some(ip) => format!("ip daddr {ip}"),
            None => "fib daddr type local ip daddr != 127.0.0.0/8".into(),
        };
        dnat.push_str(&format!(
            "\t\tmeta nfproto ipv4 {m} {} dport {} dnat ip to {}:{}\n",
            p.proto, p.host_port, p.pod_ip, p.pod_port
        ));
    }
    let mut filt = String::new();
    for n in &cfg.allow {
        filt.push_str(&format!("\t\tiifname \"{br}\" ip daddr {n} accept\n"));
    }
    if !node_ips.is_empty() {
        let addrs: Vec<String> = node_ips.iter().map(Ipv4Addr::to_string).collect();
        filt.push_str(&format!(
            "\t\tiifname \"{br}\" ip daddr {{ {} }} accept\n",
            addrs.join(", ")
        ));
    }
    let mut block: Vec<Subnet> = DEFAULT_BLOCK
        .iter()
        .filter_map(|c| Subnet::parse(c).ok())
        .collect();
    for n in local_nets {
        if *n != cfg.subnet && !block.contains(n) {
            block.push(*n);
        }
    }
    for n in block {
        filt.push_str(&format!("\t\tiifname \"{br}\" ip daddr {n} drop\n"));
    }
    if cfg.pod6.is_some() {
        // Pod traffic to the cluster's own pod IPv6 supernet (peers reached
        // through the WireGuard mesh live there) crosses before the default
        // blocks, which drop ULA and link-local by default like kube-proxy's
        // cluster-route exception.
        for n in &cfg.cluster6 {
            filt.push_str(&format!(
                "\t\tiifname \"{br}\" meta nfproto ipv6 ip6 daddr {n} accept\n"
            ));
        }
        for n in DEFAULT_BLOCK6 {
            filt.push_str(&format!(
                "\t\tiifname \"{br}\" meta nfproto ipv6 ip6 daddr {n} drop\n"
            ));
        }
    }
    let mut up = String::new();
    for u in uplinks {
        up.push_str(&format!("\t\tiifname \"{u}\" drop\n"));
    }
    let mut ingress = String::new();
    for i in &cfg.ingress {
        for c in &cfg.cluster {
            ingress.push_str(&format!(
                "\t\tiifname \"{i}\" oifname \"{br}\" ip saddr {c} accept\n"
            ));
        }
        for c in &cfg.cluster6 {
            ingress.push_str(&format!(
                "\t\tiifname \"{i}\" oifname \"{br}\" meta nfproto ipv6 ip6 saddr {c} accept\n"
            ));
        }
    }
    let mut ingress_in = String::new();
    for i in &cfg.ingress {
        ingress_in.push_str(&format!(
            "\t\tiifname \"{i}\" ct state established,related accept\n\t\tiifname \"{i}\" drop\n"
        ));
    }
    for n in &cfg.trust {
        ingress.push_str(&format!("\t\tip saddr {n} oifname \"{br}\" accept\n"));
    }
    if !node_ips.is_empty() {
        let addrs: Vec<String> = node_ips.iter().map(Ipv4Addr::to_string).collect();
        ingress.push_str(&format!(
            "\t\tip saddr {{ {} }} oifname \"{br}\" accept\n",
            addrs.join(", ")
        ));
    }
    let mut dns = String::new();
    if let Some(gw) = cfg.dns_ip() {
        for proto in ["udp", "tcp"] {
            dns.push_str(&format!(
                "\t\tiifname \"{br}\" ip daddr {gw} {proto} dport 53 accept\n"
            ));
        }
        if let Some(gw6) = cfg.pod6.as_deref().and_then(ipam6::gateway_of) {
            for proto in ["udp", "tcp"] {
                dns.push_str(&format!(
                    "\t\tiifname \"{br}\" meta nfproto ipv6 ip6 daddr {gw6} {proto} dport 53 accept\n"
                ));
            }
        }
    }
    for p in &cfg.host_ports {
        dns.push_str(&format!("\t\tiifname \"{br}\" tcp dport {p} accept\n"));
    }
    let mut nomasq: BTreeSet<String> = cfg.cluster.iter().map(|c| c.to_string()).collect();
    nomasq.extend(node_ips.iter().map(Ipv4Addr::to_string));
    let nomasq = if nomasq.is_empty() {
        String::new()
    } else {
        format!(
            " ip daddr != {{ {} }}",
            nomasq.into_iter().collect::<Vec<_>>().join(", ")
        )
    };
    let service_hairpin = if cfg.cluster.is_empty() {
        String::new()
    } else {
        let net = cfg.subnet;
        let mut hairpin = format!(
            "\t\tiifname \"{br}\" oifname \"{br}\" ip saddr {net} ip daddr {net} ct status dnat masquerade\n"
        );
        if let Some(cidr) = &cfg.pod6 {
            hairpin.push_str(&format!(
                "\t\tiifname \"{br}\" oifname \"{br}\" meta nfproto ipv6 ip6 saddr {cidr} ip6 daddr {cidr} ct status dnat masquerade\n"
            ));
        }
        hairpin
    };
    let guard6 = match &cfg.pod6 {
        Some(cidr) => format!(
            "\t\tiifname \"{br}\" meta nfproto ipv6 icmpv6 type {{ nd-neighbor-solicit, nd-neighbor-advert, nd-router-solicit, nd-router-advert }} ip6 saddr fe80::/10 accept\n\
\t\tiifname \"{br}\" meta nfproto ipv6 icmpv6 type {{ nd-neighbor-solicit, nd-neighbor-advert }} ip6 saddr {cidr} accept\n\
\t\tiifname \"{br}\" meta nfproto ipv6 ip6 saddr != {cidr} drop\n"
        ),
        None => format!("\t\tiifname \"{br}\" meta nfproto ipv6 drop\n"),
    };
    let masq6 = match &cfg.pod6 {
        Some(cidr) => {
            // Node answers to pods cross un-SNATed on v4 through the watched
            // node addresses; nodeaddrs tracks IPv4 only, so the v6 exclusion
            // is the cluster supernet and node->pod v6 stays a documented gap.
            let nomasq6 = if cfg.cluster6.is_empty() {
                String::new()
            } else {
                let nets: Vec<String> = cfg.cluster6.iter().map(Subnet6::to_string).collect();
                format!(" ip6 daddr != {{ {} }}", nets.join(", "))
            };
            format!(
                "\t\tmeta nfproto ipv6 iifname \"{br}\" ip6 saddr {cidr} oifname != \"{br}\"{nomasq6} masquerade\n"
            )
        }
        None => String::new(),
    };
    let guard = format!(
        "{guard6}\
\t\tiifname \"{br}\" ip saddr != {net} drop\n\
\t\tiifname \"{br}\" ct state invalid drop\n",
        net = cfg.subnet
    );
    format!(
        "table inet {table} {{}}\n\
delete table inet {table}\n\
table inet {table} {{\n\
\tchain prerouting {{\n\
\t\ttype nat hook prerouting priority dstnat; policy accept;\n\
{dnat}\
\t}}\n\
\tchain output {{\n\
\t\ttype nat hook output priority -100; policy accept;\n\
{dnat}\
\t}}\n\
\tchain postrouting {{\n\
\t\ttype nat hook postrouting priority srcnat; policy accept;\n\
{service_hairpin}\
{masq6}\
\t\tip saddr {net} oifname != \"{br}\"{nomasq} masquerade\n\
\t\toifname \"{br}\" ip saddr 127.0.0.0/8 masquerade\n\
\t}}\n\
\tchain input {{\n\
\t\ttype filter hook input priority filter; policy accept;\n\
{guard}\
\t\tiifname \"{br}\" ct state established,related accept\n\
{dns}\
\t\tiifname \"{br}\" drop\n\
{ingress_in}\
\t}}\n\
\tchain forward {{\n\
\t\ttype filter hook forward priority filter; policy accept;\n\
{guard}\
\t\toifname \"{br}\" ct state invalid drop\n\
{ingress}\
\t\tiifname \"{br}\" oifname \"{br}\" accept\n\
{filt}\
\t\tiifname \"{br}\" accept\n\
\t\toifname \"{br}\" ct state established,related accept\n\
\t\toifname \"{br}\" ct status dnat accept\n\
\t\toifname \"{br}\" drop\n\
{up}\
\t}}\n\
}}\n",
        net = cfg.subnet,
    )
}

pub fn pod_resolv_with(
    dns: Option<(Ipv4Addr, Option<Ipv6Addr>)>,
    host: &str,
    alt: &str,
    reach: impl Fn(Ipv4Addr) -> bool,
) -> String {
    match dns {
        Some((v4, Some(v6))) => format!("nameserver {v4}\nnameserver {v6}\n"),
        Some((v4, None)) => format!("nameserver {v4}\n"),
        None => pod_resolv(host, alt, reach),
    }
}

pub fn pod_resolv(host: &str, alt: &str, reach: impl Fn(Ipv4Addr) -> bool) -> String {
    let pick = |text: &str| -> Vec<String> {
        text.lines()
            .filter_map(|l| l.trim().strip_prefix("nameserver "))
            .filter_map(|s| s.trim().parse::<Ipv4Addr>().ok())
            .filter(|a| !a.is_unspecified() && reach(*a))
            .map(|a| format!("nameserver {a}\n"))
            .collect()
    };
    let mut v = pick(host);
    if v.is_empty() {
        v = pick(alt);
    }
    if v.is_empty() {
        return "nameserver 1.1.1.1\nnameserver 8.8.8.8\n".into();
    }
    v.concat()
}

impl Net {
    pub fn open(dir: &Path, cfg: NetConfig) -> io::Result<Self> {
        let need = |n: &str| {
            which(n).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!(
                        "native pod network needs `{n}` in PATH (packages iproute2 and nftables); install it or run with --native-hostnet"
                    ),
                )
            })
        };
        Self::open_with_tools(dir, cfg, need("ip")?, need("nft")?)
    }

    pub(super) fn open_with_tools(
        dir: &Path,
        cfg: NetConfig,
        ip_bin: PathBuf,
        nft_bin: PathBuf,
    ) -> io::Result<Self> {
        fs::create_dir_all(dir)?;
        let lock = lock_dir(dir)?;
        let state_path = dir.join("ipam.json");
        let mut st: State = match fs::read(&state_path) {
            Ok(b) => serde_json::from_slice(&b)
                .map_err(|e| io::Error::other(format!("{}: {e}", state_path.display())))?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => State::default(),
            Err(e) => return Err(e),
        };
        let net = cfg.subnet.to_string();
        if st.subnet != net {
            for p in st.pods.values_mut() {
                p.ip = None;
            }
            st.ports.clear();
            st.parked.clear();
            st.subnet = net;
            st.last = 0;
            st.ipam6 = None;
        }
        ipam6::adopt(&mut st, cfg.pod6.as_deref())?;
        let owner = format!("krab:{}", hash10(&fs::canonicalize(dir)?.to_string_lossy()));
        Ok(Self {
            cfg,
            ip_bin,
            nft_bin,
            state_path,
            sysctl_path: dir.join("sysctl.json"),
            sysctl6_path: dir.join("sysctl6.json"),
            owner,
            st: Mutex::new(st),
            op: Mutex::new(()),
            holds: Mutex::new(BTreeMap::new()),
            local_nets: Mutex::new(Vec::new()),
            node_ips: Mutex::new(BTreeSet::new()),
            _lock: lock,
        })
    }

    fn st(&self) -> MutexGuard<'_, State> {
        self.st.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn op(&self) -> MutexGuard<'_, ()> {
        self.op.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn holds(&self) -> MutexGuard<'_, BTreeMap<String, Vec<Hold>>> {
        self.holds.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn persist(&self, st: &State) -> io::Result<()> {
        write_atomic(
            &self.state_path,
            &serde_json::to_vec(st).map_err(io::Error::other)?,
        )
    }

    fn ip(&self, args: &[&str]) -> io::Result<String> {
        run(&self.ip_bin, args)
    }

    fn nft_apply(&self, script: &str) -> io::Result<()> {
        let mut c = Command::new(&self.nft_bin)
            .args(["-f", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()?;
        if let Some(mut i) = c.stdin.take() {
            i.write_all(script.as_bytes())?;
        }
        let out = c.wait_with_output()?;
        if out.status.success() {
            Ok(())
        } else {
            Err(io::Error::other(format!(
                "nft: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )))
        }
    }

    pub fn pod_ip(&self, key: &str) -> Option<Ipv4Addr> {
        self.st().pods.get(key).and_then(|p| p.ip)
    }

    pub fn pod_ip6(&self, key: &str) -> Option<Ipv6Addr> {
        ipam6::address_of(&self.st(), key)
    }

    pub fn dns(&self) -> Option<Ipv4Addr> {
        self.cfg.dns_ip()
    }

    pub fn dns6(&self) -> Option<Ipv6Addr> {
        self.cfg.dns6_ip()
    }

    pub fn may_reach(&self, ip: Ipv4Addr) -> bool {
        self.cfg.may_reach(ip)
    }

    fn uplinks(&self) -> Vec<String> {
        fs::read(&self.sysctl_path)
            .ok()
            .and_then(|b| serde_json::from_slice::<BTreeMap<String, String>>(&b).ok())
            .map(|m| m.into_keys().collect())
            .unwrap_or_default()
    }

    fn apply_rules(&self) -> io::Result<()> {
        let ports = self.st().all_ports();
        let local = self
            .local_nets
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let nodes: Vec<Ipv4Addr> = self
            .node_ips
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .copied()
            .collect();
        self.nft_apply(&nft_script(
            &self.cfg,
            &self.uplinks(),
            &local,
            &ports,
            &nodes,
        ))
    }

    /// Accept connections opened by cluster nodes to pods on this node, the
    /// way a kubelet node always can. Node addresses come from the cluster's
    /// Node objects; the rule lands next to `--native-trust-cidr` sources.
    pub fn set_node_sources(&self, ips: BTreeSet<Ipv4Addr>) -> io::Result<()> {
        let prev = {
            let mut cur = self.node_ips.lock().unwrap_or_else(PoisonError::into_inner);
            if *cur == ips {
                return Ok(());
            }
            std::mem::replace(&mut *cur, ips)
        };
        if let Err(e) = self.apply_rules() {
            *self.node_ips.lock().unwrap_or_else(PoisonError::into_inner) = prev;
            return Err(e);
        }
        Ok(())
    }

    fn sysctl(dev: &str, key: &str) -> PathBuf {
        Path::new("/proc/sys/net/ipv4/conf").join(dev).join(key)
    }

    fn sysctl6(dev: &str, key: &str) -> PathBuf {
        Path::new("/proc/sys/net/ipv6/conf").join(dev).join(key)
    }

    fn restore_sysctls(&self) {
        if let Ok(b) = fs::read(&self.sysctl_path) {
            if let Ok(m) = serde_json::from_slice::<BTreeMap<String, String>>(&b) {
                for (dev, v) in m {
                    let p = Self::sysctl(&dev, "forwarding");
                    if fs::read_to_string(&p).is_ok_and(|c| should_restore(&c)) {
                        let _ = fs::write(p, v);
                    }
                }
            }
            let _ = fs::remove_file(&self.sysctl_path);
        }
    }

    fn enable_forwarding(&self) -> io::Result<()> {
        let br = &self.cfg.bridge;
        fs::write(Self::sysctl(br, "forwarding"), "1")?;
        fs::write(Self::sysctl(br, "route_localnet"), "1")?;
        let mut saved: BTreeMap<String, String> = fs::read(&self.sysctl_path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        for d in default_devs(&self.ip(&["-4", "route", "show", "default"])?) {
            if d == *br {
                continue;
            }
            let cur = fs::read_to_string(Self::sysctl(&d, "forwarding"))?;
            if cur.trim() == "0" && !saved.contains_key(&d) {
                saved.insert(d, "0".to_string());
            }
        }
        write_atomic(
            &self.sysctl_path,
            &serde_json::to_vec(&saved).map_err(io::Error::other)?,
        )?;
        for d in saved.keys() {
            fs::write(Self::sysctl(d, "forwarding"), "1")?;
        }
        self.enable_forwarding6()
    }

    fn enable_forwarding6(&self) -> io::Result<()> {
        if ipam6::gateway(&self.st()).is_none() {
            self.restore_sysctls6();
            return Ok(());
        }
        let mut saved: V6Sysctls = fs::read(&self.sysctl6_path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        let all = Self::sysctl6("all", "forwarding");
        if fs::read_to_string(&all)?.trim() == "0" && !saved.forwarding.contains_key("all") {
            saved.forwarding.insert("all".to_string(), "0".to_string());
        }
        fs::write(&all, "1")?;
        let br = &self.cfg.bridge;
        let ra = Self::sysctl6(br, "accept_ra");
        let cur = fs::read_to_string(&ra)?.trim().to_string();
        if cur != "0" && !saved.accept_ra.contains_key(br) {
            saved.accept_ra.insert(br.clone(), cur);
        }
        fs::write(&ra, "0")?;
        write_atomic(
            &self.sysctl6_path,
            &serde_json::to_vec(&saved).map_err(io::Error::other)?,
        )
    }

    fn restore_sysctls6(&self) {
        if let Ok(b) = fs::read(&self.sysctl6_path) {
            if let Ok(m) = serde_json::from_slice::<V6Sysctls>(&b) {
                for (dev, v) in m.forwarding {
                    let p = Self::sysctl6(&dev, "forwarding");
                    if fs::read_to_string(&p).is_ok_and(|c| should_restore(&c)) {
                        let _ = fs::write(p, v);
                    }
                }
                for (dev, v) in m.accept_ra {
                    let p = Self::sysctl6(&dev, "accept_ra");
                    if fs::read_to_string(&p).is_ok_and(|c| c.trim() == "0") {
                        let _ = fs::write(p, v);
                    }
                }
            }
            let _ = fs::remove_file(&self.sysctl6_path);
        }
    }

    fn delete_pod_links(&self, key: &str) -> io::Result<()> {
        if netns_path(key).try_exists()? {
            self.ip(&["netns", "del", &netns_name(key)])?;
        }
        let link = veth_name(key);
        delete_veth_if_present(&Path::new("/sys/class/net").join(&link), || {
            self.ip(&["link", "del", &link])
        })
    }

    fn setup_pod(&self, key: &str, ip: Ipv4Addr, ip6: Option<Ipv6Addr>) -> io::Result<()> {
        let (prefix6, gw6) = {
            let mut st = self.st();
            st.pending_setup.insert(key.to_string());
            self.persist(&st)?;
            (ipam6::prefix(&st), ipam6::gateway(&st))
        };
        let (ns, v) = (netns_name(key), veth_name(key));
        self.delete_pod_links(key)?;
        let addr = format!("{ip}/{}", self.cfg.subnet.prefix);
        let gw = self.cfg.subnet.gateway().to_string();
        self.ip(&["netns", "add", &ns])?;
        self.ip(&[
            "link", "add", &v, "type", "veth", "peer", "name", "eth0", "netns", &ns,
        ])?;
        self.ip(&["link", "set", &v, "master", &self.cfg.bridge, "up"])?;
        self.ip(&["-n", &ns, "link", "set", "lo", "up"])?;
        self.ip(&["-n", &ns, "addr", "add", &addr, "dev", "eth0"])?;
        self.ip(&["-n", &ns, "link", "set", "eth0", "up"])?;
        self.ip(&["-n", &ns, "route", "add", "default", "via", &gw])?;
        if let (Some(ip6), Some(prefix)) = (ip6, prefix6) {
            self.ip(&[
                "-n",
                &ns,
                "addr",
                "add",
                &format!("{ip6}/{prefix}"),
                "dev",
                "eth0",
            ])?;
            if let Some((gw6, _)) = gw6 {
                self.ip(&[
                    "-n",
                    &ns,
                    "-6",
                    "route",
                    "add",
                    "default",
                    "via",
                    &gw6.to_string(),
                ])?;
            }
        }
        self.clear_pending_setup(key)
    }

    fn clear_pending_setup(&self, key: &str) -> io::Result<()> {
        let mut st = self.st();
        if st.pending_setup.remove(key)
            && let Err(e) = self.persist(&st)
        {
            st.pending_setup.insert(key.to_string());
            return Err(e);
        }
        Ok(())
    }

    fn bridge_owned(&self) -> io::Result<bool> {
        let dir = Path::new("/sys/class/net").join(&self.cfg.bridge);
        if !dir.exists() {
            return Ok(false);
        }
        let alias = fs::read_to_string(dir.join("ifalias")).unwrap_or_default();
        let alias = alias.trim();
        if alias == self.owner && dir.join("bridge").is_dir() {
            return Ok(true);
        }
        let who = if alias.starts_with("krab") {
            "another krab instance (different --native-root)"
        } else {
            "something other than krab"
        };
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!(
                "interface {} exists and is managed by {who}; choose another --native-bridge",
                self.cfg.bridge
            ),
        ))
    }

    fn clean_host(&self) -> io::Result<()> {
        let bridge_owned = self.bridge_owned()?;
        self.holds().clear();
        for k in self.network_keys() {
            self.delete_pod_links(&k)?;
        }
        if bridge_owned {
            self.ip(&["link", "del", &self.cfg.bridge])?;
        }
        let t = self.cfg.table();
        let p = policy_table(&self.cfg.bridge);
        self.nft_apply(&format!(
            "table inet {t} {{}}\ndelete table inet {t}\ntable inet {p} {{}}\ndelete table inet {p}\n"
        ))?;
        self.restore_sysctls();
        self.restore_sysctls6();
        Ok(())
    }

    fn network_keys(&self) -> BTreeSet<String> {
        let st = self.st();
        st.pods.keys().chain(&st.pending_setup).cloned().collect()
    }

    fn need_root() -> io::Result<()> {
        if super::sys::is_root() {
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "native pod network needs root (or run with --native-hostnet)",
            ))
        }
    }

    pub fn clean(&self) -> io::Result<()> {
        Self::need_root()?;
        let _op = self.op();
        self.clean_host()
    }

    pub fn start(&self, live: &BTreeSet<String>, running: &BTreeSet<String>) -> io::Result<()> {
        Self::need_root()?;
        let _op = self.op();
        let keep = if self.bridge_owned()? {
            let st = self.st();
            let mut keep = kept_pods(&st.pods, running);
            keep.extend(
                st.pods
                    .iter()
                    .filter(|(_, p)| p.members.is_empty() && !p.uid.is_empty())
                    .filter(|(k, _)| netns_path(k).exists())
                    .map(|(k, _)| k.clone()),
            );
            keep.retain(|k| !st.pending_setup.contains(k));
            keep
        } else {
            BTreeSet::new()
        };
        if keep.is_empty() {
            self.clean_host()?;
        } else {
            self.holds().clear();
            for k in self.network_keys().difference(&keep) {
                self.delete_pod_links(k)?;
            }
        }
        let br = self.cfg.bridge.clone();
        let ingress = self.cfg.ingress.clone();
        let addrs: Vec<(Subnet, String)> = parse_addrs(&self.ip(&["-4", "-o", "addr", "show"])?)
            .into_iter()
            .filter(|(_, w)| !host_entry(w, &br, &ingress))
            .collect();
        let mut existing = addrs.clone();
        existing.extend(
            parse_routes(&self.ip(&["-4", "route", "show", "table", "all"])?)
                .into_iter()
                .filter(|(_, w)| !host_entry(w, &br, &ingress)),
        );
        check_overlap(&self.cfg.subnet, &existing)?;
        *self
            .local_nets
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = addrs.iter().map(|(n, _)| *n).collect();
        if let Ok(rs) = run(&self.nft_bin, &["list", "ruleset"]) {
            for b in foreign_forward_blocks(&rs, &self.cfg.table()) {
                eprintln!(
                    "krab: warning: foreign firewall {b} drops forwarded traffic; pod egress and external hostPorts stay blocked until the host admin allows interface {}",
                    self.cfg.bridge
                );
            }
        }
        let res = self.start_inner(live, running, &keep);
        if res.is_err() {
            let _ = self.clean_host();
        }
        res
    }

    fn start_inner(
        &self,
        live: &BTreeSet<String>,
        running: &BTreeSet<String>,
        keep: &BTreeSet<String>,
    ) -> io::Result<()> {
        let br = self.cfg.bridge.clone();
        let gw = format!("{}/{}", self.cfg.subnet.gateway(), self.cfg.subnet.prefix);
        if keep.is_empty() {
            self.ip(&["link", "add", &br, "type", "bridge"])?;
        }
        self.ip(&["link", "set", &br, "alias", &self.owner])?;
        self.ip(&["addr", "replace", &gw, "dev", &br])?;
        match ipam6::gateway(&self.st()) {
            Some((gw6, prefix)) => {
                self.ip(&["addr", "replace", &format!("{gw6}/{prefix}"), "dev", &br])?;
            }
            None => {
                let _ = self.ip(&["-6", "addr", "flush", "dev", &br, "scope", "global"]);
            }
        }
        self.ip(&["link", "set", &br, "up"])?;
        self.enable_forwarding()?;
        let pods: Vec<(String, Ipv4Addr, Option<Ipv6Addr>)> = {
            let mut st = self.st();
            for p in st.pods.values_mut() {
                p.members.retain(|m| live.contains(m));
            }
            st.prune_empty();
            let pending = std::mem::take(&mut st.pending_setup);
            st.pending_setup = pending
                .into_iter()
                .filter(|k| st.pods.contains_key(k))
                .collect();
            let active = std::mem::take(&mut st.ports);
            st.parked.extend(active);
            st.parked.retain(|id, _| live.contains(id));
            let net = self.cfg.subnet;
            let keys: Vec<String> = st.pods.keys().cloned().collect();
            let mut out = Vec::new();
            for k in keys {
                let ip = match st.pods[&k].ip.filter(|i| net.contains(*i)) {
                    Some(i) => i,
                    None => {
                        let i = st.allocate(&net)?;
                        if let Some(p) = st.pods.get_mut(&k) {
                            p.ip = Some(i);
                        }
                        i
                    }
                };
                let ip6 = ipam6::address_of(&st, &k);
                out.push((k, ip, ip6));
            }
            self.persist(&st)?;
            out
        };
        for (k, ip, ip6) in pods {
            let v = veth_name(&k);
            if keep.contains(&k)
                && netns_path(&k).exists()
                && Path::new("/sys/class/net").join(&v).exists()
            {
                self.ip(&["link", "set", &v, "master", &br, "up"])?;
                continue;
            }
            self.setup_pod(&k, ip, ip6)?;
        }
        self.apply_rules()?;
        let parked: Vec<(String, Vec<HostPort>)> = self
            .st()
            .parked
            .iter()
            .filter(|(id, _)| running.contains(*id))
            .map(|(id, r)| (id.clone(), r.clone()))
            .collect();
        for (id, rules) in parked {
            if let Err(e) = self.activate(&id, rules) {
                eprintln!("krab: warning: {id}: {e}");
            }
        }
        Ok(())
    }

    pub fn shutdown(&self) {
        let _op = self.op();
        let _ = self.clean_host();
    }

    pub(super) fn restore_owners(&self, owners: &BTreeMap<String, String>) -> io::Result<()> {
        self.st().restore_owners(owners)
    }

    pub async fn dial(
        self: Arc<Self>,
        key: String,
        id: String,
        uid: String,
        port: u16,
    ) -> io::Result<TcpStream> {
        let (send, receive) = tokio::sync::oneshot::channel();
        std::thread::Builder::new().spawn(move || {
            let result = (|| {
                let (ns, ip) = {
                    let _op = self.op();
                    let ip = self.st().dial_ip(&key, &id, &uid).ok_or_else(|| {
                        io::Error::new(io::ErrorKind::NotFound, "pod no longer owns the network")
                    })?;
                    (fs::File::open(netns_path(&key))?, ip)
                };
                Ok::<_, io::Error>((netns_sockets(&ns)?, ip))
            })();
            let _ = send.send(result);
        })?;
        let ((loopback, pod), ip) = receive.await.map_err(io::Error::other)??;
        match loopback.connect((Ipv4Addr::LOCALHOST, port).into()).await {
            Ok(stream) => Ok(stream),
            Err(_) => pod.connect((ip, port).into()).await,
        }
    }

    pub fn reserve_ipv6(
        &self,
        key: &str,
        id: &str,
        uid: &str,
    ) -> io::Result<Option<(Ipv4Addr, Ipv6Addr)>> {
        let _op = self.op();
        let mut st = self.st();
        let pair = ipam6::reserve(&mut st, key, id, uid, &self.cfg.subnet)?;
        if pair.is_some() {
            self.persist(&st)?;
        }
        Ok(pair)
    }

    pub fn attach(&self, key: &str, id: &str, uid: &str, ports: &[PortSpec]) -> io::Result<Attach> {
        let _op = self.op();
        let (ip, ip6) = {
            let mut st = self.st();
            let (ip, ip6) = match ipam6::reserve(&mut st, key, id, uid, &self.cfg.subnet)? {
                Some((ip, ip6)) => (ip, Some(ip6)),
                None => (st.reserve(key, id, uid, &self.cfg.subnet)?, None),
            };
            self.persist(&st)?;
            (ip, ip6)
        };
        let res = (|| -> io::Result<()> {
            let pending = self.st().pending_setup.contains(key);
            if pending || !netns_path(key).try_exists()? {
                self.setup_pod(key, ip, ip6)?;
            }
            let rules = self.port_rules_for(id, ip, ports)?;
            self.activate(id, rules)
        })();
        if let Err(e) = res {
            let gone = {
                let mut st = self.st();
                st.ports.remove(id);
                st.parked.remove(id);
                let gone = st.drop_member(key, id);
                let _ = self.persist(&st);
                gone
            };
            if gone
                && let Err(cleanup) = self
                    .delete_pod_links(key)
                    .and_then(|()| self.clear_pending_setup(key))
            {
                return Err(io::Error::other(format!(
                    "pod network attach failed: {e}; cleanup failed: {cleanup}"
                )));
            }
            return Err(e);
        }
        Ok(Attach {
            ip,
            ip6,
            netns: netns_path(key),
        })
    }

    fn port_rules_for(
        &self,
        id: &str,
        ip: Ipv4Addr,
        ports: &[PortSpec],
    ) -> io::Result<Vec<HostPort>> {
        if !ports.iter().any(|p| p.host_port.is_some_and(|x| x > 0)) {
            return Ok(Vec::new());
        }
        let local: Vec<Ipv4Addr> = parse_addrs(&self.ip(&["-4", "-o", "addr", "show"])?)
            .iter()
            .filter_map(|(_, w)| w.strip_prefix("address ")?.split('/').next()?.parse().ok())
            .collect();
        port_rules(id, ip, ports, &local)
    }

    fn activate(&self, id: &str, rules: Vec<HostPort>) -> io::Result<()> {
        if rules.is_empty() {
            return Ok(());
        }
        let read = |f: &str| fs::read_to_string(f).unwrap_or_default();
        let mut tcp = parse_listeners(&read("/proc/net/tcp"), false);
        tcp.extend(parse_listeners(&read("/proc/net/tcp6"), false));
        let mut udp = parse_listeners(&read("/proc/net/udp"), true);
        udp.extend(parse_listeners(&read("/proc/net/udp6"), true));
        let foreign = run(&self.nft_bin, &["list", "ruleset"])
            .map(|rs| foreign_dnat_ports(&rs, &self.cfg.table()))
            .unwrap_or_default();
        let taken: Vec<HostPort> = self
            .st()
            .ports
            .iter()
            .filter(|(k, _)| k.as_str() != id)
            .flat_map(|(_, v)| v.iter().cloned())
            .collect();
        check_ports(&rules, &taken, &tcp, &udp, &foreign)?;
        let held = rules
            .iter()
            .map(hold_port)
            .collect::<io::Result<Vec<_>>>()?;
        {
            let mut st = self.st();
            let parked = st.parked.remove(id);
            let active = st.ports.insert(id.to_string(), rules.clone());
            if let Err(e) = self.persist(&st) {
                st.ports.remove(id);
                if let Some(active) = active {
                    st.ports.insert(id.to_string(), active);
                }
                if let Some(parked) = parked {
                    st.parked.insert(id.to_string(), parked);
                }
                return Err(e);
            }
        }
        self.holds().insert(id.to_string(), held);
        if let Err(e) = self.apply_rules() {
            self.holds().remove(id);
            let mut st = self.st();
            st.ports.remove(id);
            st.parked.insert(id.to_string(), rules);
            let _ = self.persist(&st);
            return Err(e);
        }
        Ok(())
    }

    pub fn resume(&self, id: &str) -> io::Result<()> {
        let _op = self.op();
        let rules = match self.st().parked.get(id) {
            Some(r) => r.clone(),
            None => return Ok(()),
        };
        self.finish_retiring_ports(id)?;
        self.activate(id, rules)
    }

    pub fn suspend(&self, id: &str) -> io::Result<()> {
        self.suspend_when(id, || true)
    }

    pub(super) fn suspend_when(&self, id: &str, current: impl FnOnce() -> bool) -> io::Result<()> {
        let _op = self.op();
        if current() {
            self.retire_ports(id, true)?;
        }
        Ok(())
    }

    fn retire_ports(&self, id: &str, park: bool) -> io::Result<()> {
        {
            let mut st = self.st();
            if let Some(active) = st.ports.remove(id) {
                let previous = if park {
                    st.parked.insert(id.to_string(), active.clone())
                } else {
                    None
                };
                if let Err(e) = self.persist(&st) {
                    if park {
                        st.parked.remove(id);
                        if let Some(previous) = previous {
                            st.parked.insert(id.to_string(), previous);
                        }
                    }
                    st.ports.insert(id.to_string(), active);
                    return Err(e);
                }
            }
        }
        self.finish_retiring_ports(id)
    }

    fn finish_retiring_ports(&self, id: &str) -> io::Result<()> {
        let held = self.holds().contains_key(id);
        if held {
            self.apply_rules()?;
            self.holds().remove(id);
        }
        Ok(())
    }

    pub fn release(&self, id: &str) -> io::Result<()> {
        let _op = self.op();
        self.retire_ports(id, false)?;
        let (key, previous, addr6) = {
            let st = self.st();
            let key = st.pod_of(id);
            let previous = key.as_ref().and_then(|k| st.pods.get(k)).cloned();
            let addr6 = key.as_ref().and_then(|k| ipam6::address_of(&st, k));
            (key, previous, addr6)
        };
        if let (Some(key), Some(pod)) = (&key, &previous)
            && pod.uid.is_empty()
            && pod.members.len() == 1
        {
            self.delete_pod_links(key)?;
        }
        let mut st = self.st();
        let parked = st.parked.remove(id);
        let pending = key
            .as_ref()
            .is_some_and(|k| st.drop_member(k, id) && st.pending_setup.remove(k));
        if (key.is_some() || parked.is_some())
            && let Err(e) = self.persist(&st)
        {
            if let (Some(key), Some(pod)) = (key, previous) {
                if pending {
                    st.pending_setup.insert(key.clone());
                }
                if let Some(ip6) = addr6 {
                    ipam6::restore_address(&mut st, &key, ip6);
                }
                st.pods.insert(key, pod);
            }
            if let Some(parked) = parked {
                st.parked.insert(id.to_string(), parked);
            }
            return Err(e);
        }
        Ok(())
    }

    pub fn forget(&self, key: &str, uid: &str) -> io::Result<()> {
        let _op = self.op();
        self.forget_locked(key, uid)
    }

    fn forget_locked(&self, key: &str, uid: &str) -> io::Result<()> {
        if !self.st().can_forget(key, uid) {
            return Ok(());
        }
        self.delete_pod_links(key)?;
        let mut st = self.st();
        let addr6 = ipam6::address_of(&st, key);
        if let Some(saved) = st.forget_key(key, uid) {
            let pending = st.pending_setup.remove(key);
            if let Err(e) = self.persist(&st) {
                st.pods.insert(key.to_string(), saved);
                if let Some(ip6) = addr6 {
                    ipam6::restore_address(&mut st, key, ip6);
                }
                if pending {
                    st.pending_setup.insert(key.to_string());
                }
                return Err(e);
            }
        }
        Ok(())
    }

    pub fn reconcile(&self, assigned: &BTreeMap<String, String>) -> io::Result<()> {
        let _op = self.op();
        let stale = self.st().stale_reservations(assigned);
        let mut result = Ok(());
        for (key, uid) in stale {
            if let Err(e) = self.forget_locked(&key, &uid) {
                result = Err(e);
            }
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> NetConfig {
        NetConfig::default()
    }

    #[test]
    fn veth_deletion_accepts_a_disappearing_peer_but_reports_a_remaining_link() {
        let link = std::env::temp_dir().join(format!("krab-veth-delete-{}", std::process::id()));
        fs::write(&link, "").unwrap();
        let error =
            delete_veth_if_present(&link, || Err(io::Error::other("delete failed"))).unwrap_err();
        assert_eq!(error.to_string(), "delete failed");
        delete_veth_if_present(&link, || {
            fs::remove_file(&link).unwrap();
            Err(io::Error::other("device disappeared"))
        })
        .unwrap();
        delete_veth_if_present(&link, || panic!("attempted to delete an absent link")).unwrap();
    }

    #[test]
    fn subnets_parse_and_overlap() {
        let n = Subnet::parse_pod("10.88.0.0/16").unwrap();
        assert_eq!(n.gateway(), Ipv4Addr::new(10, 88, 0, 1));
        assert!(n.contains(Ipv4Addr::new(10, 88, 255, 254)));
        assert!(!n.contains(Ipv4Addr::new(10, 89, 0, 1)));
        assert!(Subnet::parse_pod("10.88.0.1/16").is_err());
        assert!(Subnet::parse_pod("10.88.0.0/30").is_err());
        assert!(Subnet::parse_pod("10.88.0.0").is_err());
        assert!(Subnet::parse_pod("10.88.0.0/33").is_err());
        assert!(n.overlaps(&Subnet::parse("10.88.3.0/24").unwrap()));
        assert!(n.overlaps(&Subnet::parse("10.0.0.0/8").unwrap()));
        assert!(!n.overlaps(&Subnet::parse("10.0.0.0/24").unwrap()));
        assert!(!n.overlaps(&Subnet::parse("169.254.169.254").unwrap()));
        assert!(NetConfig::new("krab0", "10.88.0.0/16").is_ok());
        assert!(NetConfig::new("a-very-long-bridge", "10.88.0.0/16").is_err());
        assert!(NetConfig::new("br 0", "10.88.0.0/16").is_err());
        assert!(NetConfig::new("", "10.88.0.0/16").is_err());
    }

    #[test]
    fn host_overlap_check() {
        let addrs = parse_addrs(
            "1: lo    inet 127.0.0.1/8 scope host lo\\       valid_lft forever\n\
2: ens3    inet 10.0.0.30/24 metric 100 brd 10.0.0.255 scope global dynamic ens3\\       valid_lft 80000sec\n",
        );
        assert_eq!(addrs[1].0, Subnet::parse("10.0.0.0/24").unwrap());
        assert!(addrs[1].1.contains("ens3"));
        let routes = parse_routes(
            "default via 10.0.0.1 dev ens3 proto dhcp src 10.0.0.30 metric 100\n\
10.0.0.0/24 dev ens3 proto kernel scope link src 10.0.0.30 metric 100\n\
169.254.169.254 dev ens3 proto dhcp scope link src 10.0.0.30 metric 100\n\
local 10.0.0.30 dev ens3 table local proto kernel scope host src 10.0.0.30\n\
broadcast 10.0.0.255 dev ens3 table local proto kernel scope link src 10.0.0.30\n\
unreachable 10.88.7.0/24\n",
        );
        assert_eq!(routes.len(), 5);
        let mut all = addrs.clone();
        all.extend(routes.iter().take(4).cloned());
        assert!(check_overlap(&cfg().subnet, &all).is_ok());
        all.extend(routes);
        let e = check_overlap(&cfg().subnet, &all).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::AddrInUse);
        assert!(e.to_string().contains("unreachable") || e.to_string().contains("10.88.7.0/24"));
        assert!(check_overlap(&Subnet::parse_pod("10.0.0.0/16").unwrap(), &addrs).is_err());
        assert_eq!(
            default_devs(
                "default via 10.0.0.1 dev ens3 proto dhcp\ndefault via 10.1.0.1 dev ens4\n"
            ),
            ["ens3", "ens4"]
        );
    }

    #[test]
    fn ipam_allocates_without_reuse_and_persists() {
        let mut st = State::default();
        let net = Subnet::parse_pod("10.88.0.0/29").unwrap();
        let mut got = Vec::new();
        for i in 0..5 {
            let ip = st.allocate(&net).unwrap();
            st.pods.insert(
                format!("ns/p{i}"),
                PodNet {
                    ip: Some(ip),
                    members: BTreeSet::from([format!("c{i}")]),
                    uid: String::new(),
                },
            );
            got.push(ip.to_string());
        }
        assert_eq!(
            got,
            [
                "10.88.0.2",
                "10.88.0.3",
                "10.88.0.4",
                "10.88.0.5",
                "10.88.0.6"
            ]
        );
        assert!(st.allocate(&net).is_err());
        st.pods.remove("ns/p1");
        assert_eq!(st.allocate(&net).unwrap(), Ipv4Addr::new(10, 88, 0, 3));
        st.pods.remove("ns/p3");
        st.pods.remove("ns/p4");
        st.last = 10;
        assert_eq!(st.allocate(&net).unwrap(), Ipv4Addr::new(10, 88, 0, 3));
        assert_eq!(st.pod_of("c2").as_deref(), Some("ns/p2"));
        let j = serde_json::to_vec(&st).unwrap();
        let back: State = serde_json::from_slice(&j).unwrap();
        assert_eq!(back, st);
    }

    #[test]
    fn ipam_resumes_after_restart() {
        let mut st = State::default();
        let net = cfg().subnet;
        let a = st.allocate(&net).unwrap();
        st.pods.insert(
            "ns/a".into(),
            PodNet {
                ip: Some(a),
                members: BTreeSet::new(),
                uid: String::new(),
            },
        );
        let mut back: State = serde_json::from_slice(&serde_json::to_vec(&st).unwrap()).unwrap();
        let b = back.allocate(&net).unwrap();
        assert_ne!(a, b);
        back.pods.remove("ns/a");
        let c = back.allocate(&net).unwrap();
        assert_ne!(c, a);
        assert_ne!(c, b);
    }

    #[test]
    fn reservation_survives_container_replacement() {
        let mut st = State::default();
        let net = cfg().subnet;
        let ip = st.reserve("ns/p", "old", "u1", &net).unwrap();
        assert!(!st.drop_member("ns/p", "old"));
        assert_eq!(st.pods["ns/p"].ip, Some(ip));
        assert!(st.pods["ns/p"].members.is_empty());
        assert_eq!(st.reserve("ns/p", "new", "u1", &net).unwrap(), ip);
        assert_eq!(st.pods["ns/p"].members.len(), 1);
    }

    #[test]
    fn a_new_pod_cannot_inherit_a_live_network_by_name() {
        let mut st = State::default();
        let net = cfg().subnet;
        let ip = st.reserve("ns/p", "shared-id", "u1", &net).unwrap();
        let err = st.reserve("ns/p", "other-id", "u2", &net).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(st.dial_ip("ns/p", "shared-id", "u1"), Some(ip));
        assert_eq!(st.dial_ip("ns/p", "shared-id", "u2"), None);
        assert_eq!(st.dial_ip("ns/p", "other-id", "u1"), None);

        assert!(!st.drop_member("ns/p", "shared-id"));
        assert!(st.forget_key("ns/p", "u1").is_some());
        let new_ip = st.reserve("ns/p", "shared-id", "u2", &net).unwrap();
        assert_ne!(new_ip, ip);
        assert_eq!(st.dial_ip("ns/p", "shared-id", "u1"), None);
        assert_eq!(st.dial_ip("ns/p", "shared-id", "u2"), Some(new_ip));
    }

    #[test]
    fn legacy_state_recovers_ownership_from_loaded_containers() {
        let mut st = State::default();
        let ip = st.reserve("ns/p", "c1", "", &cfg().subnet).unwrap();
        st.restore_owners(&BTreeMap::from([("c1".to_string(), "u1".to_string())]))
            .unwrap();
        assert_eq!(st.dial_ip("ns/p", "c1", "u1"), Some(ip));
        assert_eq!(st.dial_ip("ns/p", "c1", ""), None);
    }

    #[test]
    fn pending_setup_survives_reload_and_blocks_dial() {
        let mut st: State = serde_json::from_str("{}").unwrap();
        let ip = st.reserve("ns/p", "c1", "u1", &cfg().subnet).unwrap();
        st.pending_setup.insert("ns/p".to_string());
        let mut reloaded: State =
            serde_json::from_slice(&serde_json::to_vec(&st).unwrap()).unwrap();

        assert_eq!(reloaded.dial_ip("ns/p", "c1", "u1"), None);
        reloaded.pending_setup.remove("ns/p");
        assert_eq!(reloaded.dial_ip("ns/p", "c1", "u1"), Some(ip));
    }

    #[test]
    fn reservation_released_only_by_matching_uid() {
        let mut st = State::default();
        let net = cfg().subnet;
        st.reserve("ns/p", "old", "u1", &net).unwrap();
        st.drop_member("ns/p", "old");
        assert!(st.forget_key("ns/p", "u2").is_none());
        assert!(st.pods.contains_key("ns/p"));
        assert!(st.forget_key("ns/p", "u1").is_some());
        assert!(!st.pods.contains_key("ns/p"));
        let ip = st.reserve("ns/q", "c1", "u1", &net).unwrap();
        assert!(st.forget_key("ns/q", "u1").is_none());
        assert_eq!(st.pods["ns/q"].ip, Some(ip));
    }

    #[test]
    fn pruning_a_nameless_reservation_frees_ipv6_too() {
        let mut st = State::default();
        let net = cfg().subnet;
        ipam6::adopt(&mut st, Some("fd00:ee::/64")).unwrap();
        let (_, ip6) = ipam6::reserve(&mut st, "ns/p", "c1", "", &net)
            .unwrap()
            .unwrap();
        st.reserve("ns/u", "c2", "u2", &net).unwrap();
        st.pods.get_mut("ns/p").unwrap().members.clear();
        st.prune_empty();
        assert!(!st.pods.contains_key("ns/p"));
        assert_eq!(ipam6::address_of(&st, "ns/p"), None);
        assert!(st.pods.contains_key("ns/u"));
        let (_, fresh) = ipam6::reserve(&mut st, "ns/q", "c3", "u3", &net)
            .unwrap()
            .unwrap();
        assert_ne!(fresh, ip6);
    }

    #[test]
    fn reconcile_drops_reservations_of_replaced_pods() {
        let mut st = State::default();
        let net = cfg().subnet;
        st.reserve("ns/p", "old", "u1", &net).unwrap();
        st.drop_member("ns/p", "old");
        st.reserve("ns/q", "old2", "u2", &net).unwrap();
        st.drop_member("ns/q", "old2");
        let mut assigned = BTreeMap::new();
        assigned.insert("ns/q".to_string(), "u2".to_string());
        let stale = st.stale_reservations(&assigned);
        assert_eq!(stale, vec![("ns/p".to_string(), "u1".to_string())]);
        assert!(st.forget_key(&stale[0].0, &stale[0].1).is_some());
        assert!(st.pods.contains_key("ns/q"));
        assigned.insert("ns/q".to_string(), "u3".to_string());
        assert_eq!(
            st.stale_reservations(&assigned),
            vec![("ns/q".to_string(), "u2".to_string())]
        );
    }

    #[test]
    fn names_are_short_and_stable() {
        let k = "default/web-7d9f-abcde";
        assert_eq!(netns_name(k), netns_name(k));
        assert_ne!(netns_name(k), netns_name("default/other"));
        assert!(veth_name(k).len() <= 15);
        assert!(netns_name(k).starts_with("krab-"));
        assert_eq!(netns_path(k), Path::new("/run/netns").join(netns_name(k)));
    }

    #[test]
    fn policy_tables_are_unique_per_bridge() {
        assert_eq!(policy_table("krab0"), "krab_np");
        assert_eq!(policy_table("br-9"), "krabnp_62722d39");
        assert_ne!(policy_table("br-9"), policy_table("br_9"));
        assert_ne!(policy_table("krab0"), policy_table("Krab0"));
    }

    fn spec(cp: u16, hp: u16, proto: &str, hip: Option<&str>) -> PortSpec {
        PortSpec {
            container_port: cp,
            protocol: proto.into(),
            host_port: Some(hp),
            host_ip: hip.map(str::to_string),
        }
    }

    #[test]
    fn host_ports_validated() {
        let ip = Ipv4Addr::new(10, 88, 0, 2);
        let local = [Ipv4Addr::LOCALHOST, Ipv4Addr::new(10, 0, 0, 30)];
        let r = port_rules(
            "c",
            ip,
            &[
                spec(80, 16510, "TCP", None),
                spec(53, 16511, "UDP", Some("10.0.0.30")),
                PortSpec {
                    container_port: 9000,
                    ..Default::default()
                },
            ],
            &local,
        )
        .unwrap();
        assert_eq!(r.len(), 2);
        assert_eq!(r[1].host_ip, Some(Ipv4Addr::new(10, 0, 0, 30)));
        assert!(port_rules("c", ip, &[spec(1, 2, "SCTP", None)], &local).is_err());
        assert!(port_rules("c", ip, &[spec(1, 2, "TCP", Some("1.2.3.4"))], &local).is_err());
        assert!(port_rules("c", ip, &[spec(1, 2, "TCP", Some("::"))], &local).is_err());
        assert!(
            port_rules(
                "c",
                ip,
                &[
                    spec(1, 2, "TCP", None),
                    spec(3, 2, "TCP", Some("127.0.0.1"))
                ],
                &local
            )
            .is_err()
        );
        let tcp = parse_listeners(
            "  sl  local_address rem_address   st tx_queue rx_queue\n\
   0: 00000000:0050 00000000:0000 0A 00000000:00000000\n\
   1: 0100007F:223D 00000000:0000 0A 00000000:00000000\n\
   2: 1E00000A:A1B2 0A00000A:0016 01 00000000:00000000\n",
            false,
        );
        assert_eq!(tcp, [(None, 80), (Some(Ipv4Addr::LOCALHOST), 8765)]);
        let tcp6 = parse_listeners(
            "  sl  local_address rem_address st\n\
   0: 00000000000000000000000000000000:0016 00000000000000000000000000000000:0000 0A\n\
   1: 00000000000000000000000001000000:1F90 00000000000000000000000000000000:0000 0A\n\
   2: 0000000000000000FFFF00000100007F:4074 00000000000000000000000000000000:0000 0A\n",
            false,
        );
        assert_eq!(tcp6, [(None, 22), (Some(Ipv4Addr::LOCALHOST), 16500)]);
        let busy = |hp: u16, hip: Option<&str>| {
            let r = port_rules("c", ip, &[spec(80, hp, "TCP", hip)], &local).unwrap();
            check_ports(&r, &[], &[tcp.clone(), tcp6.clone()].concat(), &[], &[])
        };
        for hp in [80, 22, 8765, 16500] {
            let e = busy(hp, None).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::AddrInUse);
            assert!(e.to_string().contains("already in use on the host"));
        }
        assert!(busy(8765, Some("10.0.0.30")).is_ok());
        assert!(busy(80, Some("10.0.0.30")).is_err());
        assert!(busy(16510, None).is_ok());
        let mine = port_rules("a", ip, &[spec(80, 16510, "TCP", None)], &local).unwrap();
        let other = port_rules(
            "b",
            Ipv4Addr::new(10, 88, 0, 3),
            &[spec(80, 16510, "TCP", Some("127.0.0.1"))],
            &local,
        )
        .unwrap();
        assert!(check_ports(&other, &mine, &[], &[], &[]).is_err());
        let udp = port_rules("b", ip, &[spec(80, 16510, "UDP", None)], &local).unwrap();
        assert!(check_ports(&udp, &mine, &[], &[], &[]).is_ok());
        assert!(check_ports(&udp, &[], &[], &[(None, 16510)], &[]).is_err());
        let docker = [
            ("tcp".to_string(), 16510, 16510),
            ("any".to_string(), 9000, 9010),
        ];
        let e = check_ports(&mine, &[], &[], &[], &docker).unwrap_err();
        assert!(e.to_string().contains("foreign firewall DNAT"));
        assert!(check_ports(&udp, &[], &[], &[], &docker[..1]).is_ok());
        let r = port_rules("c", ip, &[spec(80, 9005, "UDP", None)], &local).unwrap();
        assert!(check_ports(&r, &[], &[], &[], &docker).is_err());
    }

    #[test]
    fn foreign_dnat_ports_are_found() {
        let rs = "table ip nat {
	chain DOCKER {
		iifname != \"docker0\" meta l4proto tcp tcp dport 8080 counter packets 0 bytes 0 dnat to 172.17.0.2:80
		udp dport { 53, 5000-5002 } dnat to 172.17.0.3
		tcp dport 8443 redirect to :443
		tcp dport 22 accept
		ip daddr 1.2.3.4 dnat to 172.17.0.9
	}
}
table inet krab_krab0 {
	chain prerouting {
		meta nfproto ipv4 fib daddr type local tcp dport 16510 dnat ip to 10.88.0.2:80
	}
}
table inet x {
	chain p {
		th dport 7000 dnat ip to 10.1.1.1
	}
}
";
        assert_eq!(
            foreign_dnat_ports(rs, "krab_krab0"),
            [
                ("tcp".to_string(), 8080, 8080),
                ("udp".to_string(), 53, 53),
                ("udp".to_string(), 5000, 5002),
                ("tcp".to_string(), 8443, 8443),
                ("any".to_string(), 7000, 7000),
            ]
        );
    }

    #[test]
    fn host_port_holds_a_real_socket() {
        let other = TcpListener::bind("127.0.0.1:0").unwrap();
        let busy = other.local_addr().unwrap().port();
        let rule = |hp: u16, ip: Option<Ipv4Addr>, proto: &str| HostPort {
            proto: proto.into(),
            host_port: hp,
            host_ip: ip,
            pod_ip: Ipv4Addr::new(10, 88, 0, 2),
            pod_port: 80,
        };
        assert!(hold_port(&rule(busy, Some(Ipv4Addr::LOCALHOST), "tcp")).is_err());
        if cfg!(target_os = "linux") {
            let e = hold_port(&rule(busy, None, "tcp")).err().unwrap();
            assert!(e.to_string().contains("cannot reserve"));
        }
        let free = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let held = hold_port(&rule(free, Some(Ipv4Addr::LOCALHOST), "tcp")).unwrap();
        assert!(TcpListener::bind(("127.0.0.1", free)).is_err());
        drop(held);
        assert!(TcpListener::bind(("127.0.0.1", free)).is_ok());
        let u = hold_port(&rule(free, Some(Ipv4Addr::LOCALHOST), "udp")).unwrap();
        assert!(UdpSocket::bind(("127.0.0.1", free)).is_err());
        drop(u);
    }

    #[test]
    fn root_lock_is_exclusive() {
        let d = std::env::temp_dir().join(format!("krab-net-lock-{}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        let a = lock_dir(&d).unwrap();
        let e = lock_dir(&d).unwrap_err();
        assert!(e.to_string().contains("another krab instance"));
        drop(a);
        assert!(lock_dir(&d).is_ok());
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn sysctl_restored_only_if_still_ours() {
        assert!(should_restore("1\n"));
        assert!(!should_restore("0\n"));
        assert!(!should_restore("2"));
    }

    #[test]
    fn allow_cidrs_and_reach() {
        let c = cfg()
            .with_allow(&["10.0.0.0/24".into(), "192.168.5.7".into()])
            .unwrap();
        assert_eq!(c.table(), "krab_krab0");
        assert!(c.may_reach(Ipv4Addr::new(10, 0, 0, 2)));
        assert!(c.may_reach(Ipv4Addr::new(192, 168, 5, 7)));
        assert!(!c.may_reach(Ipv4Addr::new(192, 168, 5, 8)));
        assert!(!cfg().may_reach(Ipv4Addr::new(100, 100, 1, 1)));
        assert!(!cfg().may_reach(Ipv4Addr::new(169, 254, 169, 254)));
        assert!(cfg().may_reach(Ipv4Addr::new(1, 1, 1, 1)));
        assert!(cfg().with_allow(&["10.0.0.1/24".into()]).is_err());
        assert!(cfg().with_allow(&["nope".into()]).is_err());
        let s = nft_script(&c, &[], &[], &[], &[]);
        let idx = |p: &str| s.find(p).unwrap();
        assert!(idx("ip daddr 10.0.0.0/24 accept") < idx("ip daddr 10.0.0.0/8 drop"));
        assert!(s.contains("ip daddr 192.168.5.7/32 accept"));
        assert_eq!(
            NetConfig::new("br-x", "10.89.0.0/16").unwrap().table(),
            "krab_br-x"
        );
    }

    #[test]
    fn nft_script_owns_only_its_table() {
        let ports = vec![
            HostPort {
                proto: "tcp".into(),
                host_port: 16510,
                host_ip: None,
                pod_ip: Ipv4Addr::new(10, 88, 0, 2),
                pod_port: 80,
            },
            HostPort {
                proto: "udp".into(),
                host_port: 16511,
                host_ip: Some(Ipv4Addr::new(10, 0, 0, 30)),
                pod_ip: Ipv4Addr::new(10, 88, 0, 3),
                pod_port: 53,
            },
            HostPort {
                proto: "tcp".into(),
                host_port: 16512,
                host_ip: Some(Ipv4Addr::LOCALHOST),
                pod_ip: Ipv4Addr::new(10, 88, 0, 3),
                pod_port: 80,
            },
        ];
        let local = [
            Subnet::parse("172.17.0.0/16").unwrap(),
            Subnet::parse("10.88.0.0/16").unwrap(),
            Subnet::parse("10.0.0.0/8").unwrap(),
            Subnet::parse("203.0.113.0/24").unwrap(),
        ];
        let s = nft_script(&cfg(), &["ens3".into()], &local, &ports, &[]);
        assert!(s.starts_with(
            "table inet krab_krab0 {}\ndelete table inet krab_krab0\ntable inet krab_krab0 {\n"
        ));
        for l in s.lines() {
            let t = l.trim();
            assert!(!t.contains("flush"));
            if t.starts_with("table") || t.starts_with("delete") {
                assert!(
                    t.starts_with("table inet krab_krab0") || t == "delete table inet krab_krab0"
                );
            }
        }
        assert_eq!(
            s.matches("meta nfproto ipv4 fib daddr type local ip daddr != 127.0.0.0/8 tcp dport 16510 dnat ip to 10.88.0.2:80").count(),
            2
        );
        assert_eq!(
            s.matches(
                "meta nfproto ipv4 ip daddr 10.0.0.30 udp dport 16511 dnat ip to 10.88.0.3:53"
            )
            .count(),
            2
        );
        assert_eq!(
            s.matches(
                "meta nfproto ipv4 ip daddr 127.0.0.1 tcp dport 16512 dnat ip to 10.88.0.3:80"
            )
            .count(),
            2
        );
        assert!(s.contains("ip saddr 10.88.0.0/16 oifname != \"krab0\" masquerade"));
        for n in DEFAULT_BLOCK
            .iter()
            .chain(&["172.17.0.0/16", "203.0.113.0/24"])
        {
            assert_eq!(
                s.matches(&format!("iifname \"krab0\" ip daddr {n} drop\n"))
                    .count(),
                1,
                "{n}"
            );
        }
        assert!(!s.contains("ip daddr 10.88.0.0/16 drop"));
        assert!(s.contains("iifname \"krab0\" drop\n"));
        assert!(s.contains("iifname \"ens3\" drop\n"));
        for chain in ["chain input {", "chain forward {"] {
            let body = &s[s.find(chain).unwrap()..];
            let mut rules = body.lines().skip(2).map(str::trim);
            assert_eq!(
                rules.next(),
                Some("iifname \"krab0\" meta nfproto ipv6 drop")
            );
            assert_eq!(
                rules.next(),
                Some("iifname \"krab0\" ip saddr != 10.88.0.0/16 drop")
            );
            assert_eq!(
                rules.next(),
                Some("iifname \"krab0\" ct state invalid drop")
            );
        }
        let idx = |p: &str| s.find(p).unwrap();
        assert!(
            idx("iifname \"krab0\" ip daddr 169.254.0.0/16 drop") < idx("iifname \"krab0\" accept")
        );
        assert!(
            idx("iifname \"krab0\" oifname \"krab0\" accept")
                < idx("iifname \"krab0\" ip daddr 10.0.0.0/8 drop")
        );
        assert!(idx("oifname \"krab0\" ct status dnat accept") < idx("oifname \"krab0\" drop"));
        assert!(!s.contains("nfproto ipv6 iifname"));
        let bare = nft_script(&cfg(), &[], &[], &[], &[]);
        assert!(!bare.contains("dnat ip to"));
        assert!(!bare.contains("ens3"));
    }

    #[test]
    fn pod6_guard_replaces_blanket_drop_with_anti_spoof() {
        let c = cfg().with_pod6("fd00:ee::/64").unwrap();
        let s = nft_script(&c, &[], &[], &[], &[]);
        for chain in ["chain input {", "chain forward {"] {
            let body = &s[s.find(chain).unwrap()..];
            let mut rules = body.lines().skip(2).map(str::trim);
            assert_eq!(
                rules.next(),
                Some(
                    "iifname \"krab0\" meta nfproto ipv6 icmpv6 type { nd-neighbor-solicit, nd-neighbor-advert, nd-router-solicit, nd-router-advert } ip6 saddr fe80::/10 accept"
                )
            );
            assert_eq!(
                rules.next(),
                Some(
                    "iifname \"krab0\" meta nfproto ipv6 icmpv6 type { nd-neighbor-solicit, nd-neighbor-advert } ip6 saddr fd00:ee::/64 accept"
                )
            );
            assert_eq!(
                rules.next(),
                Some("iifname \"krab0\" meta nfproto ipv6 ip6 saddr != fd00:ee::/64 drop")
            );
            assert_eq!(
                rules.next(),
                Some("iifname \"krab0\" ip saddr != 10.88.0.0/16 drop")
            );
            assert_eq!(
                rules.next(),
                Some("iifname \"krab0\" ct state invalid drop")
            );
        }
        assert!(!s.contains("meta nfproto ipv6 drop\n"));
        assert!(s.contains("iifname \"krab0\" oifname \"krab0\" accept"));
        assert!(s.contains("oifname \"krab0\" drop"));
        let masq = "meta nfproto ipv6 iifname \"krab0\" ip6 saddr fd00:ee::/64 oifname != \"krab0\" masquerade\n";
        assert!(s.contains(masq));
        let post = s.find("chain postrouting {").unwrap();
        let input = s.find("chain input {").unwrap();
        let at = s.find(masq).unwrap();
        assert!(post < at && at < input);
        assert!(!s.contains("meta nfproto ipv6 oifname != \"krab0\" drop"));
        let switch = s
            .find("iifname \"krab0\" oifname \"krab0\" accept")
            .unwrap();
        let v4_egress = s.find("iifname \"krab0\" accept\n").unwrap();
        assert!(switch < v4_egress);
    }

    #[test]
    fn cluster_rules_allow_wireguard_ingress_dns_and_keep_pod_ips() {
        let c = NetConfig::new("krab1", "10.42.1.0/24")
            .unwrap()
            .with_cluster("10.42.0.0/16", &["wg-krab".into()], true)
            .unwrap();
        assert_eq!(c.dns_ip(), Some(Ipv4Addr::new(10, 42, 1, 1)));
        let s = nft_script(&c, &["ens3".into()], &[], &[], &[]);
        assert!(s.contains("iifname \"wg-krab\" oifname \"krab1\" ip saddr 10.42.0.0/16 accept\n"));
        let input = &s[s.find("chain input {").unwrap()..s.find("chain forward {").unwrap()];
        assert!(input.contains("iifname \"wg-krab\" ct state established,related accept\n"));
        assert!(input.contains("iifname \"wg-krab\" drop\n"));
        assert!(s.contains(
            "ip saddr 10.42.1.0/24 oifname != \"krab1\" ip daddr != { 10.42.0.0/16 } masquerade"
        ));
        assert!(s.contains("iifname \"krab1\" ip daddr 10.42.1.1 udp dport 53 accept\n"));
        assert!(s.contains("iifname \"krab1\" oifname \"krab1\" ip saddr 10.42.1.0/24 ip daddr 10.42.1.0/24 ct status dnat masquerade"));
        assert!(s.contains("iifname \"krab1\" ip daddr 10.42.0.0/16 accept\n"));
        let idx = |p: &str| s.find(p).unwrap();
        assert!(idx("udp dport 53 accept") < idx("iifname \"krab1\" drop\n"));
        assert!(idx("iifname \"wg-krab\" oifname") < idx("oifname \"krab1\" drop"));
        assert!(
            idx("iifname \"krab1\" ip daddr 10.42.0.0/16 accept")
                < idx("iifname \"krab1\" ip daddr 10.0.0.0/8 drop")
        );
        assert!(
            NetConfig::new("krab1", "10.42.1.0/24")
                .unwrap()
                .with_cluster("10.43.0.0/16", &[], false)
                .is_err()
        );
        assert!(
            NetConfig::new("krab1", "10.42.1.0/24")
                .unwrap()
                .with_cluster("10.42.0.0/16", &["bad name".into()], false)
                .is_err()
        );
        let plain = nft_script(
            &NetConfig::new("krab1", "10.42.1.0/24").unwrap(),
            &[],
            &[],
            &[],
            &[],
        );
        assert!(!plain.contains("dport 53"));
        assert!(!plain.contains("daddr != {"));
    }

    #[test]
    fn flannel_ingress_interface_gets_cluster_ingress_rules() {
        let c = NetConfig::new("krab0", "10.42.1.0/24")
            .unwrap()
            .with_cluster(
                "10.42.0.0/16",
                &["flannel.1".into(), "wg-krab".into()],
                false,
            )
            .unwrap();
        let s = nft_script(&c, &["eth0".into()], &[], &[], &[]);
        let forward = &s[s.find("chain forward {").unwrap()..];
        assert!(
            forward
                .contains("iifname \"flannel.1\" oifname \"krab0\" ip saddr 10.42.0.0/16 accept\n")
        );
        assert!(
            forward
                .contains("iifname \"wg-krab\" oifname \"krab0\" ip saddr 10.42.0.0/16 accept\n")
        );
        let input = &s[s.find("chain input {").unwrap()..s.find("chain forward {").unwrap()];
        assert!(input.contains("iifname \"flannel.1\" ct state established,related accept\n"));
        assert!(input.contains("iifname \"flannel.1\" drop\n"));
    }

    #[test]
    fn cluster_dns_is_reachable_over_gw6_with_pod6() {
        let c = NetConfig::new("krab1", "10.42.1.0/24")
            .unwrap()
            .with_cluster("10.42.0.0/16", &[], true)
            .unwrap()
            .with_pod6("fd00:10:244::/64")
            .unwrap();
        let s = nft_script(&c, &[], &[], &[], &[]);
        let input = &s[s.find("chain input {").unwrap()..s.find("chain forward {").unwrap()];
        let idx = |p: &str| input.find(p).unwrap();
        assert!(input.contains(
            "iifname \"krab1\" meta nfproto ipv6 ip6 daddr fd00:10:244::1 udp dport 53 accept\n"
        ));
        assert!(input.contains(
            "iifname \"krab1\" meta nfproto ipv6 ip6 daddr fd00:10:244::1 tcp dport 53 accept\n"
        ));
        assert!(
            idx("ip6 saddr != fd00:10:244::/64 drop")
                < idx("meta nfproto ipv6 ip6 daddr fd00:10:244::1 udp dport 53 accept"),
            "the anti-spoof guard must run before the dns accept"
        );
        assert!(
            idx("ip6 daddr fd00:10:244::1 tcp dport 53 accept") < idx("iifname \"krab1\" drop")
        );
        let hairpin6 = "iifname \"krab1\" oifname \"krab1\" meta nfproto ipv6 ip6 saddr fd00:10:244::/64 ip6 daddr fd00:10:244::/64 ct status dnat masquerade\n";
        assert!(
            s.contains(hairpin6),
            "dnat'ed pod-to-pod v6 replies must hairpin through the node like v4"
        );
        let post = s.find("chain postrouting {").unwrap();
        let at = s.find(hairpin6).unwrap();
        let dns_chain = s.find("chain input {").unwrap();
        assert!(post < at && at < dns_chain);
        assert!(
            s.find("ip saddr 10.42.1.0/24 ip daddr 10.42.1.0/24 ct status dnat masquerade")
                < Some(at),
            "the v4 hairpin keeps its place before the v6 one"
        );
        let no6 = nft_script(
            &NetConfig::new("krab1", "10.42.1.0/24")
                .unwrap()
                .with_cluster("10.42.0.0/16", &[], true)
                .unwrap(),
            &[],
            &[],
            &[],
            &[],
        );
        assert!(!no6.contains("nfproto ipv6 ip6 daddr"));
        assert!(!no6.contains("ip6 saddr fd00:10:244::/64 ip6 daddr fd00:10:244::/64"));
        let no_dns = nft_script(
            &NetConfig::new("krab1", "10.42.1.0/24")
                .unwrap()
                .with_cluster("10.42.0.0/16", &[], false)
                .unwrap()
                .with_pod6("fd00:10:244::/64")
                .unwrap(),
            &[],
            &[],
            &[],
            &[],
        );
        assert!(!no_dns.contains("dport 53"));
    }

    #[test]
    fn ipv6_egress_is_contained_like_ipv4() {
        let c = NetConfig::new("krab1", "10.42.1.0/24")
            .unwrap()
            .with_cluster("10.42.0.0/16", &[], true)
            .unwrap()
            .with_pod6("fd00:10:244::/64")
            .unwrap();
        let s = nft_script(&c, &[], &[], &[], &[]);
        let forward = &s[s.find("chain forward {").unwrap()..];
        for n in DEFAULT_BLOCK6 {
            assert_eq!(
                forward
                    .matches(&format!(
                        "\t\tiifname \"krab1\" meta nfproto ipv6 ip6 daddr {n} drop\n"
                    ))
                    .count(),
                1,
                "{n}"
            );
        }
        assert!(
            forward.find("iifname \"krab1\" oifname \"krab1\" accept")
                < forward.find("meta nfproto ipv6 ip6 daddr fc00::/7 drop"),
            "pod-to-pod traffic must bypass the containment block"
        );
        assert!(
            forward.find("meta nfproto ipv6 ip6 daddr ff00::/8 drop")
                < forward.find("\t\tiifname \"krab1\" accept\n"),
            "the block must run before the terminal accept"
        );
        let no6 = nft_script(
            &NetConfig::new("krab1", "10.42.1.0/24")
                .unwrap()
                .with_cluster("10.42.0.0/16", &[], true)
                .unwrap(),
            &[],
            &[],
            &[],
            &[],
        );
        assert!(!no6.contains("ip6 daddr"));
    }

    #[test]
    fn cluster6_opens_the_mesh_for_pod_ipv6() {
        let c = NetConfig::new("krab1", "10.42.1.0/24")
            .unwrap()
            .with_pod6("fd00:10:244:1::/64")
            .unwrap()
            .with_cluster("10.42.0.0/16", &["wg-krab".into()], true)
            .unwrap()
            .with_cluster6("fd00:10:244::/48")
            .unwrap();
        let s = nft_script(&c, &[], &[], &[], &[]);
        assert!(s.contains("iifname \"wg-krab\" oifname \"krab1\" meta nfproto ipv6 ip6 saddr fd00:10:244::/48 accept\n"));
        assert!(s.contains(
            "meta nfproto ipv6 iifname \"krab1\" ip6 saddr fd00:10:244:1::/64 oifname != \"krab1\" ip6 daddr != { fd00:10:244::/48 } masquerade\n"
        ));
        let forward = &s[s.find("chain forward {").unwrap()..];
        assert!(
            forward
                .find("iifname \"krab1\" meta nfproto ipv6 ip6 daddr fd00:10:244::/48 accept")
                .unwrap()
                < forward
                    .find("meta nfproto ipv6 ip6 daddr fc00::/7 drop")
                    .unwrap(),
            "the cluster's pod IPv6 supernet must cross before the ULA block"
        );
        assert!(
            NetConfig::new("krab1", "10.42.1.0/24")
                .unwrap()
                .with_cluster("10.42.0.0/16", &[], false)
                .unwrap()
                .with_cluster6("fd00:10:244::/48")
                .is_err(),
            "--cluster-cidr6 needs the node's own pod IPv6 subnet"
        );
        assert!(
            NetConfig::new("krab1", "10.42.1.0/24")
                .unwrap()
                .with_pod6("fd00:10:244:1::/64")
                .unwrap()
                .with_cluster6("fd00:10:244:1::/48")
                .is_err(),
            "--cluster-cidr6 must be a network address"
        );
        assert!(
            NetConfig::new("krab1", "10.42.1.0/24")
                .unwrap()
                .with_pod6("fd00:10:244:1::/64")
                .unwrap()
                .with_cluster6("fd00:10:245::/48")
                .is_err(),
            "--cluster-cidr6 must contain the pod IPv6 subnet"
        );
        assert!(
            NetConfig::new("krab1", "10.42.1.0/24")
                .unwrap()
                .with_pod6("fd00:10:244:1::/64")
                .unwrap()
                .with_cluster6("fd00:10:244:1::/64")
                .is_ok(),
            "the node's own subnet may be the whole cluster"
        );
    }

    #[test]
    fn trusted_sources_may_open_connections_to_pods() {
        let c = NetConfig::new("krab1", "10.42.1.0/24")
            .unwrap()
            .with_trust(&["172.28.0.2".into(), "192.168.0.0/24".into()])
            .unwrap();
        let s = nft_script(&c, &["eth0".into()], &[], &[], &[]);
        assert!(s.contains("ip saddr 172.28.0.2/32 oifname \"krab1\" accept\n"));
        assert!(s.contains("ip saddr 192.168.0.0/24 oifname \"krab1\" accept\n"));
        let idx = |p: &str| s.find(p).unwrap();
        assert!(
            idx("oifname \"krab1\" ct state invalid drop") < idx("ip saddr 172.28.0.2/32 oifname")
        );
        assert!(idx("ip saddr 172.28.0.2/32 oifname") < idx("oifname \"krab1\" drop"));
        assert!(
            NetConfig::new("krab1", "10.42.1.0/24")
                .unwrap()
                .with_trust(&["10.0.0.1/24".into()])
                .is_err()
        );
        let plain = nft_script(
            &NetConfig::new("krab1", "10.42.1.0/24").unwrap(),
            &[],
            &[],
            &[],
            &[],
        );
        assert!(!plain.contains("ip saddr 172"));
    }

    #[test]
    fn cluster_nodes_may_open_connections_to_pods() {
        let c = cfg();
        let s = nft_script(
            &c,
            &[],
            &[],
            &[],
            &[Ipv4Addr::new(172, 32, 89, 2), Ipv4Addr::new(172, 32, 89, 5)],
        );
        assert!(
            s.contains("ip saddr { 172.32.89.2, 172.32.89.5 } oifname \"krab0\" accept\n"),
            "{s}"
        );
        let idx = |p: &str| s.find(p).unwrap();
        assert!(idx("oifname \"krab0\" ct state invalid drop") < idx("ip saddr { 172.32.89"));
        assert!(idx("ip saddr { 172.32.89") < idx("oifname \"krab0\" drop"));
        // The pod's reply back to a cluster node must keep the pod IP: a
        // masqueraded answer carries the wrong address and the node's socket
        // rejects it, so the node addresses join the masquerade exclusion.
        assert!(
            s.contains("oifname != \"krab0\" ip daddr != { 172.32.89.2, 172.32.89.5 } masquerade"),
            "{s}"
        );
        // The pod's reply to a node address must also survive the forward
        // chain itself: node addresses usually sit in a blocked private
        // range, so the accept for them has to precede those drops.
        assert!(
            s.contains("iifname \"krab0\" ip daddr { 172.32.89.2, 172.32.89.5 } accept\n"),
            "{s}"
        );
        let idx = |p: &str| s.find(p).unwrap();
        assert!(
            idx("ip daddr { 172.32.89.2, 172.32.89.5 } accept")
                < idx("iifname \"krab0\" ip daddr 172.16.0.0/12 drop")
        );
        assert!(idx("iifname \"krab0\" ip daddr { 172.32.89") < idx("iifname \"krab0\" accept\n"));
        let plain = nft_script(&c, &[], &[], &[], &[]);
        assert!(!plain.contains("ip saddr { 172"));
        assert!(!plain.contains("ip daddr != {"));
        assert!(!plain.contains("ip daddr { 172"));
    }

    #[test]
    fn pods_may_reach_selected_host_ports() {
        let c = NetConfig::new("krab1", "10.42.1.0/24")
            .unwrap()
            .with_host_ports(&[10250]);
        let s = nft_script(&c, &[], &[], &[], &[]);
        assert!(s.contains("iifname \"krab1\" tcp dport 10250 accept\n"));
        let idx = |p: &str| s.find(p).unwrap();
        assert!(idx("tcp dport 10250 accept") < idx("iifname \"krab1\" drop\n"));
        let plain = nft_script(
            &NetConfig::new("krab1", "10.42.1.0/24").unwrap(),
            &[],
            &[],
            &[],
            &[],
        );
        assert!(!plain.contains("tcp dport"));
    }

    #[test]
    fn cluster_dns_overrides_host_resolver() {
        let ns = pod_resolv_with(
            Some((Ipv4Addr::new(10, 42, 1, 1), None)),
            "nameserver 8.8.4.4\n",
            "",
            |_| true,
        );
        assert_eq!(ns, "nameserver 10.42.1.1\n");
        let dual = pod_resolv_with(
            Some((
                Ipv4Addr::new(10, 42, 1, 1),
                Some(Ipv6Addr::new(0xfd00, 0x10, 0x244, 0, 0, 0, 0, 1)),
            )),
            "nameserver 8.8.4.4\n",
            "",
            |_| true,
        );
        assert_eq!(dual, "nameserver 10.42.1.1\nnameserver fd00:10:244::1\n");
        let host = pod_resolv_with(None, "nameserver 8.8.4.4\n", "", |_| true);
        assert_eq!(host, "nameserver 8.8.4.4\n");
    }

    #[test]
    fn detects_foreign_forward_reject() {
        let rs = "table ip filter {\n\tchain INPUT {\n\t\ttype filter hook input priority filter; policy accept;\n\t\tcounter reject with icmp type host-prohibited\n\t}\n\tchain FORWARD {\n\t\ttype filter hook forward priority filter; policy accept;\n\t\tcounter packets 0 bytes 0 reject with icmp type host-prohibited\n\t}\n}\ntable ip6 filter {\n\tchain FORWARD {\n\t\ttype filter hook forward priority filter; policy accept;\n\t}\n}\ntable inet krab_krab0 {\n\tchain forward {\n\t\ttype filter hook forward priority filter; policy accept;\n\t\toifname \"krab0\" drop\n\t}\n}\ntable inet fw {\n\tchain fwd {\n\t\ttype filter hook forward priority 0; policy drop;\n\t}\n}\n";
        assert_eq!(
            foreign_forward_blocks(rs, "krab_krab0"),
            ["table ip filter chain FORWARD", "table inet fw chain fwd"]
        );
        assert_eq!(foreign_forward_blocks(rs, "other").len(), 3);
        assert!(foreign_forward_blocks("", "krab_krab0").is_empty());
        let opened = rs.replace(
            "policy accept;\n\t\tcounter packets 0",
            "policy accept;\n\t\tiifname \"krab0\"  counter packets 1 bytes 2 accept\n\t\tcounter packets 0",
        );
        assert_eq!(
            foreign_forward_blocks(&opened, "krab_krab0"),
            ["table inet fw chain fwd"]
        );
        assert_eq!(foreign_forward_blocks(&opened, "krab_br1").len(), 3);
    }

    #[test]
    fn pod_resolv_skips_unreachable_servers() {
        let c = cfg();
        let reach = |ip| c.may_reach(ip);
        assert_eq!(
            pod_resolv(
                "nameserver 127.0.0.53\noptions edns0\n",
                "nameserver 10.0.0.2\nnameserver 169.254.169.254\n",
                reach
            ),
            "nameserver 1.1.1.1\nnameserver 8.8.8.8\n"
        );
        let open = cfg().with_allow(&["10.0.0.2".into()]).unwrap();
        assert_eq!(
            pod_resolv(
                "nameserver 127.0.0.53\n",
                "nameserver 10.0.0.2\nnameserver 169.254.169.254\n",
                |ip| open.may_reach(ip)
            ),
            "nameserver 10.0.0.2\n"
        );
        assert_eq!(
            pod_resolv(
                "nameserver 127.0.0.53\n",
                "nameserver 169.254.169.254\nnameserver fe80::1\n",
                reach
            ),
            "nameserver 1.1.1.1\nnameserver 8.8.8.8\n"
        );
        assert_eq!(
            pod_resolv(
                "nameserver 9.9.9.9\nnameserver ::1\nnameserver 2606:4700::1111\n",
                "",
                reach
            ),
            "nameserver 9.9.9.9\n"
        );
    }

    #[test]
    fn adopted_pods_keep_their_network() {
        let addrs = parse_addrs(
            "3: krab0    inet 10.88.0.1/16 brd 10.88.255.255 scope global krab0\n2: eth0    inet 10.0.0.30/24 scope global eth0\n",
        );
        let routes = parse_routes("10.88.0.0/16 dev krab0 proto kernel scope link src 10.88.0.1\n");
        let mut existing: Vec<(Subnet, String)> = addrs
            .into_iter()
            .chain(routes)
            .filter(|(_, w)| !own_entry(w, "krab0"))
            .collect();
        let net = Subnet::parse("10.88.0.0/16").unwrap();
        check_overlap(&net, &existing).unwrap();
        existing.extend(parse_routes("10.88.0.0/16 dev krab1 scope link\n"));
        assert!(check_overlap(&net, &existing).is_err());
        assert!(!own_entry("address 10.88.0.1/16 on krab00", "krab0"));
        let mut pods = BTreeMap::new();
        let pod = |m: &[&str]| PodNet {
            ip: Some(Ipv4Addr::new(10, 88, 0, 2)),
            members: m.iter().map(|x| x.to_string()).collect(),
            uid: String::new(),
        };
        pods.insert("ns/a".to_string(), pod(&["a1", "a2"]));
        pods.insert("ns/b".to_string(), pod(&["b1"]));
        let running: BTreeSet<String> = ["a2".to_string()].into();
        assert_eq!(
            kept_pods(&pods, &running),
            BTreeSet::from(["ns/a".to_string()])
        );
        assert!(kept_pods(&pods, &BTreeSet::new()).is_empty());
    }

    #[test]
    fn ingress_iface_entries_stay_out_of_the_overlap_guard() {
        let a = "address 10.42.1.0/32 on flannel.1";
        assert!(host_entry(a, "krab0", &["flannel.1".to_string()]));
        assert!(host_entry(
            a,
            "krab0",
            &["wg-krab".to_string(), "flannel.1".to_string()]
        ));
        assert!(!host_entry(a, "krab0", &[]));
        assert!(!host_entry(
            "address 10.42.1.9/32 on eth0",
            "krab0",
            &["flannel.1".to_string()]
        ));
        let existing: Vec<(Subnet, String)> = parse_addrs(
            "5: flannel.1  inet 10.42.1.0/32 scope global flannel.1\n2: eth0    inet 10.42.1.9/24 scope global eth0\n",
        )
        .into_iter()
        .filter(|(_, w)| !host_entry(w, "krab0", &["flannel.1".to_string()]))
        .collect();
        check_overlap(&Subnet::parse("10.42.1.0/24").unwrap(), &existing).unwrap_err();
        let flannel_only: Vec<(Subnet, String)> =
            parse_addrs("5: flannel.1  inet 10.42.1.0/32 scope global flannel.1\n")
                .into_iter()
                .filter(|(_, w)| !host_entry(w, "krab0", &["flannel.1".to_string()]))
                .collect();
        check_overlap(&Subnet::parse("10.42.1.0/24").unwrap(), &flannel_only).unwrap();
    }

    #[cfg(target_os = "linux")]
    fn in_netns<T: Send + 'static>(key: &str, f: impl FnOnce() -> T + Send + 'static) -> T {
        use std::os::fd::AsRawFd;
        let p = netns_path(key);
        std::thread::spawn(move || {
            let fd = fs::File::open(p).unwrap();
            assert_eq!(
                unsafe { libc::setns(fd.as_raw_fd(), libc::CLONE_NEWNET) },
                0
            );
            f()
        })
        .join()
        .unwrap()
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore]
    fn pod_network_end_to_end() {
        use std::io::Read;
        use std::net::{SocketAddr, TcpListener, TcpStream};
        use std::time::Duration;
        let dir = std::env::temp_dir().join(format!("krab-net-e2e-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let bridge = std::env::var("KRAB_NET_BRIDGE").unwrap_or_else(|_| "krabt0".into());
        let subnet = std::env::var("KRAB_NET_SUBNET").unwrap_or_else(|_| "10.199.0.0/24".into());
        let port: u16 = std::env::var("KRAB_NET_PORT")
            .ok()
            .and_then(|p| p.parse().ok())
            .unwrap_or(16590);
        let mut net = Net::open(
            &dir,
            NetConfig::new(&bridge, &subnet)
                .unwrap()
                .with_pod6("fd00:ee::/64")
                .unwrap(),
        )
        .unwrap();
        net.start(&BTreeSet::new(), &BTreeSet::new()).unwrap();
        let a = net
            .attach(
                "t/a",
                "krab_t_a_c",
                "",
                &[
                    spec(80, port, "TCP", Some("127.0.0.1")),
                    spec(80, port + 2, "TCP", None),
                ],
            )
            .unwrap();
        let partial_ip = {
            let mut st = net.st();
            let ip = st
                .reserve("t/b", "krab_t_b_c", "ub", &net.cfg.subnet)
                .unwrap();
            st.pending_setup.insert("t/b".to_string());
            net.persist(&st).unwrap();
            ip
        };
        net.ip(&["netns", "add", &netns_name("t/b")]).unwrap();
        let b = net.attach("t/b", "krab_t_b_c", "ub", &[]).unwrap();
        assert_eq!(b.ip, partial_ip);
        assert!(net.st().pending_setup.is_empty());
        assert_ne!(a.ip, b.ip);
        let (a6, b6) = (a.ip6.unwrap(), b.ip6.unwrap());
        assert_ne!(a6, b6);
        assert!(
            net.ip(&[
                "-n",
                &netns_name("t/a"),
                "-6",
                "addr",
                "show",
                "dev",
                "eth0"
            ])
            .unwrap()
            .contains(&a6.to_string())
        );
        assert!(a.netns.exists() && b.netns.exists());
        let busy = net.attach("t/c", "krab_t_c_c", "", &[spec(80, port, "TCP", None)]);
        assert!(busy.is_err());
        assert!(!netns_path("t/c").exists());
        let l = in_netns("t/a", || TcpListener::bind("0.0.0.0:80").unwrap());
        l.set_nonblocking(true).unwrap();
        let (stop, stopped) = std::sync::mpsc::channel();
        let srv = std::thread::spawn(move || {
            loop {
                match l.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.write_all(b"ok");
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        if stopped.recv_timeout(Duration::from_millis(10))
                            != Err(std::sync::mpsc::RecvTimeoutError::Timeout)
                        {
                            break;
                        }
                    }
                    Err(e) => panic!("test server accept failed: {e}"),
                }
            }
        });
        fn get_once(addr: SocketAddr) -> io::Result<[u8; 2]> {
            let mut s = TcpStream::connect_timeout(&addr, Duration::from_secs(2))?;
            s.set_read_timeout(Some(Duration::from_secs(1)))?;
            let mut out = [0; 2];
            s.read_exact(&mut out)?;
            Ok(out)
        }
        let get = |addr: SocketAddr| -> io::Result<[u8; 2]> {
            let started = std::time::Instant::now();
            loop {
                match get_once(addr) {
                    Err(e)
                        if e.kind() == io::ErrorKind::WouldBlock
                            && started.elapsed() < Duration::from_secs(10) =>
                    {
                        std::thread::sleep(Duration::from_millis(50));
                    }
                    other => return other,
                }
            }
        };
        assert_eq!(get(SocketAddr::from((a.ip, 80))).unwrap(), *b"ok");
        assert_eq!(
            get(SocketAddr::from(([127, 0, 0, 1], port))).unwrap(),
            *b"ok"
        );
        assert!(TcpListener::bind(("127.0.0.1", port)).is_err());
        assert!(TcpListener::bind(("0.0.0.0", port + 2)).is_err());
        assert_ne!(
            get(SocketAddr::from(([127, 0, 0, 1], port + 2))).unwrap_or_default(),
            *b"ok"
        );
        let state_path = std::mem::replace(&mut net.state_path, dir.join("missing/state"));
        assert!(net.suspend("krab_t_a_c").is_err());
        assert!(net.st().ports.contains_key("krab_t_a_c"));
        assert!(!net.st().parked.contains_key("krab_t_a_c"));
        net.state_path = state_path;

        let nft = std::mem::replace(&mut net.nft_bin, "/bin/false".into());
        assert!(net.suspend("krab_t_a_c").is_err());
        assert!(net.holds().contains_key("krab_t_a_c"));
        assert!(TcpListener::bind(("127.0.0.1", port)).is_err());
        net.nft_bin = nft;

        net.suspend("krab_t_a_c").unwrap();
        assert!(get(SocketAddr::from(([127, 0, 0, 1], port))).is_err());
        drop(TcpListener::bind(("127.0.0.1", port)).unwrap());
        net.resume("krab_t_a_c").unwrap();
        let aip = a.ip;
        let pod_to_pod = in_netns("t/b", move || {
            let mut s =
                TcpStream::connect_timeout(&SocketAddr::from((aip, 80)), Duration::from_secs(2))?;
            let mut out = String::new();
            s.read_to_string(&mut out)?;
            Ok::<_, io::Error>(out)
        });
        assert_eq!(pod_to_pod.unwrap(), "ok");
        stop.send(()).unwrap();
        srv.join().unwrap();
        let l6 = in_netns("t/a", || {
            TcpListener::bind(SocketAddr::from((Ipv6Addr::UNSPECIFIED, 80))).unwrap()
        });
        let v6 = std::thread::spawn(move || {
            let (mut s, _) = l6.accept().unwrap();
            s.write_all(b"v6").unwrap();
        });
        let got6 = in_netns("t/b", move || {
            let started = std::time::Instant::now();
            loop {
                match TcpStream::connect_timeout(
                    &SocketAddr::from((a6, 80)),
                    Duration::from_secs(2),
                )
                .and_then(|mut s| {
                    s.set_read_timeout(Some(Duration::from_secs(1)))?;
                    let mut out = [0; 2];
                    s.read_exact(&mut out)?;
                    Ok(out)
                }) {
                    Ok(out) => return Ok(out),
                    Err(e) if started.elapsed() < Duration::from_secs(10) => {
                        std::thread::sleep(Duration::from_millis(50));
                        let _ = e;
                    }
                    Err(e) => return Err(e),
                }
            }
        });
        assert_eq!(got6.unwrap(), *b"v6");
        v6.join().unwrap();
        assert!(
            net.ip(&["-n", &netns_name("t/b"), "-6", "route", "show", "default"])
                .unwrap()
                .contains("fd00:ee::1")
        );
        net.ip(&["netns", "add", "krab-ext6"]).unwrap();
        net.ip(&[
            "link",
            "add",
            "krabx0",
            "type",
            "veth",
            "peer",
            "name",
            "eth0",
            "netns",
            "krab-ext6",
        ])
        .unwrap();
        net.ip(&["-6", "addr", "add", "2001:db8:ff::1/64", "dev", "krabx0"])
            .unwrap();
        net.ip(&["link", "set", "krabx0", "up"]).unwrap();
        net.ip(&["-n", "krab-ext6", "link", "set", "eth0", "up"])
            .unwrap();
        net.ip(&[
            "-n",
            "krab-ext6",
            "-6",
            "addr",
            "add",
            "2001:db8:ff::2/64",
            "dev",
            "eth0",
        ])
        .unwrap();
        net.ip(&[
            "-n",
            "krab-ext6",
            "-6",
            "route",
            "add",
            "default",
            "via",
            "2001:db8:ff::1",
        ])
        .unwrap();
        let ext = std::thread::spawn(move || {
            let fd = fs::File::open(format!("{NETNS_DIR}/krab-ext6")).unwrap();
            assert_eq!(
                unsafe { libc::setns(fd.as_raw_fd(), libc::CLONE_NEWNET) },
                0
            );
            let l = TcpListener::bind(SocketAddr::from((Ipv6Addr::UNSPECIFIED, port + 3))).unwrap();
            l.set_nonblocking(true).unwrap();
            let started = std::time::Instant::now();
            loop {
                match l.accept() {
                    Ok((mut s, peer)) => {
                        s.write_all(b"v6").unwrap();
                        return Some(peer);
                    }
                    Err(e)
                        if e.kind() == io::ErrorKind::WouldBlock
                            && started.elapsed() < Duration::from_secs(8) =>
                    {
                        std::thread::sleep(Duration::from_millis(50));
                    }
                    Err(_) => return None,
                }
            }
        });
        let nat66 = in_netns("t/b", move || {
            let started = std::time::Instant::now();
            loop {
                match TcpStream::connect_timeout(
                    &SocketAddr::from(("2001:db8:ff::2".parse::<Ipv6Addr>().unwrap(), port + 3)),
                    Duration::from_secs(2),
                )
                .and_then(|mut s| {
                    s.set_read_timeout(Some(Duration::from_secs(1)))?;
                    let mut out = [0; 2];
                    s.read_exact(&mut out)?;
                    Ok(out)
                }) {
                    Ok(out) => return Ok(out),
                    Err(e) if started.elapsed() < Duration::from_secs(8) => {
                        std::thread::sleep(Duration::from_millis(50));
                        let _ = e;
                    }
                    Err(e) => return Err(e),
                }
            }
        });
        assert_eq!(nat66.unwrap(), *b"v6");
        let peer = ext.join().unwrap().map(|p| p.ip());
        let host_addrs = ["fd00:ee::1", "2001:db8:ff::1"];
        assert!(
            peer.is_some_and(|ip| host_addrs.contains(&ip.to_string().as_str())),
            "pod egress must arrive with one of the node addresses {host_addrs:?}, got {peer:?}"
        );
        net.ip(&["netns", "del", "krab-ext6"]).unwrap();
        let host = TcpListener::bind(("0.0.0.0", port + 1)).unwrap();
        let gw = NetConfig::new(&bridge, &subnet).unwrap().subnet.gateway();
        let blocked = in_netns("t/b", move || {
            [
                SocketAddr::from((gw, port + 1)),
                SocketAddr::from(([169, 254, 169, 254], 80)),
                SocketAddr::from(([127, 0, 0, 1], port + 1)),
                SocketAddr::from(("fd00:ee::1".parse::<Ipv6Addr>().unwrap(), port + 1)),
            ]
            .map(|a| TcpStream::connect_timeout(&a, Duration::from_secs(2)).is_err())
        });
        assert_eq!(blocked, [true, true, true, true]);
        drop(host);
        if std::env::var("KRAB_NET_EGRESS").is_ok() {
            let out = in_netns("t/b", || {
                TcpStream::connect_timeout(
                    &SocketAddr::from(([1, 1, 1, 1], 443)),
                    Duration::from_secs(3),
                )
                .map(|_| ())
            });
            assert!(out.is_ok(), "egress: {out:?}");
        }
        let c2 = net.attach("t/b", "krab_t_b_c2", "ub", &[]).unwrap();
        assert_eq!(c2.ip, b.ip);
        assert_eq!(c2.ip6, b.ip6);
        net.release("krab_t_b_c").unwrap();
        assert!(netns_path("t/b").exists());
        net.release("krab_t_b_c2").unwrap();
        assert!(netns_path("t/b").exists());
        assert!(net.pod_ip("t/b").is_some());
        net.forget("t/b", "other").unwrap();
        assert!(netns_path("t/b").exists());
        net.forget("t/b", "ub").unwrap();
        assert!(!netns_path("t/b").exists());
        assert!(net.pod_ip("t/b").is_none());
        let pair6 = net.reserve_ipv6("t/a", "krab_t_a_c", "").unwrap();
        assert_eq!(
            pair6,
            Some((a.ip, "fd00:ee::2".parse::<Ipv6Addr>().unwrap()))
        );
        net.suspend("krab_t_a_c").unwrap();
        let state_path = std::mem::replace(&mut net.state_path, dir.join("missing/state"));
        assert!(net.release("krab_t_a_c").is_err());
        {
            let st = net.st();
            assert_eq!(st.pods.get("t/a").and_then(|p| p.ip), Some(a.ip));
            assert_eq!(ipam6::address_of(&st, "t/a"), pair6.map(|p| p.1));
        }
        net.state_path = state_path;
        net.release("krab_t_a_c").unwrap();
        assert!(net.pod_ip("t/a").is_none());
        assert!(ipam6::address_of(&net.st(), "t/a").is_none());
        assert!(!netns_path("t/a").exists() && !netns_path("t/b").exists());
        net.shutdown();
        assert!(!Path::new("/sys/class/net").join(&bridge).exists());
        assert!(
            run(
                &net.nft_bin,
                &["list", "table", "inet", &format!("krab_{bridge}")]
            )
            .is_err()
        );
        fs::remove_dir_all(&dir).unwrap();
    }
}
