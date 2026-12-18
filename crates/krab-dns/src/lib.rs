use std::collections::HashMap;
use std::fmt;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::{RwLock, Semaphore};

pub const CLASS_IN: u16 = 1;
pub const TYPE_A: u16 = 1;
pub const TYPE_CNAME: u16 = 5;
pub const TYPE_PTR: u16 = 12;
pub const TYPE_AAAA: u16 = 28;
pub const TYPE_SRV: u16 = 33;

pub const NOERROR: u16 = 0;
pub const FORMERR: u16 = 1;
pub const SERVFAIL: u16 = 2;
pub const NXDOMAIN: u16 = 3;
pub const NOTIMP: u16 = 4;
pub const REFUSED: u16 = 5;

const MAX_NAME_LEN: usize = 253;
const MAX_LABEL_LEN: usize = 63;
const HEADER_LEN: usize = 12;
const MAX_PACKET: usize = 512;
const MAX_TCP_PACKET: usize = 65535;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DnsError {
    Truncated,
    BadQuestionCount,
    BadLabelLength,
    BadNameLength,
    BadLabel,
    BadPointer,
}

impl fmt::Display for DnsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let msg = match self {
            DnsError::Truncated => "truncated dns packet",
            DnsError::BadQuestionCount => "expected exactly one question",
            DnsError::BadLabelLength => "label longer than 63 bytes",
            DnsError::BadNameLength => "name longer than 253 bytes",
            DnsError::BadLabel => "invalid label",
            DnsError::BadPointer => "invalid or looping compression pointer",
        };
        f.write_str(msg)
    }
}

impl std::error::Error for DnsError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Query {
    pub id: u16,
    pub name: String,
    pub qtype: u16,
    pub qclass: u16,
    pub rd: bool,
}

fn normalize(name: &str) -> String {
    name.trim_end_matches('.').to_ascii_lowercase()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SrvRecord {
    pub priority: u16,
    pub weight: u16,
    pub port: u16,
    pub target: String,
}

#[derive(Clone, Default)]
pub struct Records {
    ips: Arc<RwLock<HashMap<String, Vec<IpAddr>>>>,
    srv: Arc<RwLock<HashMap<String, Vec<SrvRecord>>>>,
    ptr: Arc<RwLock<HashMap<String, Vec<String>>>>,
    cname: Arc<RwLock<HashMap<String, String>>>,
}

impl Records {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn set(&self, name: &str, ips: Vec<IpAddr>) {
        self.ips.write().await.insert(normalize(name), ips);
    }

    pub async fn remove(&self, name: &str) {
        self.ips.write().await.remove(&normalize(name));
    }

    pub async fn get(&self, name: &str) -> Option<Vec<IpAddr>> {
        self.ips.read().await.get(&normalize(name)).cloned()
    }

    pub async fn set_srv(&self, name: &str, records: Vec<SrvRecord>) {
        self.srv.write().await.insert(normalize(name), records);
    }

    pub async fn remove_srv(&self, name: &str) {
        self.srv.write().await.remove(&normalize(name));
    }

    pub async fn get_srv(&self, name: &str) -> Option<Vec<SrvRecord>> {
        self.srv.read().await.get(&normalize(name)).cloned()
    }

    pub async fn set_ptr(&self, name: &str, targets: Vec<String>) {
        self.ptr.write().await.insert(normalize(name), targets);
    }

    pub async fn remove_ptr(&self, name: &str) {
        self.ptr.write().await.remove(&normalize(name));
    }

    pub async fn get_ptr(&self, name: &str) -> Option<Vec<String>> {
        self.ptr.read().await.get(&normalize(name)).cloned()
    }

    pub async fn set_cname(&self, name: &str, target: String) {
        self.cname.write().await.insert(normalize(name), target);
    }

    pub async fn remove_cname(&self, name: &str) {
        self.cname.write().await.remove(&normalize(name));
    }

    pub async fn get_cname(&self, name: &str) -> Option<String> {
        self.cname.read().await.get(&normalize(name)).cloned()
    }

    pub async fn srv_under(&self, name: &str) -> Vec<SrvRecord> {
        let dot = format!(".{}", normalize(name));
        let store = self.srv.read().await;
        let mut keys: Vec<&String> = store
            .keys()
            .filter(|k| k.ends_with(&dot))
            .collect::<Vec<_>>();
        keys.sort_unstable();
        keys.into_iter().flat_map(|k| store[k].clone()).collect()
    }
}

fn label_ok(label: &[u8]) -> bool {
    label
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || *b == b'-' || *b == b'_' || *b == b'*')
}

fn read_name(buf: &[u8], pos: &mut usize) -> Result<String, DnsError> {
    let mut name = String::new();
    let mut p = *pos;
    let mut resume = None;
    let mut targets: Vec<usize> = Vec::new();
    loop {
        let Some(&tag) = buf.get(p) else {
            return Err(DnsError::Truncated);
        };
        if tag & 0xC0 == 0xC0 {
            let Some(&lo) = buf.get(p + 1) else {
                return Err(DnsError::Truncated);
            };
            let target = (usize::from(tag & 0x3F) << 8) | usize::from(lo);
            if target < HEADER_LEN || target >= buf.len() || targets.contains(&target) {
                return Err(DnsError::BadPointer);
            }
            if resume.is_none() {
                resume = Some(p + 2);
            }
            targets.push(target);
            p = target;
            continue;
        }
        if tag == 0 {
            break;
        }
        let len = usize::from(tag);
        if len > MAX_LABEL_LEN {
            return Err(DnsError::BadLabelLength);
        }
        let start = p + 1;
        let Some(raw) = buf.get(start..start + len) else {
            return Err(DnsError::Truncated);
        };
        if !label_ok(raw) {
            return Err(DnsError::BadLabel);
        }
        let label = std::str::from_utf8(raw).map_err(|_| DnsError::BadLabel)?;
        let extra = len + usize::from(!name.is_empty());
        if name.len() + extra > MAX_NAME_LEN {
            return Err(DnsError::BadNameLength);
        }
        if !name.is_empty() {
            name.push('.');
        }
        name.push_str(label);
        p = start + len;
    }
    *pos = resume.unwrap_or(p + 1);
    Ok(normalize(&name))
}

pub fn parse_query(buf: &[u8]) -> Result<Query, DnsError> {
    if buf.len() < HEADER_LEN {
        return Err(DnsError::Truncated);
    }
    let id = u16::from_be_bytes([buf[0], buf[1]]);
    let flags = u16::from_be_bytes([buf[2], buf[3]]);
    let qdcount = u16::from_be_bytes([buf[4], buf[5]]);
    if qdcount != 1 {
        return Err(DnsError::BadQuestionCount);
    }
    let mut pos = HEADER_LEN;
    let name = read_name(buf, &mut pos)?;
    let Some(rest) = buf.get(pos..pos + 4) else {
        return Err(DnsError::Truncated);
    };
    Ok(Query {
        id,
        name,
        qtype: u16::from_be_bytes([rest[0], rest[1]]),
        qclass: u16::from_be_bytes([rest[2], rest[3]]),
        rd: flags & 0x0100 != 0,
    })
}

fn encode_name(name: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(name.len() + 2);
    if !name.is_empty() {
        let mut total = 0usize;
        for label in name.split('.') {
            let len = label.len();
            if len == 0 || len > MAX_LABEL_LEN {
                return None;
            }
            total += len + 1;
            if total > MAX_NAME_LEN + 1 {
                return None;
            }
            out.push(len as u8);
            out.extend_from_slice(label.as_bytes());
        }
    }
    out.push(0);
    Some(out)
}

fn record_family(ip: &IpAddr) -> (u16, usize) {
    match ip {
        IpAddr::V4(_) => (TYPE_A, 4),
        IpAddr::V6(_) => (TYPE_AAAA, 16),
    }
}

pub fn build_response(query: &Query, rcode: u16, answers: &[IpAddr]) -> Vec<u8> {
    build_response_sized(query, rcode, answers, MAX_PACKET)
}

fn short_header(query: &Query, rcode: u16) -> Vec<u8> {
    let mut out = Vec::with_capacity(HEADER_LEN);
    out.extend_from_slice(&query.id.to_be_bytes());
    out.extend_from_slice(&(0x8000 | (rcode & 0x000F)).to_be_bytes());
    out.extend_from_slice(&[0u8; 8]);
    out
}

fn rr_header(encoded: &[u8], rdtype: u16, rdlen: usize) -> Vec<u8> {
    let mut rr = Vec::with_capacity(encoded.len() + 10 + rdlen);
    rr.extend_from_slice(encoded);
    rr.extend_from_slice(&rdtype.to_be_bytes());
    rr.extend_from_slice(&CLASS_IN.to_be_bytes());
    rr.extend_from_slice(&5u32.to_be_bytes());
    rr.extend_from_slice(&(rdlen as u16).to_be_bytes());
    rr
}

fn ip_rr(encoded: &[u8], ip: &IpAddr) -> Vec<u8> {
    let (rdtype, rdlen) = record_family(ip);
    let mut rr = rr_header(encoded, rdtype, rdlen);
    match ip {
        IpAddr::V4(ip) => rr.extend_from_slice(&ip.octets()),
        IpAddr::V6(ip) => rr.extend_from_slice(&ip.octets()),
    }
    rr
}

