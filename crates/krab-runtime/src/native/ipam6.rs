use super::{State, Subnet};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::net::{Ipv4Addr, Ipv6Addr};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "StoredCidr")]
struct Cidr {
    network: Ipv6Addr,
    prefix: u8,
}

#[derive(Deserialize)]
struct StoredCidr {
    network: Ipv6Addr,
    prefix: u8,
}

impl TryFrom<StoredCidr> for Cidr {
    type Error = io::Error;

    fn try_from(StoredCidr { network, prefix }: StoredCidr) -> io::Result<Self> {
        if !(64..=126).contains(&prefix)
            || u128::from(network) & (u128::MAX >> prefix) != 0
            || network.is_multicast()
            || network.is_unicast_link_local()
            || network.is_unspecified()
            || network.to_ipv4_mapped().is_some()
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid IPv6 pod CIDR",
            ));
        }
        Ok(Self { network, prefix })
    }
}

impl Cidr {
    fn parse(value: &str) -> io::Result<Self> {
        let invalid = || io::Error::new(io::ErrorKind::InvalidInput, "invalid IPv6 pod CIDR");
        let (address, prefix) = value.split_once('/').ok_or_else(invalid)?;
        Self::try_from(StoredCidr {
            network: address.parse().map_err(|_| invalid())?,
            prefix: prefix.parse().map_err(|_| invalid())?,
        })
    }

    fn gateway(self) -> Ipv6Addr {
        Ipv6Addr::from(u128::from(self.network) + 1)
    }

    fn assignable(self) -> (u128, u128) {
        (
            u128::from(self.gateway()) + 1,
            u128::from(self.network) | (u128::MAX >> self.prefix),
        )
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(try_from = "StoredAllocations")]
struct Allocations {
    cidr: Cidr,
    cursor: Option<Ipv6Addr>,
    addresses: BTreeMap<String, Ipv6Addr>,
}

#[derive(Deserialize)]
struct StoredAllocations {
    cidr: Cidr,
    cursor: Option<Ipv6Addr>,
    addresses: BTreeMap<String, Ipv6Addr>,
}

impl TryFrom<StoredAllocations> for Allocations {
    type Error = io::Error;

    fn try_from(
        StoredAllocations {
            cidr,
            cursor,
            addresses,
        }: StoredAllocations,
    ) -> io::Result<Self> {
        let (first, last) = cidr.assignable();
        let in_range = |ip| (first..=last).contains(&u128::from(ip));
        let mut seen = BTreeSet::new();
        if cursor.is_some_and(|ip| !in_range(ip))
            || addresses
                .values()
                .any(|&ip| !in_range(ip) || !seen.insert(ip))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid IPv6 pod allocation state",
            ));
        }
        Ok(Self {
            cidr,
            cursor,
            addresses,
        })
    }
}

impl Allocations {
    fn new(cidr: Cidr) -> Self {
        Self {
            cidr,
            cursor: None,
            addresses: BTreeMap::new(),
        }
    }

    fn candidate(&self, key: &str) -> io::Result<Ipv6Addr> {
        if let Some(ip) = self.addresses.get(key) {
            return Ok(*ip);
        }
        let used: BTreeSet<_> = self.addresses.values().copied().collect();
        let (first, last) = self.cidr.assignable();
        let mut candidate = self
            .cursor
            .map(u128::from)
            .filter(|cursor| (first..last).contains(cursor))
            .map_or(first, |cursor| cursor + 1);
        for _ in 0..=used.len() {
            let ip = Ipv6Addr::from(candidate);
            if !used.contains(&ip) {
                return Ok(ip);
            }
            candidate = if candidate == last {
                first
            } else {
                candidate + 1
            };
        }
        Err(io::Error::other("IPv6 pod CIDR is exhausted"))
    }

    fn reserve(
        &mut self,
        state: &mut State,
        key: &str,
        id: &str,
        uid: &str,
        ipv4: &Subnet,
    ) -> io::Result<(Ipv4Addr, Ipv6Addr)> {
        let ip6 = self.candidate(key)?;
        let ip4 = state.reserve(key, id, uid, ipv4)?;
        if self.addresses.insert(key.to_string(), ip6).is_none() {
            self.cursor = Some(ip6);
        }
        Ok((ip4, ip6))
    }

