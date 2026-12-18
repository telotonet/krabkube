#![no_main]

use libfuzzer_sys::fuzz_target;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

fn encode_query(name: &str, qtype: u16) -> Vec<u8> {
    let mut buf = vec![0x12, 0x34, 0x01, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0];
    for label in name.split('.') {
        buf.push(label.len() as u8);
        buf.extend_from_slice(label.as_bytes());
    }
    buf.push(0);
    buf.extend_from_slice(&qtype.to_be_bytes());
    buf.extend_from_slice(&1u16.to_be_bytes());
    buf
}

fuzz_target!(|bytes: [u8; 16]| {
    let v4 = IpAddr::V4(Ipv4Addr::from([bytes[0], bytes[1], bytes[2], bytes[3]]));
    let packet = encode_query(&krab_dns::reverse_name(&v4), 12);
    let query = krab_dns::parse_query(&packet).expect("reverse v4 query must parse");
    assert_eq!(query.name, krab_dns::reverse_name(&v4));
    assert!(krab_dns::is_reverse(&query.name));
    assert_eq!(query.qtype, 12);

    let v6 = IpAddr::V6(Ipv6Addr::from(bytes));
    let packet = encode_query(&krab_dns::reverse_name(&v6), 12);
    let query = krab_dns::parse_query(&packet).expect("reverse v6 query must parse");
    assert_eq!(query.name, krab_dns::reverse_name(&v6));
    assert!(krab_dns::is_reverse(&query.name));
});