fn assemble_response(
    query: &Query,
    rcode: u16,
    encoded: &[u8],
    rrs: &[Vec<u8>],
    max_packet: usize,
) -> Vec<u8> {
    let mut budget = max_packet.saturating_sub(HEADER_LEN + encoded.len() + 4);
    let mut count = 0;
    for rr in rrs {
        if rr.len() > budget {
            break;
        }
        budget -= rr.len();
        count += 1;
    }
    let mut out = Vec::with_capacity(HEADER_LEN + encoded.len() + 4 + count * 40);
    out.extend_from_slice(&query.id.to_be_bytes());
    let mut flags = 0x8000 | 0x0080 | (rcode & 0x000F);
    if query.rd {
        flags |= 0x0100;
    }
    if rcode == NOERROR && count < rrs.len() {
        flags |= 0x0200;
    }
    out.extend_from_slice(&flags.to_be_bytes());
    out.extend_from_slice(&1u16.to_be_bytes());
    out.extend_from_slice(&(count as u16).to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(encoded);
    out.extend_from_slice(&query.qtype.to_be_bytes());
    out.extend_from_slice(&query.qclass.to_be_bytes());
    for rr in &rrs[..count] {
        out.extend_from_slice(rr);
    }
    out
}

pub fn build_response_sized(
    query: &Query,
    rcode: u16,
    answers: &[IpAddr],
    max_packet: usize,
) -> Vec<u8> {
    let encoded = match encode_name(&query.name) {
        Some(encoded) => encoded,
        None => return short_header(query, rcode),
    };
    let rrs: Vec<Vec<u8>> = if rcode == NOERROR {
        answers.iter().map(|ip| ip_rr(&encoded, ip)).collect()
    } else {
        Vec::new()
    };
    assemble_response(query, rcode, &encoded, &rrs, max_packet)
}

pub fn build_response_srv(
    query: &Query,
    rcode: u16,
    answers: &[SrvRecord],
    max_packet: usize,
) -> Vec<u8> {
    let encoded = match encode_name(&query.name) {
        Some(encoded) => encoded,
        None => return short_header(query, rcode),
    };
    let rrs: Vec<Vec<u8>> = if rcode == NOERROR {
        answers
            .iter()
            .filter_map(|answer| {
                let target = encode_name(&normalize(&answer.target))?;
                let mut rr = rr_header(&encoded, TYPE_SRV, 6 + target.len());
                rr.extend_from_slice(&answer.priority.to_be_bytes());
                rr.extend_from_slice(&answer.weight.to_be_bytes());
                rr.extend_from_slice(&answer.port.to_be_bytes());
                rr.extend_from_slice(&target);
                Some(rr)
            })
            .collect()
    } else {
        Vec::new()
    };
    assemble_response(query, rcode, &encoded, &rrs, max_packet)
}

pub fn build_response_ptr(
    query: &Query,
    rcode: u16,
    answers: &[String],
    max_packet: usize,
) -> Vec<u8> {
    let encoded = match encode_name(&query.name) {
        Some(encoded) => encoded,
        None => return short_header(query, rcode),
    };
    let rrs: Vec<Vec<u8>> = if rcode == NOERROR {
        answers
            .iter()
            .filter_map(|target| {
                let target = encode_name(&normalize(target))?;
                let mut rr = rr_header(&encoded, TYPE_PTR, target.len());
                rr.extend_from_slice(&target);
                Some(rr)
            })
            .collect()
    } else {
        Vec::new()
    };
    assemble_response(query, rcode, &encoded, &rrs, max_packet)
}

pub fn build_response_cname(
    query: &Query,
    chain: &[String],
    ips: &[(String, IpAddr)],
    max_packet: usize,
) -> Vec<u8> {
    let encoded = match encode_name(&query.name) {
        Some(encoded) => encoded,
        None => return short_header(query, NOERROR),
    };
    let mut rrs: Vec<Vec<u8>> = Vec::new();
    for hop in chain.windows(2) {
        let Some(owner) = encode_name(&normalize(&hop[0])) else {
            continue;
        };
        let Some(target) = encode_name(&normalize(&hop[1])) else {
            continue;
        };
        let mut rr = rr_header(&owner, TYPE_CNAME, target.len());
        rr.extend_from_slice(&target);
        rrs.push(rr);
    }
    for (name, ip) in ips {
        let (rtype, data) = match ip {
            IpAddr::V4(v4) => (TYPE_A, v4.octets().to_vec()),
            IpAddr::V6(v6) => (TYPE_AAAA, v6.octets().to_vec()),
        };
        if let Some(rr_name) = encode_name(&normalize(name)) {
            let mut rr = rr_header(&rr_name, rtype, data.len());
            rr.extend_from_slice(&data);
            rrs.push(rr);
        }
    }
    assemble_response(query, NOERROR, &encoded, &rrs, max_packet)
}

pub fn reverse_name(ip: &IpAddr) -> String {
    match ip {
        IpAddr::V4(ip) => {
            let o = ip.octets();
            format!("{}.{}.{}.{}.in-addr.arpa", o[3], o[2], o[1], o[0])
        }
        IpAddr::V6(ip) => {
            let mut labels = Vec::with_capacity(32);
            for b in ip.octets() {
                labels.push(format!("{:x}", b >> 4));
                labels.push(format!("{:x}", b & 0x0F));
            }
            labels.reverse();
            format!("{}.ip6.arpa", labels.join("."))
        }
    }
}

/// Upstream resolver for out-of-zone queries. Swappable while the server
/// runs: the agent points it at the cluster DNS service while that service
/// has ready endpoints and back at the node resolver without them. An empty
/// upstream answers REFUSED out of zone, as before.
#[derive(Clone, Debug, Default)]
pub struct Upstream {
    addr: Arc<std::sync::RwLock<Option<SocketAddr>>>,
}

impl Upstream {
    pub fn new(addr: SocketAddr) -> Self {
        Self {
            addr: Arc::new(std::sync::RwLock::new(Some(addr))),
        }
    }

    pub fn set(&self, addr: SocketAddr) {
        let mut guard = self.addr.write().unwrap_or_else(|e| e.into_inner());
        *guard = Some(addr);
    }

    pub fn clear(&self) {
        let mut guard = self.addr.write().unwrap_or_else(|e| e.into_inner());
        *guard = None;
    }

    pub fn addr(&self) -> Option<SocketAddr> {
        *self.addr.read().unwrap_or_else(|e| e.into_inner())
    }
}

#[derive(Debug, Clone)]
pub struct Config {
    pub zone_suffix: String,
    pub upstream: Upstream,
    pub upstream_timeout: Duration,
    pub tcp_idle_timeout: Duration,
    /// Queries a single UDP source may take at once (0 drops all UDP queries).
    pub udp_per_source_burst: u32,
    /// Tokens a UDP source's bucket regains per second (0 never refills).
    pub udp_per_source_qps: u32,
    /// How many UDP sources the bucket table tracks at most.
    pub udp_source_table_cap: usize,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            zone_suffix: String::new(),
            upstream: Upstream::default(),
            upstream_timeout: Duration::from_secs(3),
            tcp_idle_timeout: DEFAULT_TCP_IDLE_TIMEOUT,
            udp_per_source_burst: 300,
            udp_per_source_qps: 100,
            udp_source_table_cap: 8192,
        }
    }
}

fn in_zone(name: &str, suffix: &str, dot_suffix: &str) -> bool {
    !suffix.is_empty() && (name == suffix || name.ends_with(dot_suffix))
}

pub fn is_reverse(name: &str) -> bool {
    let name = normalize(name);
    name.ends_with(".in-addr.arpa") || name.ends_with(".ip6.arpa")
}

async fn forward(
    packet: &[u8],
    upstream: SocketAddr,
    id: u16,
    timeout: Duration,
) -> Option<Vec<u8>> {
    let bind: SocketAddr = if upstream.is_ipv4() {
        ([0, 0, 0, 0], 0).into()
    } else {
        ([0, 0, 0, 0, 0, 0, 0, 0], 0).into()
    };
    let socket = UdpSocket::bind(bind).await.ok()?;
    socket.connect(upstream).await.ok()?;
    socket.send(packet).await.ok()?;
    let mut buf = vec![0u8; 1536];
    let len = tokio::time::timeout(timeout, socket.recv(&mut buf))
        .await
        .ok()?
        .ok()?;
    if len < HEADER_LEN {
        return None;
    }
    let mut response = buf[..len].to_vec();
    response[0..2].copy_from_slice(&id.to_be_bytes());
    Some(response)
}

fn encode_query(name: &str, qtype: u16) -> Option<Vec<u8>> {
    let encoded = encode_name(name)?;
    let mut out = Vec::with_capacity(HEADER_LEN + encoded.len() + 4);
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&0x0100u16.to_be_bytes());
    out.extend_from_slice(&1u16.to_be_bytes());
    out.extend_from_slice(&[0, 0, 0, 0, 0, 0]);
    out.extend_from_slice(&encoded);
    out.extend_from_slice(&qtype.to_be_bytes());
    out.extend_from_slice(&CLASS_IN.to_be_bytes());
    Some(out)
}

type CnameHops = Vec<(String, String)>;
type AddressedNames = Vec<(String, IpAddr)>;

/// A/AAAA RRs and CNAME hops from an upstream response's answer section.
/// Answers stop at the first malformed record; the rest of the packet is
/// ignored.
fn extract_answers(buf: &[u8], want: u16) -> (CnameHops, AddressedNames) {
    if buf.len() < HEADER_LEN {
        return (Vec::new(), Vec::new());
    }
    let qdcount = u16::from_be_bytes([buf[4], buf[5]]) as usize;
    let ancount = u16::from_be_bytes([buf[6], buf[7]]) as usize;
    let mut pos = HEADER_LEN;
    for _ in 0..qdcount {
        if read_name(buf, &mut pos).is_err() {
            return (Vec::new(), Vec::new());
        }
        if buf.get(pos..pos + 4).is_none() {
            return (Vec::new(), Vec::new());
        }
        pos += 4;
    }
    let mut aliases = Vec::new();
    let mut out = Vec::new();
    for _ in 0..ancount {
        let Ok(name) = read_name(buf, &mut pos) else {
            break;
        };
        let Some(head) = buf.get(pos..pos + 10) else {
            break;
        };
        let rtype = u16::from_be_bytes([head[0], head[1]]);
        let rclass = u16::from_be_bytes([head[2], head[3]]);
        let rdlen = u16::from_be_bytes([head[8], head[9]]) as usize;
        let data_at = pos + 10;
        let Some(data) = buf.get(data_at..data_at + rdlen) else {
            break;
        };
        pos += 10 + rdlen;
        if rclass != CLASS_IN {
            continue;
        }
        if rtype == TYPE_CNAME {
            let mut target_pos = data_at;
            if let Ok(target) = read_name(buf, &mut target_pos) {
                aliases.push((name, target));
            }
            continue;
        }
        if rtype != want {
            continue;
        }
        let ip = match (want, rdlen) {
            (TYPE_A, 4) => IpAddr::from(<[u8; 4]>::try_from(data).unwrap()),
            (TYPE_AAAA, 16) => IpAddr::from(<[u8; 16]>::try_from(data).unwrap()),
            _ => continue,
        };
        out.push((name, ip));
    }
    (aliases, out)
}

/// Extends a chain of alias names with the upstream's own CNAME hops that
/// lead to an answer's owner, so every owner in the answer has its CNAME.
fn extend_chain(mut chain: Vec<String>, aliases: &CnameHops, ips: &AddressedNames) -> Vec<String> {
    let tail = chain.last().cloned().unwrap_or_default();
    let Some(owner) = ips
        .iter()
        .map(|(name, _)| normalize(name))
        .find(|name| *name != tail)
    else {
        return chain;
    };
    let mut hops = Vec::new();
    let mut current = tail;
    for _ in 0..8 {
        let Some(next) = aliases
            .iter()
            .find(|(name, _)| normalize(name) == current)
            .map(|(_, target)| normalize(target))
        else {
            return chain;
        };
        if next == current || hops.contains(&next) || chain.contains(&next) {
            return chain;
        }
        hops.push(next.clone());
        current = next;
        if current == owner {
            chain.extend(hops);
            return chain;
        }
    }
    chain
}

/// Resolves an ExternalName target like the cluster DNS it replaces: the
/// target is followed through in-zone records and CNAME chains first, then
/// looked up once through the upstream. Returns the alias chain from the
/// queried name to the answers so the response carries every CNAME hop, as
/// CoreDNS returns them.
async fn alias_answers(
    from: &str,
    target: &str,
    qtype: u16,
    records: &Records,
    upstream: &Upstream,
    timeout: Duration,
) -> (Vec<String>, AddressedNames) {
    let mut chain = vec![normalize(from), normalize(target)];
    for _ in 0..8 {
        let name = chain[chain.len() - 1].clone();
        if let Some(ips) = records.get(&name).await {
            let ips = ips
                .into_iter()
                .filter(|ip| match qtype {
                    TYPE_AAAA => ip.is_ipv6(),
                    _ => ip.is_ipv4(),
                })
                .map(|ip| (name.clone(), ip))
                .collect();
            return (chain, ips);
        }
        if let Some(next) = records.get_cname(&name).await {
            let next = normalize(&next);
            if chain.contains(&next) {
                return (chain, Vec::new());
            }
            chain.push(next);
            continue;
        }
        let Some(addr) = upstream.addr() else {
            return (chain, Vec::new());
        };
        let Some(packet) = encode_query(&name, qtype) else {
            return (chain, Vec::new());
        };
        return match forward(&packet, addr, 0, timeout).await {
            Some(response) => {
                let (aliases, ips) = extract_answers(&response, qtype);
                let chain = extend_chain(chain, &aliases, &ips);
                (chain, ips)
            }
            None => (chain, Vec::new()),
        };
    }
    (chain, Vec::new())
}

