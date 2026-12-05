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
pub const TYPE_AAAA: u16 = 28;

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

#[derive(Clone, Default)]
pub struct Records(Arc<RwLock<HashMap<String, Vec<IpAddr>>>>);

impl Records {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn set(&self, name: &str, ips: Vec<IpAddr>) {
        self.0.write().await.insert(normalize(name), ips);
    }

    pub async fn remove(&self, name: &str) {
        self.0.write().await.remove(&normalize(name));
    }

    pub async fn get(&self, name: &str) -> Option<Vec<IpAddr>> {
        self.0.read().await.get(&normalize(name)).cloned()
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
            if total > MAX_NAME_LEN {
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

pub fn build_response_sized(
    query: &Query,
    rcode: u16,
    answers: &[IpAddr],
    max_packet: usize,
) -> Vec<u8> {
    let encoded = match encode_name(&query.name) {
        Some(encoded) => encoded,
        None => {
            let mut out = Vec::with_capacity(HEADER_LEN);
            out.extend_from_slice(&query.id.to_be_bytes());
            out.extend_from_slice(&(0x8000 | (rcode & 0x000F)).to_be_bytes());
            out.extend_from_slice(&[0u8; 8]);
            return out;
        }
    };
    let mut budget = max_packet.saturating_sub(HEADER_LEN + encoded.len() + 4);
    let mut count = 0;
    if rcode == NOERROR {
        for ip in answers {
            let len = encoded.len() + 10 + record_family(ip).1;
            if len > budget {
                break;
            }
            budget -= len;
            count += 1;
        }
    }
    let mut out = Vec::with_capacity(HEADER_LEN + encoded.len() + 4 + count * (encoded.len() + 26));
    out.extend_from_slice(&query.id.to_be_bytes());
    let mut flags = 0x8000 | 0x0080 | (rcode & 0x000F);
    if query.rd {
        flags |= 0x0100;
    }
    if rcode == NOERROR && count < answers.len() {
        flags |= 0x0200;
    }
    out.extend_from_slice(&flags.to_be_bytes());
    out.extend_from_slice(&1u16.to_be_bytes());
    out.extend_from_slice(&(count as u16).to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&encoded);
    out.extend_from_slice(&query.qtype.to_be_bytes());
    out.extend_from_slice(&query.qclass.to_be_bytes());
    if rcode == NOERROR {
        for ip in &answers[..count] {
            let (rdtype, rdlen) = record_family(ip);
            out.extend_from_slice(&encoded);
            out.extend_from_slice(&rdtype.to_be_bytes());
            out.extend_from_slice(&CLASS_IN.to_be_bytes());
            out.extend_from_slice(&5u32.to_be_bytes());
            out.extend_from_slice(&(rdlen as u16).to_be_bytes());
            match ip {
                IpAddr::V4(ip) => out.extend_from_slice(&ip.octets()),
                IpAddr::V6(ip) => out.extend_from_slice(&ip.octets()),
            }
        }
    }
    out
}

#[derive(Debug, Clone)]
pub struct Config {
    pub zone_suffix: String,
    pub upstream: Option<SocketAddr>,
    pub upstream_timeout: Duration,
}

fn in_zone(name: &str, suffix: &str, dot_suffix: &str) -> bool {
    !suffix.is_empty() && (name == suffix || name.ends_with(dot_suffix))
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

async fn zone_response(query: &Query, records: &Records, max_packet: usize) -> Vec<u8> {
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

pub async fn serve(socket: UdpSocket, records: Records, cfg: Config) {
    let suffix = normalize(&cfg.zone_suffix);
    let dot_suffix = format!(".{suffix}");
    let upstream_timeout = cfg.upstream_timeout;
    let socket = Arc::new(socket);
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
    let mut buf = vec![0u8; MAX_PACKET];
    loop {
        let Ok((len, src)) = socket.recv_from(&mut buf).await else {
            continue;
        };
        if len == 0 {
            continue;
        }
        let Ok(query) = parse_query(&buf[..len]) else {
            continue;
        };
        if query.qclass != CLASS_IN {
            let response = build_response(&query, NOTIMP, &[]);
            let _ = socket.send_to(&response, src).await;
            continue;
        }
        if in_zone(&query.name, &suffix, &dot_suffix) {
            let response = zone_response(&query, &records, MAX_PACKET).await;
            let _ = socket.send_to(&response, src).await;
            continue;
        }
        let Some(upstream) = cfg.upstream else {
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
    loop {
        let Ok((stream, _src)) = listener.accept().await else {
            continue;
        };
        let records = records.clone();
        let cfg = cfg.clone();
        let permits = Arc::clone(&permits);
        let suffix = suffix.clone();
        let dot_suffix = dot_suffix.clone();
        tokio::spawn(async move {
            let mut stream = stream;
            loop {
                let mut len_buf = [0u8; 2];
                if stream.read_exact(&mut len_buf).await.is_err() {
                    return;
                }
                let len = usize::from(u16::from_be_bytes(len_buf));
                if !(HEADER_LEN..=MAX_TCP_PACKET).contains(&len) {
                    return;
                }
                let mut buf = vec![0u8; len];
                if stream.read_exact(&mut buf).await.is_err() {
                    return;
                }
                let Ok(query) = parse_query(&buf) else {
                    return;
                };
                let response = if query.qclass != CLASS_IN {
                    build_response_sized(&query, NOTIMP, &[], MAX_TCP_PACKET)
                } else if in_zone(&query.name, &suffix, &dot_suffix) {
                    zone_response(&query, &records, MAX_TCP_PACKET).await
                } else if let Some(upstream) = cfg.upstream {
                    let Ok(_permit) = Arc::clone(&permits).try_acquire_owned() else {
                        let response = build_response_sized(&query, SERVFAIL, &[], MAX_TCP_PACKET);
                        if write_frame(&mut stream, &response).await.is_err() {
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
                if write_frame(&mut stream, &response).await.is_err() {
                    return;
                }
            }
        });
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

    async fn start(records: Records, cfg: Config) -> SocketAddr {
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = socket.local_addr().unwrap();
        tokio::spawn(serve(socket, records, cfg));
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
        Config {
            zone_suffix: "cluster.local".to_string(),
            upstream,
            upstream_timeout: Duration::from_millis(200),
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
        let addr = start(records, cfg(None)).await;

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

    fn stalled_cfg(upstream: SocketAddr) -> Config {
        Config {
            zone_suffix: "cluster.local".to_string(),
            upstream: Some(upstream),
            upstream_timeout: Duration::from_secs(30),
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
        for _ in 0..40 {
            if let Ok(stream) = TcpStream::connect(addr).await {
                return stream;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("no tcp listener on {addr}");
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
}