    fn forget(&mut self, state: &mut State, key: &str, uid: &str) {
        if state.forget_key(key, uid).is_some() {
            self.addresses.remove(key);
        }
    }
}

#[test]
fn accepts_usable_cidrs_and_preserves_gateway() {
    let cidr = Cidr::parse("fd00:1234::/64").unwrap();
    assert_eq!(cidr.gateway(), "fd00:1234::1".parse::<Ipv6Addr>().unwrap());
    for invalid in [
        "fd00::1/64",
        "fd00::/127",
        "fd00::/129",
        "fd00::",
        "fe80::/64",
        "ff00::/64",
        "::ffff:0:0/96",
    ] {
        assert!(Cidr::parse(invalid).is_err(), "{invalid}");
    }
}

#[test]
fn allocates_after_the_gateway_and_survives_reload() {
    let mut allocation = Allocations::new(Cidr::parse("fd00::/126").unwrap());
    let mut state: State =
        serde_json::from_slice(br#"{"subnet":"10.88.0.0/16","last":0,"pods":{}}"#).unwrap();
    let subnet = Subnet::parse_pod(&state.subnet).unwrap();
    let (a4, a6) = allocation
        .reserve(&mut state, "ns/a", "a", "u1", &subnet)
        .unwrap();
    assert_eq!(a4, Ipv4Addr::new(10, 88, 0, 2));
    assert_eq!(a6, "fd00::2".parse::<Ipv6Addr>().unwrap());
    let mut reloaded: Allocations =
        serde_json::from_slice(&serde_json::to_vec(&allocation).unwrap()).unwrap();
    let (_, b6) = reloaded
        .reserve(&mut state, "ns/b", "b", "u2", &subnet)
        .unwrap();
    assert_eq!(b6, "fd00::3".parse::<Ipv6Addr>().unwrap());
    assert!(
        reloaded
            .reserve(&mut state, "ns/c", "c", "u3", &subnet)
            .is_err()
    );
    assert!(!state.pods.contains_key("ns/c"));
    assert_eq!(
        reloaded
            .reserve(&mut state, "ns/a", "a2", "u1", &subnet)
            .unwrap(),
        (a4, a6)
    );
}

#[test]
fn rejects_stored_allocations_that_cannot_be_adopted() {
    for s in [
        r#"{"cidr":{"network":"fd00::","prefix":129},"cursor":null,"addresses":{}}"#,
        r#"{"cidr":{"network":"fd00::","prefix":64},"cursor":null,"addresses":{"a":"fd00::1"}}"#,
        r#"{"cidr":{"network":"fd00::","prefix":64},"cursor":null,"addresses":{"a":"fd00::2","b":"fd00::2"}}"#,
    ] {
        assert!(serde_json::from_str::<Allocations>(s).is_err());
    }
}

#[test]
fn retains_both_addresses_until_the_old_owner_is_forgotten() {
    let mut allocation = Allocations::new(Cidr::parse("fd00::/64").unwrap());
    let mut state = State::default();
    let subnet = Subnet::parse_pod("10.88.0.0/16").unwrap();
    let pair = allocation
        .reserve(&mut state, "ns/p", "a", "u1", &subnet)
        .unwrap();
    assert!(!state.drop_member("ns/p", "a"));
    allocation.forget(&mut state, "ns/p", "u2");
    assert_eq!(
        allocation
            .reserve(&mut state, "ns/p", "b", "u2", &subnet)
            .unwrap_err()
            .kind(),
        io::ErrorKind::AlreadyExists
    );
    allocation.forget(&mut state, "ns/p", "u1");
    assert!(!allocation.addresses.contains_key("ns/p"));
    let replacement = allocation
        .reserve(&mut state, "ns/p", "b", "u2", &subnet)
        .unwrap();
    assert_ne!(replacement.0, pair.0);
    assert_ne!(replacement.1, pair.1);
}