async fn zone_response(
    query: &Query,
    records: &Records,
    cfg: &Config,
    max_packet: usize,
) -> Vec<u8> {
    if matches!(query.qtype, TYPE_A | TYPE_AAAA | TYPE_CNAME)
        && let Some(target) = records.get_cname(&query.name).await
    {
        let (chain, ips) = if matches!(query.qtype, TYPE_A | TYPE_AAAA) {
            alias_answers(
                &query.name,
                &target,
                query.qtype,
                records,
                &cfg.upstream,
                cfg.upstream_timeout,
            )
            .await
        } else {
            (vec![query.name.clone(), target], Vec::new())
        };
        return build_response_cname(query, &chain, &ips, max_packet);
    }
    if query.qtype == TYPE_SRV {
        if let Some(srvs) = records.get_srv(&query.name).await {
            return build_response_srv(query, NOERROR, &srvs, max_packet);
        }
        let under = records.srv_under(&query.name).await;
        if !under.is_empty() {
            return build_response_srv(query, NOERROR, &under, max_packet);
        }
        if records.get(&query.name).await.is_some()
            || records.get_cname(&query.name).await.is_some()
        {
            return build_response_sized(query, NOERROR, &[], max_packet);
        }
        return build_response_sized(query, NXDOMAIN, &[], max_packet);
    }
    let ips = records.get(&query.name).await;
    match ips {
        Some(ips) if query.qtype == TYPE_A => {
            let v4: Vec<IpAddr> = ips.into_iter().filter(IpAddr::is_ipv4).collect();
            build_response_sized(query, NOERROR, &v4, max_packet)
        }
        Some(ips) if query.qtype == TYPE_AAAA => {
            let v6: Vec<IpAddr> = ips.into_iter().filter(IpAddr::is_ipv6).collect();
            build_response_sized(query, NOERROR, &v6, max_packet)
        }
        Some(_) => build_response_sized(query, NOERROR, &[], max_packet),
        None => build_response_sized(query, NXDOMAIN, &[], max_packet),
    }
}

const MAX_CONCURRENT_FORWARDS: usize = 64;
const MAX_CONCURRENT_TCP_CONNS: usize = 256;
const DEFAULT_TCP_IDLE_TIMEOUT: Duration = Duration::from_secs(30);

pub async fn serve(socket: UdpSocket, records: Records, cfg: Config) {
    let permits = Arc::new(Semaphore::new(MAX_CONCURRENT_FORWARDS));
    if let Ok(addr) = socket.local_addr() {
        let records = records.clone();
        let cfg = cfg.clone();
        let permits = Arc::clone(&permits);
        tokio::spawn(async move {
            let listener = loop {
                match TcpListener::bind(addr).await {
                    Ok(listener) => break listener,
                    Err(_) => tokio::time::sleep(Duration::from_secs(2)).await,
                }
            };
            serve_tcp(listener, records, cfg, permits).await;
        });
    }
    serve_udp(socket, records, cfg, permits).await;
}

fn recv_backoff(consecutive: u32) -> Option<Duration> {
    (consecutive >= 4).then(|| {
        let shift = (consecutive - 4).min(7);
        Duration::from_millis(50u64 << shift).min(Duration::from_secs(5))
    })
}

struct Bucket {
    tokens: f64,
    last: tokio::time::Instant,
}

impl Bucket {
    fn refilled_tokens(&self, now: tokio::time::Instant, refill: f64) -> f64 {
        self.tokens + now.duration_since(self.last).as_secs_f64() * refill
    }
}

const UDP_SOURCE_PRUNE_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Default)]
struct UdpSourceBudget {
    buckets: HashMap<IpAddr, Bucket>,
    last_prune: Option<tokio::time::Instant>,
}

impl UdpSourceBudget {
    fn allows(&mut self, cfg: &Config, src: IpAddr, now: tokio::time::Instant) -> bool {
        let burst = cfg.udp_per_source_burst as f64;
        let refill = cfg.udp_per_source_qps as f64;
        let cap = cfg.udp_source_table_cap;
        if burst == 0.0 || cap == 0 {
            return false;
        }
        if let Some(bucket) = self.buckets.get_mut(&src) {
            bucket.tokens = bucket.refilled_tokens(now, refill).min(burst);
            bucket.last = now;
            if bucket.tokens >= 1.0 {
                bucket.tokens -= 1.0;
                return true;
            }
            return false;
        }
        if self.buckets.len() >= cap {
            if refill == 0.0
                || self
                    .last_prune
                    .is_some_and(|last| now.duration_since(last) < UDP_SOURCE_PRUNE_INTERVAL)
            {
                return false;
            }
            self.last_prune = Some(now);
            self.buckets
                .retain(|_, bucket| bucket.refilled_tokens(now, refill) < burst);
            if self.buckets.len() >= cap {
                return false;
            }
        }
        self.buckets.insert(
            src,
            Bucket {
                tokens: burst - 1.0,
                last: now,
            },
        );
        true
    }
}

async fn serve_udp(socket: UdpSocket, records: Records, cfg: Config, permits: Arc<Semaphore>) {
    let suffix = normalize(&cfg.zone_suffix);
    let dot_suffix = format!(".{suffix}");
    let upstream_timeout = cfg.upstream_timeout;
    let socket = Arc::new(socket);
    let mut udp_budget = UdpSourceBudget::default();
    let mut buf = vec![0u8; MAX_PACKET];
    let mut recv_fails = 0u32;
    loop {
        let from = match socket.recv_from(&mut buf).await {
            Ok(v) => {
                recv_fails = 0;
                v
            }
            Err(_) => {
                recv_fails = recv_fails.saturating_add(1);
                if let Some(d) = recv_backoff(recv_fails) {
                    tokio::time::sleep(d).await;
                }
                continue;
            }
        };
        let (len, src) = from;
        if len == 0 {
            continue;
        }
        let Ok(query) = parse_query(&buf[..len]) else {
            continue;
        };
        if !udp_budget.allows(&cfg, src.ip(), tokio::time::Instant::now()) {
            continue;
        }
        if query.qclass != CLASS_IN {
            let response = build_response(&query, NOTIMP, &[]);
            let _ = socket.send_to(&response, src).await;
            continue;
        }
        if query.qtype == TYPE_PTR
            && is_reverse(&query.name)
            && let Some(targets) = records.get_ptr(&query.name).await
        {
            let response = build_response_ptr(&query, NOERROR, &targets, MAX_PACKET);
            let _ = socket.send_to(&response, src).await;
            continue;
        }
        if in_zone(&query.name, &suffix, &dot_suffix) {
            let flattening = matches!(query.qtype, TYPE_A | TYPE_AAAA)
                && records.get_cname(&query.name).await.is_some();
            if !flattening {
                let response = zone_response(&query, &records, &cfg, MAX_PACKET).await;
                let _ = socket.send_to(&response, src).await;
                continue;
            }
            let Ok(permit) = Arc::clone(&permits).try_acquire_owned() else {
                let response = build_response(&query, SERVFAIL, &[]);
                let _ = socket.send_to(&response, src).await;
                continue;
            };
            let records = records.clone();
            let cfg = cfg.clone();
            let socket = Arc::clone(&socket);
            tokio::spawn(async move {
                let response = zone_response(&query, &records, &cfg, MAX_PACKET).await;
                let _ = socket.send_to(&response, src).await;
                drop(permit);
            });
            continue;
        }
        let Some(upstream) = cfg.upstream.addr() else {
            let response = build_response(&query, REFUSED, &[]);
            let _ = socket.send_to(&response, src).await;
            continue;
        };
        let Ok(permit) = Arc::clone(&permits).try_acquire_owned() else {
            let response = build_response(&query, SERVFAIL, &[]);
            let _ = socket.send_to(&response, src).await;
            continue;
        };
        let packet = buf[..len].to_vec();
        let socket = Arc::clone(&socket);
        tokio::spawn(async move {
            let response = match forward(&packet, upstream, query.id, upstream_timeout).await {
                Some(response) => response,
                None => build_response(&query, SERVFAIL, &[]),
            };
            let _ = socket.send_to(&response, src).await;
            drop(permit);
        });
    }
}

async fn serve_tcp(listener: TcpListener, records: Records, cfg: Config, permits: Arc<Semaphore>) {
    let suffix = normalize(&cfg.zone_suffix);
    let dot_suffix = format!(".{suffix}");
    let conns = Arc::new(Semaphore::new(MAX_CONCURRENT_TCP_CONNS));
    let mut accept_fails = 0u32;
    loop {
        let (stream, _src) = match listener.accept().await {
            Ok(v) => {
                accept_fails = 0;
                v
            }
            Err(_) => {
                accept_fails = accept_fails.saturating_add(1);
                if let Some(d) = recv_backoff(accept_fails) {
                    tokio::time::sleep(d).await;
                }
                continue;
            }
        };
        let Ok(conn_permit) = Arc::clone(&conns).try_acquire_owned() else {
            continue;
        };
        let records = records.clone();
        let cfg = cfg.clone();
        let permits = Arc::clone(&permits);
        let suffix = suffix.clone();
        let dot_suffix = dot_suffix.clone();
        tokio::spawn(async move {
            let _conn_permit = conn_permit;
            let mut stream = stream;
            loop {
                let mut len_buf = [0u8; 2];
                if read_exact_timeout(&mut stream, &mut len_buf, cfg.tcp_idle_timeout)
                    .await
                    .is_err()
                {
                    return;
                }
                let len = usize::from(u16::from_be_bytes(len_buf));
                if !(HEADER_LEN..=MAX_TCP_PACKET).contains(&len) {
                    return;
                }
                let mut buf = vec![0u8; len];
                if read_exact_timeout(&mut stream, &mut buf, cfg.tcp_idle_timeout)
                    .await
                    .is_err()
                {
                    return;
                }
                let Ok(query) = parse_query(&buf) else {
                    return;
                };
                let response = if query.qclass != CLASS_IN {
                    build_response_sized(&query, NOTIMP, &[], MAX_TCP_PACKET)
                } else if query.qtype == TYPE_PTR
                    && is_reverse(&query.name)
                    && let Some(targets) = records.get_ptr(&query.name).await
                {
                    build_response_ptr(&query, NOERROR, &targets, MAX_TCP_PACKET)
                } else if in_zone(&query.name, &suffix, &dot_suffix) {
                    zone_response(&query, &records, &cfg, MAX_TCP_PACKET).await
                } else if let Some(upstream) = cfg.upstream.addr() {
                    let Ok(_permit) = Arc::clone(&permits).try_acquire_owned() else {
                        let response = build_response_sized(&query, SERVFAIL, &[], MAX_TCP_PACKET);
                        if write_frame_timeout(&mut stream, &response, cfg.tcp_idle_timeout)
                            .await
                            .is_err()
                        {
                            return;
                        }
                        continue;
                    };
                    match forward(&buf, upstream, query.id, cfg.upstream_timeout).await {
                        Some(response) => response,
                        None => build_response_sized(&query, SERVFAIL, &[], MAX_TCP_PACKET),
                    }
                } else {
                    build_response_sized(&query, REFUSED, &[], MAX_TCP_PACKET)
                };
                if write_frame_timeout(&mut stream, &response, cfg.tcp_idle_timeout)
                    .await
                    .is_err()
                {
                    return;
                }
            }
        });
    }
}

