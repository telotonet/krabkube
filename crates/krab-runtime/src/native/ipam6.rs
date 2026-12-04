use super::{State, Subnet};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::net::{Ipv4Addr, Ipv6Addr};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "StoredCidr")]
pub(super) struct Cidr {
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
    pub(super) fn parse(value: &str) -> io::Result<Self> {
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

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "StoredAllocations")]
pub(super) struct Allocations {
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

    pub(super) fn remove(&mut self, key: &str) -> Option<Ipv6Addr> {
        self.addresses.remove(key)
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
}

pub(super) fn adopt(state: &mut State, want: Option<&str>) -> io::Result<()> {
    match want.map(Cidr::parse).transpose()? {
        Some(cidr) if state.ipam6.as_ref().is_some_and(|a| a.cidr == cidr) => Ok(()),
        Some(cidr) => {
            state.ipam6 = Some(Allocations::new(cidr));
            Ok(())
        }
        None => {
            state.ipam6 = None;
            Ok(())
        }
    }
}

pub(super) fn reserve(
    state: &mut State,
    key: &str,
    id: &str,
    uid: &str,
    ipv4: &Subnet,
) -> io::Result<Option<(Ipv4Addr, Ipv6Addr)>> {
    let Some(mut allocations) = state.ipam6.take() else {
        return Ok(None);
    };
    let result = allocations.reserve(state, key, id, uid, ipv4);
    state.ipam6 = Some(allocations);
    result.map(Some)
}

pub(super) fn prefix(state: &State) -> Option<u8> {
    state.ipam6.as_ref().map(|a| a.cidr.prefix)
}

pub(super) fn gateway(state: &State) -> Option<(Ipv6Addr, u8)> {
    state
        .ipam6
        .as_ref()
        .map(|a| (a.cidr.gateway(), a.cidr.prefix))
}

pub(super) fn gateway_of(cidr: &str) -> Option<Ipv6Addr> {
    Cidr::parse(cidr).ok().map(|c| c.gateway())
}

pub(super) fn address_of(state: &State, key: &str) -> Option<Ipv6Addr> {
    state
        .ipam6
        .as_ref()
        .and_then(|a| a.addresses.get(key).copied())
}

pub(super) fn restore_address(state: &mut State, key: &str, ip: Ipv6Addr) {
    if let Some(allocations) = state.ipam6.as_mut() {
        allocations.addresses.insert(key.to_string(), ip);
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
    let mut state: State =
        serde_json::from_slice(br#"{"subnet":"10.88.0.0/16","last":0,"pods":{}}"#).unwrap();
    adopt(&mut state, Some("fd00::/126")).unwrap();
    assert_eq!(gateway(&state), Some(("fd00::1".parse().unwrap(), 126)));
    let subnet = Subnet::parse_pod(&state.subnet).unwrap();
    let (a4, a6) = reserve(&mut state, "ns/a", "a", "u1", &subnet)
        .unwrap()
        .unwrap();
    assert_eq!(a4, Ipv4Addr::new(10, 88, 0, 2));
    assert_eq!(a6, "fd00::2".parse::<Ipv6Addr>().unwrap());
    let mut reloaded: State = serde_json::from_slice(&serde_json::to_vec(&state).unwrap()).unwrap();
    let (_, b6) = reserve(&mut reloaded, "ns/b", "b", "u2", &subnet)
        .unwrap()
        .unwrap();
    assert_eq!(b6, "fd00::3".parse::<Ipv6Addr>().unwrap());
    assert!(reserve(&mut reloaded, "ns/c", "c", "u3", &subnet).is_err());
    assert!(!reloaded.pods.contains_key("ns/c"));
    assert_eq!(
        reserve(&mut reloaded, "ns/a", "a2", "u1", &subnet)
            .unwrap()
            .unwrap(),
        (a4, a6)
    );
}

#[test]
fn rejects_stored_allocations_that_cannot_be_adopted() {
    for s in [
        r#"{"subnet":"10.88.0.0/16","last":0,"pods":{},"ipam6":{"cidr":{"network":"fd00::","prefix":129},"cursor":null,"addresses":{}}}"#,
        r#"{"subnet":"10.88.0.0/16","last":0,"pods":{},"ipam6":{"cidr":{"network":"fd00::","prefix":64},"cursor":null,"addresses":{"a":"fd00::1"}}}"#,
        r#"{"subnet":"10.88.0.0/16","last":0,"pods":{},"ipam6":{"cidr":{"network":"fd00::","prefix":64},"cursor":null,"addresses":{"a":"fd00::2","b":"fd00::2"}}}"#,
    ] {
        assert!(serde_json::from_str::<State>(s).is_err());
    }
}

#[test]
fn retains_both_addresses_until_the_old_owner_is_forgotten() {
    let mut state = State::default();
    adopt(&mut state, Some("fd00::/64")).unwrap();
    let net = Subnet::parse_pod("10.88.0.0/16").unwrap();
    let pair = reserve(&mut state, "ns/p", "a", "u1", &net)
        .unwrap()
        .unwrap();
    assert!(!state.drop_member("ns/p", "a"));
    assert!(state.forget_key("ns/p", "u2").is_none());
    assert_eq!(
        reserve(&mut state, "ns/p", "b", "u2", &net)
            .unwrap_err()
            .kind(),
        io::ErrorKind::AlreadyExists
    );
    assert!(state.forget_key("ns/p", "u1").is_some());
    let replacement = reserve(&mut state, "ns/p", "b", "u2", &net)
        .unwrap()
        .unwrap();
    assert_ne!(replacement.0, pair.0);
    assert_ne!(replacement.1, pair.1);
}

#[test]
fn reconfiguring_the_cidr_replaces_allocations() {
    let mut state = State::default();
    assert!(adopt(&mut state, Some("fe80::/64")).is_err());
    adopt(&mut state, Some("fd00::/64")).unwrap();
    let net = Subnet::parse_pod("10.88.0.0/16").unwrap();
    let pair = reserve(&mut state, "ns/p", "a", "u1", &net)
        .unwrap()
        .unwrap();
    adopt(&mut state, Some("fd00::/64")).unwrap();
    assert_eq!(
        reserve(&mut state, "ns/p", "a", "u1", &net)
            .unwrap()
            .unwrap(),
        pair
    );
    adopt(&mut state, Some("fd01::/64")).unwrap();
    assert_eq!(
        state.ipam6.as_ref().unwrap().cidr,
        Cidr::parse("fd01::/64").unwrap()
    );
    assert!(state.ipam6.as_ref().unwrap().addresses.is_empty());
    adopt(&mut state, None).unwrap();
    assert!(state.ipam6.is_none());
}

#[test]
fn ipv4_only_state_files_carry_no_ipv6_map() {
    let mut state: State = serde_json::from_slice(
        br#"{"subnet":"10.88.0.0/16","last":2,"pods":{"ns/p":{"ip":"10.88.0.2","members":["c"],"uid":"u1"}},"ports":{},"parked":{}}"#,
    )
    .unwrap();
    assert!(state.ipam6.is_none());
    let net = Subnet::parse_pod(&state.subnet).unwrap();
    assert_eq!(reserve(&mut state, "ns/q", "c2", "u2", &net).unwrap(), None);
    assert!(!state.pods.contains_key("ns/q"));
    let saved = serde_json::to_vec(&state).unwrap();
    assert!(!saved.windows(5).any(|w| w == b"ipam6"));
    assert_eq!(state, serde_json::from_slice(&saved).unwrap());
}