async fn read_exact_timeout(
    stream: &mut TcpStream,
    buf: &mut [u8],
    timeout: Duration,
) -> std::io::Result<()> {
    match tokio::time::timeout(timeout, stream.read_exact(buf)).await {
        Ok(r) => r.map(|_| ()),
        Err(_) => Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "idle TCP connection",
        )),
    }
}

async fn write_frame_timeout(
    stream: &mut TcpStream,
    response: &[u8],
    timeout: Duration,
) -> std::io::Result<()> {
    match tokio::time::timeout(timeout, write_frame(stream, response)).await {
        Ok(r) => r,
        Err(_) => Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "unread TCP response",
        )),
    }
}

async fn write_frame(stream: &mut TcpStream, response: &[u8]) -> std::io::Result<()> {
    let len = response.len().min(u16::MAX as usize) as u16;
    stream.write_all(&len.to_be_bytes()).await?;
    stream.write_all(&response[..usize::from(len)]).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, Ipv6Addr};

    #[test]
    fn recv_backoff_grows_and_caps() {
        for n in 0..4 {
            assert_eq!(recv_backoff(n), None);
        }
        assert_eq!(recv_backoff(4), Some(Duration::from_millis(50)));
        assert_eq!(recv_backoff(5), Some(Duration::from_millis(100)));
        assert_eq!(recv_backoff(10), Some(Duration::from_millis(3200)));
        assert_eq!(recv_backoff(10_000), Some(Duration::from_secs(5)));
    }

    #[test]
    fn max_length_name_response_keeps_the_question_section() {
        let name = "a.".repeat(126) + "a";
        assert_eq!(name.len(), 253);
        let q = build_query(7, &name, TYPE_A);
        let query = parse_query(&q).unwrap();
        assert_eq!(query.name, name);
        let resp = build_response(&query, NXDOMAIN, &[]);
        assert_eq!(rcode(&resp), NXDOMAIN);
        assert_eq!(u16::from_be_bytes([resp[4], resp[5]]), 1, "QDCOUNT");
        assert!(resp.len() > HEADER_LEN);
    }

    fn build_query(id: u16, name: &str, qtype: u16) -> Vec<u8> {
        let mut v = vec![0u8; HEADER_LEN];
        v[0..2].copy_from_slice(&id.to_be_bytes());
        v[2..4].copy_from_slice(&0x0100u16.to_be_bytes());
        v[4..6].copy_from_slice(&1u16.to_be_bytes());
        for label in name.split('.').filter(|l| !l.is_empty()) {
            v.push(label.len() as u8);
            v.extend_from_slice(label.as_bytes());
        }
        v.push(0);
        v.extend_from_slice(&qtype.to_be_bytes());
        v.extend_from_slice(&CLASS_IN.to_be_bytes());
        v
    }

    fn query_with_name(id: u16, name_bytes: &[u8]) -> Vec<u8> {
        let mut v = vec![0u8; HEADER_LEN];
        v[0..2].copy_from_slice(&id.to_be_bytes());
        v[4..6].copy_from_slice(&1u16.to_be_bytes());
        v.extend_from_slice(name_bytes);
        v.extend_from_slice(&TYPE_A.to_be_bytes());
        v.extend_from_slice(&CLASS_IN.to_be_bytes());
        v
    }

    fn rcode(resp: &[u8]) -> u16 {
        u16::from(resp[3] & 0x000F)
    }

    fn ancount(resp: &[u8]) -> u16 {
        u16::from_be_bytes([resp[6], resp[7]])
    }

    fn answer_type_offset(resp: &[u8]) -> usize {
        let mut p = HEADER_LEN;
        while let Some(&len) = resp.get(p) {
            if len == 0 {
                p += 1;
                break;
            }
            p += 1 + usize::from(len);
        }
        p + 4 + (p - HEADER_LEN)
    }

    #[test]
    fn parses_valid_query() {
        let packet = build_query(0x1234, "Web.SVC.cluster.local.", TYPE_A);
        let q = parse_query(&packet).unwrap();
        assert_eq!(q.id, 0x1234);
        assert_eq!(q.name, "web.svc.cluster.local");
        assert_eq!(q.qtype, TYPE_A);
        assert_eq!(q.qclass, CLASS_IN);
        assert!(q.rd);
    }

    #[test]
    fn parses_all_truncation_points() {
        let packet = build_query(1, "a.b", TYPE_A);
        for len in 0..packet.len() {
            assert_eq!(
                parse_query(&packet[..len]),
                Err(DnsError::Truncated),
                "len {len}"
            );
        }
    }

    #[test]
    fn pseudo_random_queries_keep_name_invariants() {
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for i in 0..30_000u64 {
            let len = (next() % 132) as usize;
            let mut buf: Vec<u8> = (0..len).map(|_| (next() >> 24) as u8).collect();
            if i % 2 == 0 && buf.len() >= 6 {
                buf[4] = 0;
                buf[5] = 1;
            }
            if let Ok(query) = parse_query(&buf) {
                assert!(query.name.len() <= MAX_NAME_LEN);
                assert!(!query.name.ends_with('.'));
                assert!(!query.name.contains(".."));
                assert!(
                    query.name.bytes().all(
                        |b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'*' | b'.')
                    )
                );
                if !query.name.is_empty() {
                    assert!(
                        query
                            .name
                            .split('.')
                            .all(|l| !l.is_empty() && l.len() <= MAX_LABEL_LEN)
                    );
                }
            }
        }
    }

    #[test]
    fn reverse_names_round_trip() {
        let mut state = 0xDEAD_BEEF_CAFE_BABEu64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for _ in 0..5_000 {
            let mut octets = [0u8; 16];
            for chunk in octets.chunks_mut(8) {
                let word = next();
                chunk.copy_from_slice(&word.to_le_bytes()[..chunk.len()]);
            }
            let v4 = IpAddr::V4(Ipv4Addr::new(octets[0], octets[1], octets[2], octets[3]));
            assert!(is_reverse(&reverse_name(&v4)));
            let v6 = IpAddr::V6(Ipv6Addr::from(octets));
            assert!(is_reverse(&reverse_name(&v6)));
        }
    }

    #[test]
    fn rejects_garbage() {
        assert_eq!(parse_query(&[]), Err(DnsError::Truncated));
        assert_eq!(parse_query(&[0u8; 3]), Err(DnsError::Truncated));

        let mut no_q = build_query(1, "a.b", TYPE_A);
        no_q[4..6].copy_from_slice(&0u16.to_be_bytes());
        assert_eq!(parse_query(&no_q), Err(DnsError::BadQuestionCount));

        let mut two_q = build_query(1, "a.b", TYPE_A);
        two_q[4..6].copy_from_slice(&2u16.to_be_bytes());
        assert_eq!(parse_query(&two_q), Err(DnsError::BadQuestionCount));

        let mut long_label = vec![0u8; HEADER_LEN];
        long_label[4] = 0;
        long_label[5] = 1;
        long_label.push(64);
        long_label.extend_from_slice(&[b'a'; 64]);
        long_label.push(0);
        long_label.extend_from_slice(&TYPE_A.to_be_bytes());
        long_label.extend_from_slice(&CLASS_IN.to_be_bytes());
        assert_eq!(parse_query(&long_label), Err(DnsError::BadLabelLength));

        let mut long_name = vec![0u8; HEADER_LEN];
        long_name[5] = 1;
        for _ in 0..34 {
            long_name.push(7);
            long_name.extend_from_slice(b"aaaaaaa");
        }
        long_name.push(0);
        long_name.extend_from_slice(&TYPE_A.to_be_bytes());
        long_name.extend_from_slice(&CLASS_IN.to_be_bytes());
        assert_eq!(parse_query(&long_name), Err(DnsError::BadNameLength));

        let bad_label = query_with_name(1, &[3, b'a', b'b', 0xFF, 0]);
        assert_eq!(parse_query(&bad_label), Err(DnsError::BadLabel));
    }

    #[test]
    fn rejects_pointer_loops() {
        let self_ptr = query_with_name(1, &[1, b'a', 0xC0, 0x0E, 0, 0, 0, 0]);
        assert_eq!(parse_query(&self_ptr), Err(DnsError::BadPointer));

        let cycle = query_with_name(1, &[0xC0, 0x0E, 0xC0, 0x12, 0, 0, 0xC0, 0x0E]);
        assert_eq!(parse_query(&cycle), Err(DnsError::BadPointer));

        let to_header = query_with_name(1, &[0xC0, 0x05]);
        assert_eq!(parse_query(&to_header), Err(DnsError::BadPointer));

        let out_of_range = query_with_name(1, &[0xC0, 0xFF]);
        assert_eq!(parse_query(&out_of_range), Err(DnsError::BadPointer));
    }

    #[test]
    fn parses_compressed_name() {
        let packet = query_with_name(9, &[1, b'x', 0xC0, 0x12]);
        let q = parse_query(&packet).unwrap();
        assert_eq!(q.id, 9);
        assert_eq!(q.name, "x");
        assert_eq!(q.qtype, TYPE_A);
        assert_eq!(q.qclass, CLASS_IN);
    }

    #[test]
    fn builds_a_response() {
        let packet = build_query(7, "web.svc.cluster.local", TYPE_A);
        let q = parse_query(&packet).unwrap();
        let resp = build_response(&q, NOERROR, &[IpAddr::from(Ipv4Addr::new(10, 0, 0, 5))]);
        assert_eq!(&resp[0..2], &7u16.to_be_bytes());
        assert_eq!(resp[2] & 0x80, 0x80);
        assert_eq!(rcode(&resp), NOERROR);
        assert_eq!(ancount(&resp), 1);
        let off = answer_type_offset(&resp);
        assert_eq!(&resp[off..off + 2], &TYPE_A.to_be_bytes());
        assert_eq!(&resp[off + 2..off + 4], &CLASS_IN.to_be_bytes());
        assert_eq!(&resp[off + 4..off + 8], &5u32.to_be_bytes());
        assert_eq!(&resp[off + 8..off + 10], &4u16.to_be_bytes());
        assert_eq!(&resp[off + 10..off + 14], &[10, 0, 0, 5]);
    }

    #[test]
    fn builds_error_responses() {
        let packet = build_query(7, "web.svc.cluster.local", TYPE_A);
        let q = parse_query(&packet).unwrap();
        let resp = build_response(&q, NXDOMAIN, &[]);
        assert_eq!(rcode(&resp), NXDOMAIN);
        assert_eq!(ancount(&resp), 0);
        let resp = build_response(&q, REFUSED, &[]);
        assert_eq!(rcode(&resp), REFUSED);
        assert_eq!(ancount(&resp), 0);
        let resp = build_response(&q, NOERROR, &[]);
        assert_eq!(rcode(&resp), NOERROR);
        assert_eq!(ancount(&resp), 0);
    }

    #[tokio::test]
    async fn records_normalize_names() {
        let records = Records::new();
        let ip = vec![IpAddr::from(Ipv4Addr::new(10, 244, 0, 1))];
        records.set("Web.SVC.Cluster.Local.", ip.clone()).await;
        assert_eq!(records.get("web.svc.cluster.local").await, Some(ip));
        assert_eq!(
            records.get("WEB.SVC.CLUSTER.LOCAL").await,
            Some(vec![IpAddr::from(Ipv4Addr::new(10, 244, 0, 1))])
        );
        records.remove("web.svc.cluster.LOCAL.").await;
        assert_eq!(records.get("web.svc.cluster.local").await, None);
    }

    async fn bind_pair() -> (TcpListener, UdpSocket) {
        for _ in 0..10 {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            match UdpSocket::bind(addr).await {
                Ok(socket) => return (listener, socket),
                Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {}
                Err(e) => panic!("cannot bind DNS test socket on {addr}: {e}"),
            }
        }
        panic!("no port available for both DNS transports");
    }

    async fn start(records: Records, cfg: Config) -> SocketAddr {
        let (listener, socket) = bind_pair().await;
        let addr = socket.local_addr().unwrap();
        let permits = Arc::new(Semaphore::new(MAX_CONCURRENT_FORWARDS));
        tokio::spawn(serve_tcp(
            listener,
            records.clone(),
            cfg.clone(),
            permits.clone(),
        ));
        tokio::spawn(serve_udp(socket, records, cfg, permits));
        addr
    }

    async fn ask(addr: SocketAddr, packet: &[u8]) -> Vec<u8> {
        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        client.connect(addr).await.unwrap();
        client.send(packet).await.unwrap();
        let mut buf = vec![0u8; MAX_PACKET];
        let len = tokio::time::timeout(Duration::from_secs(2), client.recv(&mut buf))
            .await
            .expect("no reply")
            .unwrap();
        buf[..len].to_vec()
    }

    fn cfg(upstream: Option<SocketAddr>) -> Config {
        cfg_up(upstream.map(Upstream::new).unwrap_or_default())
    }

    fn cfg_up(upstream: Upstream) -> Config {
        Config {
            zone_suffix: "cluster.local".to_string(),
            upstream,
            upstream_timeout: Duration::from_millis(200),
            tcp_idle_timeout: Duration::from_secs(30),
            ..Config::default()
        }
    }

    #[tokio::test]
    async fn serve_answers_zone_names() {
        let records = Records::new();
        records
            .set(
                "web.default.svc.cluster.local",
                vec![IpAddr::from(Ipv4Addr::new(10, 244, 0, 5))],
            )
            .await;
        let (_reserved_tcp, socket) = bind_pair().await;
        let addr = socket.local_addr().unwrap();
        tokio::spawn(serve(socket, records, cfg(None)));

        let resp = ask(
            addr,
            &build_query(11, "web.default.svc.cluster.local", TYPE_A),
        )
        .await;
        assert_eq!(&resp[0..2], &11u16.to_be_bytes());
        assert_eq!(rcode(&resp), NOERROR);
        assert_eq!(ancount(&resp), 1);

        let resp = ask(
            addr,
            &build_query(12, "web.default.svc.cluster.local.", TYPE_AAAA),
        )
        .await;
        assert_eq!(&resp[0..2], &12u16.to_be_bytes());
        assert_eq!(rcode(&resp), NOERROR);
        assert_eq!(ancount(&resp), 0);

        let resp = ask(
            addr,
            &build_query(13, "nope.default.svc.cluster.local", TYPE_A),
        )
        .await;
        assert_eq!(rcode(&resp), NXDOMAIN);

        let resp = ask(addr, &build_query(14, "example.com", TYPE_A)).await;
        assert_eq!(rcode(&resp), REFUSED);
    }

    fn parse_srv_answers(buf: &[u8]) -> Vec<(String, u16, u16, u16, String)> {
        let mut pos = HEADER_LEN;
        let _ = read_name(buf, &mut pos).unwrap();
        pos += 4;
        let ancount = ancount(buf);
        let mut out = Vec::new();
        for _ in 0..ancount {
            let name = read_name(buf, &mut pos).unwrap();
            let rtype = u16::from_be_bytes([buf[pos], buf[pos + 1]]);
            let rdlen = u16::from_be_bytes([buf[pos + 8], buf[pos + 9]]) as usize;
            assert_eq!(rtype, TYPE_SRV);
            let body = pos + 10;
            let priority = u16::from_be_bytes([buf[body], buf[body + 1]]);
            let weight = u16::from_be_bytes([buf[body + 2], buf[body + 3]]);
            let port = u16::from_be_bytes([buf[body + 4], buf[body + 5]]);
            let mut tpos = body + 6;
            let target = read_name(buf, &mut tpos).unwrap();
            assert_eq!(tpos, body + rdlen);
            pos = body + rdlen;
            out.push((name, priority, weight, port, target));
        }
        out
    }

    #[test]
    fn srv_response_encodes_rdata() {
        let q = parse_query(&build_query(
            7,
            "_http._tcp.web.d.svc.cluster.local",
            TYPE_SRV,
        ))
        .unwrap();
        let answers = [SrvRecord {
            priority: 0,
            weight: 100,
            port: 8080,
            target: "web.d.svc.cluster.local".to_string(),
        }];
        let resp = build_response_srv(&q, NOERROR, &answers, MAX_PACKET);
        assert_eq!(&resp[0..2], &7u16.to_be_bytes());
        assert_eq!(rcode(&resp), NOERROR);
        assert_eq!(resp[2] & 0x02, 0, "single answer must not set TC");
        let got = parse_srv_answers(&resp);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].0, "_http._tcp.web.d.svc.cluster.local");
        assert_eq!(got[0].1, 0);
        assert_eq!(got[0].2, 100);
        assert_eq!(got[0].3, 8080);
        assert_eq!(got[0].4, "web.d.svc.cluster.local");
    }

    #[test]
    fn srv_truncation_sets_tc_bit() {
        let q = parse_query(&build_query(
            8,
            "_http._tcp.many.d.svc.cluster.local",
            TYPE_SRV,
        ))
        .unwrap();
        let answers: Vec<SrvRecord> = (1..=40u8)
            .map(|i| SrvRecord {
                priority: 0,
                weight: 2,
                port: 8080,
                target: format!("p{i}.many.d.svc.cluster.local"),
            })
            .collect();
        let resp = build_response_srv(&q, NOERROR, &answers, MAX_PACKET);
        assert_eq!(resp[2] & 0x02, 0x02);
        assert!((ancount(&resp) as usize) < answers.len());
        assert!(resp.len() <= MAX_PACKET);
        let resp = build_response_srv(&q, NOERROR, &answers, MAX_TCP_PACKET);
        assert_eq!(resp[2] & 0x02, 0);
        assert_eq!(ancount(&resp), 40);
    }

    #[tokio::test]
    async fn serve_answers_srv_queries() {
        let records = Records::new();
        records
            .set(
                "web.default.svc.cluster.local",
                vec![IpAddr::from(Ipv4Addr::new(10, 244, 0, 5))],
            )
            .await;
        records
            .set(
                "bare.default.svc.cluster.local",
                vec![IpAddr::from(Ipv4Addr::new(10, 244, 0, 6))],
            )
            .await;
        records
            .set_srv(
                "_http._tcp.web.default.svc.cluster.local",
                vec![SrvRecord {
                    priority: 0,
                    weight: 100,
                    port: 8080,
                    target: "web.default.svc.cluster.local".to_string(),
                }],
            )
            .await;
        records
            .set_srv(
                "_http._udp.web.default.svc.cluster.local",
                vec![SrvRecord {
                    priority: 0,
                    weight: 100,
                    port: 5353,
                    target: "10-244-0-5.web.default.svc.cluster.local".to_string(),
                }],
            )
            .await;
        let addr = start(records, cfg(None)).await;

        let resp = ask(
            addr,
            &build_query(21, "_http._tcp.web.default.svc.cluster.local", TYPE_SRV),
        )
        .await;
        assert_eq!(&resp[0..2], &21u16.to_be_bytes());
        assert_eq!(rcode(&resp), NOERROR);
        let got = parse_srv_answers(&resp);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].3, 8080);
        assert_eq!(got[0].4, "web.default.svc.cluster.local");

        let resp = ask(
            addr,
            &build_query(22, "web.default.svc.cluster.local", TYPE_SRV),
        )
        .await;
        assert_eq!(&resp[0..2], &22u16.to_be_bytes());
        assert_eq!(rcode(&resp), NOERROR);
        assert_eq!(ancount(&resp), 2, "bare name lists all named ports");

        let resp = ask(
            addr,
            &build_query(23, "bare.default.svc.cluster.local", TYPE_SRV),
        )
        .await;
        assert_eq!(rcode(&resp), NOERROR);
        assert_eq!(ancount(&resp), 0, "known name without SRV is NODATA");

        let resp = ask(
            addr,
            &build_query(24, "_https._tcp.web.default.svc.cluster.local", TYPE_SRV),
        )
        .await;
        assert_eq!(rcode(&resp), NXDOMAIN);

        let resp = ask(
            addr,
            &build_query(25, "web.default.svc.cluster.local", TYPE_A),
        )
        .await;
        assert_eq!(rcode(&resp), NOERROR);
        assert_eq!(ancount(&resp), 1, "A answers must not regress");
    }

    #[test]
    fn reverse_names_match_resolver_format() {
        assert_eq!(
            reverse_name(&IpAddr::from(Ipv4Addr::new(10, 43, 0, 5))),
            "5.0.43.10.in-addr.arpa"
        );
        let mut labels = vec!["1".to_string()];
        labels.extend(std::iter::repeat_n("0".to_string(), 23));
        labels.extend(["8", "b", "d", "0", "1", "0", "0", "2"].map(str::to_string));
        assert_eq!(
            reverse_name(&IpAddr::from(Ipv6Addr::new(
                0x2001, 0xdb8, 0, 0, 0, 0, 0, 1
            ))),
            format!("{}.ip6.arpa", labels.join("."))
        );
    }

    #[tokio::test]
    async fn serve_answers_ptr_for_cluster_ips() {
        let records = Records::new();
        records
            .set_ptr(
                "5.0.43.10.in-addr.arpa",
                vec!["web.default.svc.cluster.local".to_string()],
            )
            .await;
        let addr = start(records, cfg(None)).await;

        let resp = ask(addr, &build_query(31, "5.0.43.10.in-addr.arpa", TYPE_PTR)).await;
        assert_eq!(&resp[0..2], &31u16.to_be_bytes());
        assert_eq!(rcode(&resp), NOERROR);
        assert_eq!(ancount(&resp), 1);
        let mut pos = HEADER_LEN;
        let _ = read_name(&resp, &mut pos).unwrap();
        pos += 4;
        let name = read_name(&resp, &mut pos).unwrap();
        assert_eq!(name, "5.0.43.10.in-addr.arpa");
        assert_eq!(u16::from_be_bytes([resp[pos], resp[pos + 1]]), TYPE_PTR);
        let rdlen = u16::from_be_bytes([resp[pos + 8], resp[pos + 9]]) as usize;
        let mut tpos = pos + 10;
        let target = read_name(&resp, &mut tpos).unwrap();
        assert_eq!(target, "web.default.svc.cluster.local");
        assert_eq!(rdlen, tpos - pos - 10);

        let mut stream = connect_tcp(addr).await;
        let resp = tcp_roundtrip(
            &mut stream,
            &build_query(32, "5.0.43.10.in-addr.arpa", TYPE_PTR),
        )
        .await;
        assert_eq!(&resp[0..2], &32u16.to_be_bytes());
        assert_eq!(rcode(&resp), NOERROR);
        assert_eq!(ancount(&resp), 1);

        let resp = ask(addr, &build_query(33, "9.0.43.10.in-addr.arpa", TYPE_PTR)).await;
        assert_eq!(rcode(&resp), REFUSED, "unknown PTR must fall through");

        let resp = ask(addr, &build_query(34, "5.0.43.10.in-addr.arpa", TYPE_A)).await;
        assert_eq!(rcode(&resp), REFUSED);
    }

    fn cname_answer(resp: &[u8]) -> (String, String) {
        let mut pos = HEADER_LEN;
        let _ = read_name(resp, &mut pos).unwrap();
        pos += 4;
        let name = read_name(resp, &mut pos).unwrap();
        assert_eq!(u16::from_be_bytes([resp[pos], resp[pos + 1]]), TYPE_CNAME);
        let rdlen = u16::from_be_bytes([resp[pos + 8], resp[pos + 9]]) as usize;
        let mut tpos = pos + 10;
        let target = read_name(resp, &mut tpos).unwrap();
        assert_eq!(rdlen, tpos - pos - 10);
        (name, target)
    }

    #[tokio::test]
    async fn serve_answers_cname_for_external_names() {
        let records = Records::new();
        records
            .set_cname("ext.d.svc.cluster.local", "foo.example.com".to_string())
            .await;
        records
            .set(
                "web.d.svc.cluster.local",
                vec![IpAddr::from(Ipv4Addr::new(10, 43, 0, 5))],
            )
            .await;
        let addr = start(records.clone(), cfg(None)).await;

        let resp = ask(
            addr,
            &build_query(41, "ext.d.svc.cluster.local", TYPE_CNAME),
        )
        .await;
        assert_eq!(&resp[0..2], &41u16.to_be_bytes());
        assert_eq!(rcode(&resp), NOERROR);
        assert_eq!(ancount(&resp), 1);
        let (name, target) = cname_answer(&resp);
        assert_eq!(name, "ext.d.svc.cluster.local");
        assert_eq!(target, "foo.example.com");

        let mut stream = connect_tcp(addr).await;
        let resp = tcp_roundtrip(
            &mut stream,
            &build_query(42, "ext.d.svc.cluster.local", TYPE_CNAME),
        )
        .await;
        assert_eq!(rcode(&resp), NOERROR);
        assert_eq!(ancount(&resp), 1);
        let (_, target) = cname_answer(&resp);
        assert_eq!(target, "foo.example.com");

        let resp = ask(addr, &build_query(43, "ext.d.svc.cluster.local", TYPE_A)).await;
        assert_eq!(rcode(&resp), NOERROR);
        assert_eq!(
            ancount(&resp),
            1,
            "an A query for the alias carries the CNAME so resolvers follow it"
        );
        let (_, target) = cname_answer(&resp);
        assert_eq!(target, "foo.example.com");

        let resp = ask(addr, &build_query(44, "ext.d.svc.cluster.local", TYPE_SRV)).await;
        assert_eq!(rcode(&resp), NOERROR);
        assert_eq!(ancount(&resp), 0, "SRV on a CNAME-only name is NODATA");

        let resp = ask(addr, &build_query(47, "ext.d.svc.cluster.local", TYPE_A)).await;
        assert_eq!(
            ancount(&resp),
            1,
            "without an upstream the alias keeps answering the CNAME alone"
        );

        records.remove_cname("ext.d.svc.cluster.local").await;
        let resp = ask(
            addr,
            &build_query(45, "ext.d.svc.cluster.local", TYPE_CNAME),
        )
        .await;
        assert_eq!(rcode(&resp), NXDOMAIN);

        let resp = ask(addr, &build_query(46, "web.d.svc.cluster.local", TYPE_A)).await;
        assert_eq!(rcode(&resp), NOERROR);
        assert_eq!(ancount(&resp), 1, "A answers must not regress");
    }

    fn answer_a(packet: &[u8], ip: [u8; 4]) -> Vec<u8> {
        let mut out = packet.to_vec();
        out[2] |= 0x81;
        out[3] = 0x80;
        out[6..8].copy_from_slice(&1u16.to_be_bytes());
        out.extend_from_slice(&[0xC0, 0x0C]);
        out.extend_from_slice(&TYPE_A.to_be_bytes());
        out.extend_from_slice(&CLASS_IN.to_be_bytes());
        out.extend_from_slice(&30u32.to_be_bytes());
        out.extend_from_slice(&4u16.to_be_bytes());
        out.extend_from_slice(&ip);
        out
    }

    async fn answer_only(
        socket: UdpSocket,
        want: String,
        ip: [u8; 4],
        seen: Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        let mut buf = vec![0u8; MAX_PACKET];
        loop {
            let Ok((len, src)) = socket.recv_from(&mut buf).await else {
                continue;
            };
            let Ok(query) = parse_query(&buf[..len]) else {
                continue;
            };
            seen.lock().unwrap().push(query.name.clone());
            let reply = if query.name == want && query.qtype == TYPE_A {
                answer_a(&buf[..len], ip)
            } else {
                let mut empty = buf[..len].to_vec();
                empty[2] |= 0x81;
                empty[3] = 0x80;
                empty[6..8].copy_from_slice(&0u16.to_be_bytes());
                empty
            };
            let _ = socket.send_to(&reply, src).await;
        }
    }

    fn second_answer(resp: &[u8]) -> (String, u16, Vec<u8>) {
        let mut pos = HEADER_LEN;
        let _ = read_name(resp, &mut pos).unwrap();
        pos += 4;
        let _ = read_name(resp, &mut pos).unwrap();
        let rdlen1 = u16::from_be_bytes([resp[pos + 8], resp[pos + 9]]) as usize;
        pos += 10 + rdlen1;
        let name = read_name(resp, &mut pos).unwrap();
        let rtype = u16::from_be_bytes([resp[pos], resp[pos + 1]]);
        let rdlen = u16::from_be_bytes([resp[pos + 8], resp[pos + 9]]) as usize;
        (name, rtype, resp[pos + 10..pos + 10 + rdlen].to_vec())
    }

    fn flat_answers(resp: &[u8]) -> Vec<(String, u16, Vec<u8>)> {
        let mut pos = HEADER_LEN;
        let _ = read_name(resp, &mut pos).unwrap();
        pos += 4;
        let mut out = Vec::new();
        for _ in 0..ancount(resp) {
            let name = read_name(resp, &mut pos).unwrap();
            let rtype = u16::from_be_bytes([resp[pos], resp[pos + 1]]);
            let rdlen = u16::from_be_bytes([resp[pos + 8], resp[pos + 9]]) as usize;
            let rdata = if rtype == TYPE_CNAME {
                let mut target_pos = pos + 10;
                read_name(resp, &mut target_pos).unwrap().into_bytes()
            } else {
                resp[pos + 10..pos + 10 + rdlen].to_vec()
            };
            out.push((name, rtype, rdata));
            pos += 10 + rdlen;
        }
        out
    }

    async fn answer_cname_then_a(socket: UdpSocket, want: String, alias: String, ip: [u8; 4]) {
        let mut buf = vec![0u8; MAX_PACKET];
        loop {
            let Ok((len, src)) = socket.recv_from(&mut buf).await else {
                continue;
            };
            let Ok(query) = parse_query(&buf[..len]) else {
                continue;
            };
            let mut reply = buf[..len].to_vec();
            reply[2] |= 0x81;
            reply[3] = 0x80;
            if query.name != want || query.qtype != TYPE_A {
                reply[6..8].copy_from_slice(&0u16.to_be_bytes());
                let _ = socket.send_to(&reply, src).await;
                continue;
            }
            reply[6..8].copy_from_slice(&2u16.to_be_bytes());
            let target = encode_name(&alias).unwrap();
            reply.extend_from_slice(&[0xC0, 0x0C]);
            reply.extend_from_slice(&TYPE_CNAME.to_be_bytes());
            reply.extend_from_slice(&CLASS_IN.to_be_bytes());
            reply.extend_from_slice(&30u32.to_be_bytes());
            reply.extend_from_slice(&(target.len() as u16).to_be_bytes());
            reply.extend_from_slice(&target);
            reply.extend_from_slice(&target);
            reply.extend_from_slice(&TYPE_A.to_be_bytes());
            reply.extend_from_slice(&CLASS_IN.to_be_bytes());
            reply.extend_from_slice(&30u32.to_be_bytes());
            reply.extend_from_slice(&4u16.to_be_bytes());
            reply.extend_from_slice(&ip);
            let _ = socket.send_to(&reply, src).await;
        }
    }

    #[tokio::test]
    async fn serve_flattens_upstream_cname_hops_behind_the_alias() {
        let records = Records::new();
        records
            .set_cname("ext.d.svc.cluster.local", "foo.example.com".to_string())
            .await;
        let upstream = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let up_addr = upstream.local_addr().unwrap();
        tokio::spawn(answer_cname_then_a(
            upstream,
            "foo.example.com".to_string(),
            "bar.example.com".to_string(),
            [192, 0, 2, 11],
        ));
        let addr = start(records.clone(), cfg(Some(up_addr))).await;

        let resp = ask(addr, &build_query(57, "ext.d.svc.cluster.local", TYPE_A)).await;
        assert_eq!(rcode(&resp), NOERROR);
        assert_eq!(
            ancount(&resp),
            3,
            "the upstream's own CNAME hop is carried with the answer"
        );
        let answers = flat_answers(&resp);
        assert_eq!(
            answers[0],
            (
                "ext.d.svc.cluster.local".to_string(),
                TYPE_CNAME,
                b"foo.example.com".to_vec()
            )
        );
        assert_eq!(
            answers[1],
            (
                "foo.example.com".to_string(),
                TYPE_CNAME,
                b"bar.example.com".to_vec()
            )
        );
        assert_eq!(
            answers[2],
            ("bar.example.com".to_string(), TYPE_A, vec![192, 0, 2, 11])
        );
    }

    #[tokio::test]
    async fn serve_flattens_externalname_a_from_upstream() {
        let records = Records::new();
        records
            .set_cname("ext.d.svc.cluster.local", "foo.example.com".to_string())
            .await;
        let upstream = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let up_addr = upstream.local_addr().unwrap();
        let seen: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
        tokio::spawn(answer_only(
            upstream,
            "foo.example.com".to_string(),
            [192, 0, 2, 123],
            Arc::clone(&seen),
        ));
        let addr = start(records.clone(), cfg(Some(up_addr))).await;

        let resp = ask(addr, &build_query(51, "ext.d.svc.cluster.local", TYPE_A)).await;
        assert_eq!(rcode(&resp), NOERROR);
        assert_eq!(
            ancount(&resp),
            2,
            "the A answer for the target is flattened behind the CNAME"
        );
        let (_, target) = cname_answer(&resp);
        assert_eq!(target, "foo.example.com");
        let (name, rtype, rdata) = second_answer(&resp);
        assert_eq!(name, "foo.example.com");
        assert_eq!(rtype, TYPE_A);
        assert_eq!(rdata, vec![192, 0, 2, 123]);
        assert_eq!(*seen.lock().unwrap(), vec!["foo.example.com".to_string()]);

        let resp = ask(
            addr,
            &build_query(52, "ext.d.svc.cluster.local", TYPE_CNAME),
        )
        .await;
        assert_eq!(
            ancount(&resp),
            1,
            "a bare CNAME query does not chase the target"
        );

        let resp = ask(addr, &build_query(53, "ext.d.svc.cluster.local", TYPE_AAAA)).await;
        assert_eq!(
            ancount(&resp),
            1,
            "AAAA with no upstream v6 answer keeps the CNAME alone"
        );
    }

    #[tokio::test]
    async fn serve_flattens_in_zone_cname_chains() {
        let records = Records::new();
        records
            .set_cname(
                "alias.d.svc.cluster.local",
                "mid.d.svc.cluster.local".to_string(),
            )
            .await;
        records
            .set_cname(
                "mid.d.svc.cluster.local",
                "real.d.svc.cluster.local".to_string(),
            )
            .await;
        records
            .set(
                "real.d.svc.cluster.local",
                vec![IpAddr::from(Ipv4Addr::new(10, 43, 0, 9))],
            )
            .await;
        let addr = start(records.clone(), cfg(None)).await;

        let resp = ask(addr, &build_query(54, "alias.d.svc.cluster.local", TYPE_A)).await;
        assert_eq!(rcode(&resp), NOERROR);
        assert_eq!(
            ancount(&resp),
            3,
            "the answer carries every CNAME hop of the chain"
        );
        let answers = flat_answers(&resp);
        assert_eq!(
            answers[0],
            (
                "alias.d.svc.cluster.local".to_string(),
                TYPE_CNAME,
                b"mid.d.svc.cluster.local".to_vec()
            )
        );
        assert_eq!(
            answers[1],
            (
                "mid.d.svc.cluster.local".to_string(),
                TYPE_CNAME,
                b"real.d.svc.cluster.local".to_vec()
            )
        );
        assert_eq!(
            answers[2],
            (
                "real.d.svc.cluster.local".to_string(),
                TYPE_A,
                vec![10, 43, 0, 9]
            )
        );
    }

    #[tokio::test]
    async fn serve_cname_loops_answer_the_alias_without_chasing() {
        let records = Records::new();
        records
            .set_cname(
                "loop.d.svc.cluster.local",
                "loop.d.svc.cluster.local".to_string(),
            )
            .await;
        records
            .set_cname("a.d.svc.cluster.local", "b.d.svc.cluster.local".to_string())
            .await;
        records
            .set_cname("b.d.svc.cluster.local", "a.d.svc.cluster.local".to_string())
            .await;
        let addr = start(records.clone(), cfg(None)).await;

        let resp = ask(addr, &build_query(55, "loop.d.svc.cluster.local", TYPE_A)).await;
        assert_eq!(ancount(&resp), 1, "a self-reference answers the CNAME");

        let resp = ask(addr, &build_query(56, "a.d.svc.cluster.local", TYPE_A)).await;
        assert_eq!(ancount(&resp), 1, "a mutual loop stops at the bound");
    }

    #[tokio::test]
    async fn serve_answers_aaaa_for_dual_names() {
        let records = Records::new();
        let v6 = IpAddr::V6(Ipv6Addr::new(0xfd00, 0x10, 0x244, 0, 0, 0, 0, 5));
        records
            .set(
                "web.default.svc.cluster.local",
                vec![IpAddr::from(Ipv4Addr::new(10, 244, 0, 5)), v6],
            )
            .await;
        records
            .set(
                "v6only.default.svc.cluster.local",
                vec![IpAddr::V6(Ipv6Addr::new(
                    0xfd00, 0x10, 0x244, 0, 0, 0, 0, 6,
                ))],
            )
            .await;
        let addr = start(records, cfg(None)).await;

        let resp = ask(
            addr,
            &build_query(21, "web.default.svc.cluster.local", TYPE_AAAA),
        )
        .await;
        assert_eq!(rcode(&resp), NOERROR);
        assert_eq!(ancount(&resp), 1);
        let off = answer_type_offset(&resp);
        assert_eq!(&resp[off..off + 2], &TYPE_AAAA.to_be_bytes());
        assert_eq!(&resp[off + 8..off + 10], &16u16.to_be_bytes());
        assert_eq!(
            &resp[off + 10..off + 26],
            &[
                0xfd, 0x00, 0x00, 0x10, 0x02, 0x44, 0, 0, 0, 0, 0, 0, 0, 0, 0, 5
            ]
        );

        let resp = ask(
            addr,
            &build_query(22, "web.default.svc.cluster.local", TYPE_A),
        )
        .await;
        assert_eq!(rcode(&resp), NOERROR);
        assert_eq!(ancount(&resp), 1);
        let off = answer_type_offset(&resp);
        assert_eq!(&resp[off..off + 2], &TYPE_A.to_be_bytes());

        let resp = ask(
            addr,
            &build_query(23, "v6only.default.svc.cluster.local", TYPE_A),
        )
        .await;
        assert_eq!(rcode(&resp), NOERROR);
        assert_eq!(ancount(&resp), 0);
    }

    #[tokio::test]
    async fn serve_survives_garbage() {
        let records = Records::new();
        records
            .set(
                "web.default.svc.cluster.local",
                vec![IpAddr::from(Ipv4Addr::LOCALHOST)],
            )
            .await;
        let addr = start(records, cfg(None)).await;

        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        client.connect(addr).await.unwrap();
        client.send(&[0xDE, 0xAD, 0xBE, 0xEF]).await.unwrap();
        let mut buf = [0u8; MAX_PACKET];
        assert!(
            tokio::time::timeout(Duration::from_millis(300), client.recv(&mut buf))
                .await
                .is_err()
        );

        let resp = ask(
            addr,
            &build_query(15, "web.default.svc.cluster.local", TYPE_A),
        )
        .await;
        assert_eq!(&resp[0..2], &15u16.to_be_bytes());
        assert_eq!(ancount(&resp), 1);
    }

    #[tokio::test]
    async fn serve_forwards_to_upstream() {
        let upstream = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let up_addr = upstream.local_addr().unwrap();
        tokio::spawn(async move {
            let mut buf = [0u8; MAX_PACKET];
            let (len, src) = upstream.recv_from(&mut buf).await.unwrap();
            buf[2] |= 0x80;
            buf[0..2].copy_from_slice(&0x9999u16.to_be_bytes());
            upstream.send_to(&buf[..len], src).await.unwrap();
        });
        let addr = start(Records::new(), cfg(Some(up_addr))).await;

        let resp = ask(addr, &build_query(42, "example.org", TYPE_A)).await;
        assert_eq!(&resp[0..2], &42u16.to_be_bytes());
        assert_eq!(resp[2] & 0x80, 0x80);
    }

    #[tokio::test]
    async fn serve_upstream_timeout_is_servfail() {
        let silent = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let up_addr = silent.local_addr().unwrap();
        let addr = start(Records::new(), cfg(Some(up_addr))).await;

        let resp = ask(addr, &build_query(7, "example.net", TYPE_A)).await;
        assert_eq!(rcode(&resp), SERVFAIL);
        assert_eq!(&resp[0..2], &7u16.to_be_bytes());
        drop(silent);
    }

    #[tokio::test]
    async fn serve_follows_swapped_upstream() {
        // The agent swaps the upstream when the cluster DNS service gains or
        // loses ready endpoints; the running server must pick it up per query.
        let first = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let first_addr = first.local_addr().unwrap();
        let second = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let second_addr = second.local_addr().unwrap();
        tokio::spawn(async move {
            let mut buf = [0u8; MAX_PACKET];
            let (len, src) = first.recv_from(&mut buf).await.unwrap();
            buf[2] |= 0x80;
            buf[3] |= NXDOMAIN as u8;
            first.send_to(&buf[..len], src).await.unwrap();
        });
        tokio::spawn(async move {
            let mut buf = [0u8; MAX_PACKET];
            let (len, src) = second.recv_from(&mut buf).await.unwrap();
            buf[2] |= 0x80;
            second.send_to(&buf[..len], src).await.unwrap();
        });
        let upstream = Upstream::new(first_addr);
        let (_reserved_tcp, socket) = bind_pair().await;
        let addr = socket.local_addr().unwrap();
        tokio::spawn(serve(socket, Records::new(), cfg_up(upstream.clone())));

        let resp = ask(addr, &build_query(21, "example.org", TYPE_A)).await;
        assert_eq!(
            rcode(&resp),
            NXDOMAIN,
            "first query must reach the first upstream"
        );
        upstream.set(second_addr);
        let resp = ask(addr, &build_query(22, "example.org", TYPE_A)).await;
        assert_eq!(
            rcode(&resp),
            NOERROR,
            "after the swap the second upstream answers"
        );
        assert_eq!(&resp[0..2], &22u16.to_be_bytes());
        upstream.clear();
        let resp = ask(addr, &build_query(23, "example.org", TYPE_A)).await;
        assert_eq!(
            rcode(&resp),
            REFUSED,
            "a cleared upstream refuses out of zone"
        );
    }

    fn stalled_cfg(upstream: SocketAddr) -> Config {
        Config {
            zone_suffix: "cluster.local".to_string(),
            upstream: Upstream::new(upstream),
            upstream_timeout: Duration::from_secs(30),
            tcp_idle_timeout: Duration::from_secs(30),
            ..Config::default()
        }
    }

    #[test]
    fn truncation_sets_tc_bit() {
        let packet = build_query(31, "many.default.svc.cluster.local", TYPE_A);
        let q = parse_query(&packet).unwrap();
        let ips: Vec<IpAddr> = (1..=40u8)
            .map(|i| IpAddr::from(Ipv4Addr::new(10, 0, i, i)))
            .collect();
        let resp = build_response(&q, NOERROR, &ips);
        assert_eq!(resp[2] & 0x02, 0x02, "truncated answer must set TC");
        assert!((ancount(&resp) as usize) < ips.len());
        assert!(resp.len() <= MAX_PACKET);
        let full = build_response_sized(&q, NOERROR, &ips, MAX_TCP_PACKET);
        assert_eq!(full[2] & 0x02, 0, "complete answer must not set TC");
        assert_eq!(ancount(&full), 40);
        let single = build_response(&q, NOERROR, &[IpAddr::from(Ipv4Addr::new(10, 0, 0, 1))]);
        assert_eq!(single[2] & 0x02, 0);
    }

    async fn connect_tcp(addr: SocketAddr) -> TcpStream {
        TcpStream::connect(addr).await.unwrap()
    }

    async fn tcp_roundtrip(stream: &mut TcpStream, query: &[u8]) -> Vec<u8> {
        let len = u16::try_from(query.len()).unwrap();
        stream.write_all(&len.to_be_bytes()).await.unwrap();
        stream.write_all(query).await.unwrap();
        let mut len_buf = [0u8; 2];
        tokio::time::timeout(Duration::from_secs(2), stream.read_exact(&mut len_buf))
            .await
            .expect("no tcp reply")
            .unwrap();
        let mut buf = vec![0u8; usize::from(u16::from_be_bytes(len_buf))];
        stream.read_exact(&mut buf).await.unwrap();
        buf
    }

    #[tokio::test]
    async fn serve_answers_full_list_over_tcp() {
        let records = Records::new();
        let ips: Vec<IpAddr> = (1..=40u8)
            .map(|i| IpAddr::from(Ipv4Addr::new(10, 9, i, i)))
            .collect();
        records
            .set("many.default.svc.cluster.local", ips.clone())
            .await;
        let addr = start(records, cfg(None)).await;

        let resp = ask(
            addr,
            &build_query(41, "many.default.svc.cluster.local", TYPE_A),
        )
        .await;
        assert_eq!(resp[2] & 0x02, 0x02, "UDP answer must signal TC");
        assert!((ancount(&resp) as usize) < ips.len());

        let mut stream = connect_tcp(addr).await;
        let resp = tcp_roundtrip(
            &mut stream,
            &build_query(42, "many.default.svc.cluster.local", TYPE_A),
        )
        .await;
        assert_eq!(&resp[0..2], &42u16.to_be_bytes());
        assert_eq!(resp[2] & 0x02, 0);
        assert_eq!(ancount(&resp), 40);

        let resp = tcp_roundtrip(
            &mut stream,
            &build_query(43, "nope.default.svc.cluster.local", TYPE_A),
        )
        .await;
        assert_eq!(&resp[0..2], &43u16.to_be_bytes());
        assert_eq!(rcode(&resp), NXDOMAIN);

        let resp = tcp_roundtrip(&mut stream, &build_query(44, "example.com", TYPE_A)).await;
        assert_eq!(&resp[0..2], &44u16.to_be_bytes());
        assert_eq!(rcode(&resp), REFUSED);
    }

    #[tokio::test]
    async fn serve_tcp_closes_idle_connections() {
        let mut idle_cfg = cfg(None);
        idle_cfg.tcp_idle_timeout = Duration::from_millis(200);
        let addr = start(Records::new(), idle_cfg).await;

        let mut idle = connect_tcp(addr).await;
        let closed = tokio::time::timeout(Duration::from_secs(5), idle.read(&mut [0u8; 1])).await;
        assert!(
            matches!(closed, Ok(Ok(0))),
            "an idle connection must be closed: {closed:?}"
        );

        let mut busy = connect_tcp(addr).await;
        let resp = tcp_roundtrip(
            &mut busy,
            &build_query(45, "nope.default.svc.cluster.local", TYPE_A),
        )
        .await;
        assert_eq!(
            &resp[0..2],
            &45u16.to_be_bytes(),
            "active clients keep working"
        );
    }

    #[tokio::test]
    async fn serve_answers_zone_names_while_upstream_stalls() {
        let silent = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let up_addr = silent.local_addr().unwrap();
        let records = Records::new();
        records
            .set(
                "web.default.svc.cluster.local",
                vec![IpAddr::from(Ipv4Addr::new(10, 244, 0, 5))],
            )
            .await;
        let addr = start(records, stalled_cfg(up_addr)).await;

        let stalled = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        stalled.connect(addr).await.unwrap();
        stalled
            .send(&build_query(31, "stalled.example.net", TYPE_A))
            .await
            .unwrap();

        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        client.connect(addr).await.unwrap();
        client
            .send(&build_query(32, "web.default.svc.cluster.local", TYPE_A))
            .await
            .unwrap();
        let mut buf = vec![0u8; MAX_PACKET];
        let len = tokio::time::timeout(Duration::from_secs(1), client.recv(&mut buf))
            .await
            .expect("in-zone query blocked behind the stalled forward")
            .unwrap();
        let resp = &buf[..len];
        assert_eq!(&resp[0..2], &32u16.to_be_bytes());
        assert_eq!(rcode(resp), NOERROR);
        assert_eq!(ancount(resp), 1);
        drop(silent);
    }

    #[tokio::test]
    async fn serve_answers_zone_names_while_external_name_flattening_stalls() {
        let silent = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let up_addr = silent.local_addr().unwrap();
        let records = Records::new();
        records
            .set(
                "web.default.svc.cluster.local",
                vec![IpAddr::from(Ipv4Addr::new(10, 244, 0, 5))],
            )
            .await;
        records
            .set_cname(
                "ext.default.svc.cluster.local",
                "slow.example.net".to_string(),
            )
            .await;
        let addr = start(records, stalled_cfg(up_addr)).await;

        let stalled = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        stalled.connect(addr).await.unwrap();
        stalled
            .send(&build_query(33, "ext.default.svc.cluster.local", TYPE_A))
            .await
            .unwrap();

        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        client.connect(addr).await.unwrap();
        client
            .send(&build_query(34, "web.default.svc.cluster.local", TYPE_A))
            .await
            .unwrap();
        let mut buf = vec![0u8; MAX_PACKET];
        let len = tokio::time::timeout(Duration::from_secs(1), client.recv(&mut buf))
            .await
            .expect("in-zone query blocked behind the flattening forward")
            .unwrap();
        let resp = &buf[..len];
        assert_eq!(&resp[0..2], &34u16.to_be_bytes());
        assert_eq!(rcode(resp), NOERROR);
        assert_eq!(ancount(resp), 1);
        drop(silent);
    }

    #[tokio::test]
    async fn serve_caps_concurrent_forwards() {
        let silent = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let up_addr = silent.local_addr().unwrap();
        let records = Records::new();
        records
            .set(
                "web.default.svc.cluster.local",
                vec![IpAddr::from(Ipv4Addr::new(10, 244, 0, 5))],
            )
            .await;
        let addr = start(records, stalled_cfg(up_addr)).await;

        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        client.connect(addr).await.unwrap();
        let sent = MAX_CONCURRENT_FORWARDS + 1;
        for i in 0..sent {
            client
                .send(&build_query(
                    100 + u16::try_from(i).unwrap(),
                    "held.example.net",
                    TYPE_A,
                ))
                .await
                .unwrap();
        }

        let mut buf = vec![0u8; MAX_PACKET];
        let mut refused = Vec::new();
        loop {
            let Ok(Ok(len)) =
                tokio::time::timeout(Duration::from_secs(2), client.recv(&mut buf)).await
            else {
                break;
            };
            let resp = &buf[..len];
            if rcode(resp) == SERVFAIL {
                refused.push(u16::from_be_bytes([resp[0], resp[1]]));
            }
        }
        assert!(!refused.is_empty(), "queries beyond the limit hung");
        for id in &refused {
            assert!((100..100 + u16::try_from(sent).unwrap()).contains(id));
        }

        let resp = ask(
            addr,
            &build_query(200, "web.default.svc.cluster.local", TYPE_A),
        )
        .await;
        assert_eq!(&resp[0..2], &200u16.to_be_bytes());
        assert_eq!(ancount(&resp), 1);
        drop(silent);
    }

    fn gate_cfg(burst: u32, qps: u32, cap: usize) -> Config {
        Config {
            udp_per_source_burst: burst,
            udp_per_source_qps: qps,
            udp_source_table_cap: cap,
            ..Config::default()
        }
    }

    #[test]
    fn gate_spends_a_burst_then_drops_the_same_source() {
        let cfg = gate_cfg(3, 0, 16);
        let mut budget = UdpSourceBudget::default();
        let src: IpAddr = "10.244.0.5".parse().unwrap();
        let now = tokio::time::Instant::now();
        for _ in 0..3 {
            assert!(budget.allows(&cfg, src, now));
        }
        assert!(!budget.allows(&cfg, src, now));
    }

    #[test]
    fn gate_refills_a_source_by_rate() {
        let cfg = gate_cfg(1, 10, 16);
        let mut budget = UdpSourceBudget::default();
        let src: IpAddr = "10.244.0.5".parse().unwrap();
        let t0 = tokio::time::Instant::now();
        assert!(budget.allows(&cfg, src, t0));
        assert!(!budget.allows(&cfg, src, t0));
        assert!(!budget.allows(&cfg, src, t0 + Duration::from_millis(50)));
        assert!(budget.allows(&cfg, src, t0 + Duration::from_millis(150)));
    }

    #[test]
    fn gate_gives_each_source_its_own_budget() {
        let cfg = gate_cfg(1, 0, 2);
        let mut budget = UdpSourceBudget::default();
        let a: IpAddr = "10.244.0.5".parse().unwrap();
        let b: IpAddr = "10.244.0.6".parse().unwrap();
        let now = tokio::time::Instant::now();
        assert!(budget.allows(&cfg, a, now));
        assert!(budget.allows(&cfg, b, now));
        assert!(!budget.allows(&cfg, a, now));
        assert!(!budget.allows(&cfg, b, now));
        let c = Ipv4Addr::new(10, 244, 0, 7).into();
        assert!(!budget.allows(&cfg, c, now + Duration::from_secs(60)));
        assert_eq!(budget.buckets.len(), 2);
    }

    #[test]
    fn gate_prunes_a_full_table_at_most_once_per_second() {
        let cfg = gate_cfg(1, 10, 2);
        let mut budget = UdpSourceBudget::default();
        let a: IpAddr = "10.244.0.5".parse().unwrap();
        let b: IpAddr = "10.244.0.6".parse().unwrap();
        let c: IpAddr = "10.244.0.7".parse().unwrap();
        let t0 = tokio::time::Instant::now();
        assert!(budget.allows(&cfg, a, t0));
        assert!(budget.allows(&cfg, b, t0));
        assert!(!budget.allows(&cfg, a, t0));
        assert!(!budget.allows(&cfg, b, t0));
        assert!(!budget.allows(&cfg, c, t0));
        for address in 8..32 {
            let newcomer = Ipv4Addr::new(10, 244, 0, address).into();
            assert!(!budget.allows(&cfg, newcomer, t0 + Duration::from_millis(150)));
        }
        assert_eq!(budget.buckets.len(), 2);
        assert!(budget.allows(&cfg, a, t0 + Duration::from_millis(950)));
        assert!(budget.allows(&cfg, c, t0 + Duration::from_secs(1)));
        assert_eq!(budget.buckets.len(), 2);
        assert!(!budget.allows(&cfg, a, t0 + Duration::from_secs(1)));
    }

    #[test]
    fn gate_drops_the_first_query_with_zero_burst_or_capacity() {
        let src = Ipv4Addr::LOCALHOST.into();
        let now = tokio::time::Instant::now();
        for cfg in [gate_cfg(0, 100, 16), gate_cfg(300, 100, 0)] {
            let mut budget = UdpSourceBudget::default();
            assert!(!budget.allows(&cfg, src, now));
            assert!(budget.buckets.is_empty());
        }
    }

    #[tokio::test]
    async fn serve_udp_drops_queries_over_the_per_source_budget() {
        let records = Records::new();
        records
            .set(
                "web.default.svc.cluster.local",
                vec![IpAddr::from(Ipv4Addr::new(10, 244, 0, 5))],
            )
            .await;
        let cfg = Config {
            udp_per_source_burst: 1,
            udp_per_source_qps: 0,
            ..cfg(None)
        };
        let addr = start(records, cfg).await;
        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        client.connect(addr).await.unwrap();
        let packet = build_query(7, "web.default.svc.cluster.local", TYPE_A);
        client.send(&packet).await.unwrap();
        let mut buf = vec![0u8; MAX_PACKET];
        let len = tokio::time::timeout(Duration::from_secs(2), client.recv(&mut buf))
            .await
            .expect("no first reply")
            .unwrap();
        assert_eq!(rcode(&buf[..len]), NOERROR);
        client.send(&packet).await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(300), client.recv(&mut buf))
                .await
                .is_err(),
            "a query over the per-source budget must draw no answer"
        );
    }
}
