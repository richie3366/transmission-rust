//! IP addresses and ports, with the compact binary forms used by BitTorrent.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use crate::types::PeerFrom;

/// Bytes of an IPv4 address and port in compact form.
pub const COMPACT_V4_LEN: usize = 6;
/// Bytes of an IPv6 address and port in compact form.
pub const COMPACT_V6_LEN: usize = 18;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AddressFamily {
    V4,
    V6,
}

impl AddressFamily {
    pub const ALL: [Self; 2] = [Self::V4, Self::V6];

    /// Bytes of an address and port in compact form.
    #[must_use]
    pub fn compact_len(self) -> usize {
        match self {
            Self::V4 => COMPACT_V4_LEN,
            Self::V6 => COMPACT_V6_LEN,
        }
    }

    /// The address that means "every interface".
    #[must_use]
    pub fn any(self) -> IpAddr {
        match self {
            Self::V4 => Ipv4Addr::UNSPECIFIED.into(),
            Self::V6 => Ipv6Addr::UNSPECIFIED.into(),
        }
    }
}

impl std::fmt::Display for AddressFamily {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::V4 => "IPv4",
            Self::V6 => "IPv6",
        })
    }
}

/// Address classes from <https://en.wikipedia.org/wiki/Reserved_IP_addresses>.
pub trait AddressExt {
    fn family(&self) -> AddressFamily;
    /// The address without a port, in network byte order.
    fn compact(&self) -> Vec<u8>;
    /// Reachable from the whole Internet.
    fn is_global_unicast(&self) -> bool;
    /// 0.0.0.0/8
    fn is_ipv4_current_network(&self) -> bool;
    /// 10.0.0.0/8
    fn is_ipv4_10_private(&self) -> bool;
    /// 100.64.0.0/10
    fn is_ipv4_carrier_grade_nat(&self) -> bool;
    /// 127.0.0.0/8
    fn is_ipv4_loopback(&self) -> bool;
    /// 169.254.0.0/16
    fn is_ipv4_link_local(&self) -> bool;
    /// 172.16.0.0/12
    fn is_ipv4_172_private(&self) -> bool;
    /// 192.0.0.0/24
    fn is_ipv4_ietf_protocol_assignment(&self) -> bool;
    /// 192.0.2.0/24
    fn is_ipv4_test_net_1(&self) -> bool;
    /// 192.88.99.0/24
    fn is_ipv4_6to4_relay(&self) -> bool;
    /// 192.168.0.0/16
    fn is_ipv4_192_168_private(&self) -> bool;
    /// 198.18.0.0/15
    fn is_ipv4_benchmark(&self) -> bool;
    /// 198.51.100.0/24
    fn is_ipv4_test_net_2(&self) -> bool;
    /// 203.0.113.0/24
    fn is_ipv4_test_net_3(&self) -> bool;
    /// 224.0.0.0/4
    fn is_ipv4_multicast(&self) -> bool;
    /// 233.252.0.0/24
    fn is_ipv4_mcast_test_net(&self) -> bool;
    /// 240.0.0.0/4, except 255.255.255.255
    fn is_ipv4_reserved_class_e(&self) -> bool;
    /// 255.255.255.255
    fn is_ipv4_limited_broadcast(&self) -> bool;
    /// `::`
    fn is_ipv6_unspecified(&self) -> bool;
    /// `::1`
    fn is_ipv6_loopback(&self) -> bool;
    /// `::ffff:0:0/96`
    fn is_ipv6_ipv4_mapped(&self) -> bool;
    /// `2001::/32`
    fn is_ipv6_teredo(&self) -> bool;
    /// `2002::/16`
    fn is_ipv6_6to4(&self) -> bool;
    /// `fe80::/10`
    fn is_ipv6_link_local(&self) -> bool;
    /// `ff00::/8`
    fn is_ipv6_multicast(&self) -> bool;
    /// The IPv4 address inside a mapped IPv6 address.
    fn unmapped_ipv4(&self) -> Option<IpAddr>;
}

fn v4(address: &IpAddr, test: impl FnOnce([u8; 4]) -> bool) -> bool {
    matches!(address, IpAddr::V4(ip) if test(ip.octets()))
}

fn v6(address: &IpAddr, test: impl FnOnce([u16; 8]) -> bool) -> bool {
    matches!(address, IpAddr::V6(ip) if test(ip.segments()))
}

impl AddressExt for IpAddr {
    fn family(&self) -> AddressFamily {
        match self {
            Self::V4(_) => AddressFamily::V4,
            Self::V6(_) => AddressFamily::V6,
        }
    }

    fn compact(&self) -> Vec<u8> {
        match self {
            Self::V4(ip) => ip.octets().to_vec(),
            Self::V6(ip) => ip.octets().to_vec(),
        }
    }

    fn is_global_unicast(&self) -> bool {
        !(self.is_ipv4_current_network()
            || self.is_ipv4_10_private()
            || self.is_ipv4_carrier_grade_nat()
            || self.is_ipv4_loopback()
            || self.is_ipv4_link_local()
            || self.is_ipv4_172_private()
            || self.is_ipv4_ietf_protocol_assignment()
            || self.is_ipv4_test_net_1()
            || self.is_ipv4_6to4_relay()
            || self.is_ipv4_192_168_private()
            || self.is_ipv4_benchmark()
            || self.is_ipv4_test_net_2()
            || self.is_ipv4_test_net_3()
            || self.is_ipv4_multicast()
            || self.is_ipv4_reserved_class_e()
            || self.is_ipv4_limited_broadcast()
            || self.is_ipv6_unspecified()
            || self.is_ipv6_loopback()
            || self.is_ipv6_multicast()
            || self.is_ipv6_link_local())
    }

    fn is_ipv4_current_network(&self) -> bool {
        v4(self, |ip| ip[0] == 0)
    }

    fn is_ipv4_10_private(&self) -> bool {
        v4(self, |ip| ip[0] == 10)
    }

    fn is_ipv4_carrier_grade_nat(&self) -> bool {
        v4(self, |ip| ip[0] == 100 && ip[1] & 0xC0 == 64)
    }

    fn is_ipv4_loopback(&self) -> bool {
        v4(self, |ip| ip[0] == 127)
    }

    fn is_ipv4_link_local(&self) -> bool {
        v4(self, |ip| ip[..2] == [169, 254])
    }

    fn is_ipv4_172_private(&self) -> bool {
        v4(self, |ip| ip[0] == 172 && ip[1] & 0xF0 == 16)
    }

    fn is_ipv4_ietf_protocol_assignment(&self) -> bool {
        v4(self, |ip| ip[..3] == [192, 0, 0])
    }

    fn is_ipv4_test_net_1(&self) -> bool {
        v4(self, |ip| ip[..3] == [192, 0, 2])
    }

    fn is_ipv4_6to4_relay(&self) -> bool {
        v4(self, |ip| ip[..3] == [192, 88, 99])
    }

    fn is_ipv4_192_168_private(&self) -> bool {
        v4(self, |ip| ip[..2] == [192, 168])
    }

    fn is_ipv4_benchmark(&self) -> bool {
        v4(self, |ip| ip[0] == 198 && ip[1] & 0xFE == 18)
    }

    fn is_ipv4_test_net_2(&self) -> bool {
        v4(self, |ip| ip[..3] == [198, 51, 100])
    }

    fn is_ipv4_test_net_3(&self) -> bool {
        v4(self, |ip| ip[..3] == [203, 0, 113])
    }

    fn is_ipv4_multicast(&self) -> bool {
        v4(self, |ip| ip[0] & 0xF0 == 224)
    }

    fn is_ipv4_mcast_test_net(&self) -> bool {
        v4(self, |ip| ip[..3] == [233, 252, 0])
    }

    fn is_ipv4_reserved_class_e(&self) -> bool {
        v4(self, |ip| ip[0] & 0xF0 == 240 && ip != [255; 4])
    }

    fn is_ipv4_limited_broadcast(&self) -> bool {
        v4(self, |ip| ip == [255; 4])
    }

    fn is_ipv6_unspecified(&self) -> bool {
        v6(self, |ip| ip == [0; 8])
    }

    fn is_ipv6_loopback(&self) -> bool {
        v6(self, |ip| ip == [0, 0, 0, 0, 0, 0, 0, 1])
    }

    fn is_ipv6_ipv4_mapped(&self) -> bool {
        v6(self, |ip| ip[..6] == [0, 0, 0, 0, 0, 0xFFFF])
    }

    fn is_ipv6_teredo(&self) -> bool {
        v6(self, |ip| ip[..2] == [0x2001, 0])
    }

    fn is_ipv6_6to4(&self) -> bool {
        v6(self, |ip| ip[0] == 0x2002)
    }

    fn is_ipv6_link_local(&self) -> bool {
        v6(self, |ip| ip[0] & 0xFFC0 == 0xFE80)
    }

    fn is_ipv6_multicast(&self) -> bool {
        v6(self, |ip| ip[0] >> 8 == 0xFF)
    }

    fn unmapped_ipv4(&self) -> Option<IpAddr> {
        match self {
            Self::V6(ip) => ip.to_ipv4_mapped().map(Self::V4),
            Self::V4(_) => None,
        }
    }
}

/// Parses an IPv6 address. A zone such as `%eth0` is allowed and dropped.
fn parse_v6(text: &str) -> Option<IpAddr> {
    let address = match text.split_once('%') {
        Some((address, zone)) if !zone.is_empty() => address,
        _ => text,
    };
    address.parse().ok().map(IpAddr::V6)
}

/// Parses an IPv4 address. Numbers may have leading zeros, as in some blocklists. They are
/// decimal all the same.
fn parse_v4(text: &str) -> Option<IpAddr> {
    let mut octets = [0; 4];
    let mut parts = text.split('.');
    for octet in &mut octets {
        let part = parts.next().filter(|part| part.bytes().all(|byte| byte.is_ascii_digit()))?;
        *octet = part.parse().ok()?;
    }
    parts.next().is_none().then(|| IpAddr::from(octets))
}

/// Splits `1.2.3.4`, `1.2.3.4:80`, `::1`, `[::1]` or `[::1]:80` into an address and a port.
fn parse_parts(text: &str) -> Option<(IpAddr, u16)> {
    let (address, port): (IpAddr, _) = if let Some(rest) = text.strip_prefix('[') {
        let (address, rest) = rest.split_once(']')?;
        (parse_v6(address)?, rest.strip_prefix(':'))
    } else {
        match text.split_once(':') {
            Some((_, rest)) if rest.contains(':') => (parse_v6(text)?, None),
            Some((address, port)) => (parse_v4(address)?, Some(port)),
            None => (parse_v4(text)?, None),
        }
    };

    let port = match port {
        Some(port) => crate::num::parse_int(port).filter(|port| *port != 0)?,
        None => 0,
    };
    Some((address, port))
}

/// Parses an address. A port or square brackets around the address are allowed and ignored.
#[must_use]
pub fn parse_address(text: &str) -> Option<IpAddr> {
    parse_parts(text).map(|(address, _)| address)
}

/// An IP address and a port. A port of zero means it is unknown.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SocketAddress {
    pub address: IpAddr,
    pub port: u16,
}

impl SocketAddress {
    #[must_use]
    pub fn new(address: IpAddr, port: u16) -> Self {
        Self { address, port }
    }

    /// The port is zero if `text` has none.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        parse_parts(text).map(|(address, port)| Self { address, port })
    }

    /// Reads 6 bytes (IPv4) or 18 bytes (IPv6). Any other length is an error.
    #[must_use]
    pub fn from_compact(bytes: &[u8]) -> Option<Self> {
        let (address, port) = bytes.split_last_chunk::<2>()?;
        let address = if let Ok(ip) = <[u8; 4]>::try_from(address) {
            IpAddr::from(ip)
        } else {
            IpAddr::from(<[u8; 16]>::try_from(address).ok()?)
        };
        Some(Self { address, port: u16::from_be_bytes(*port) })
    }

    pub fn write_compact(&self, out: &mut Vec<u8>) {
        match self.address {
            IpAddr::V4(ip) => out.extend(ip.octets()),
            IpAddr::V6(ip) => out.extend(ip.octets()),
        }
        out.extend(self.port.to_be_bytes());
    }

    #[must_use]
    pub fn family(&self) -> AddressFamily {
        self.address.family()
    }

    /// Whether we could connect to a peer at this address.
    ///
    /// Loopback is accepted only from sources that can name our own machine.
    #[must_use]
    pub fn is_valid_for_peers(&self, from: PeerFrom) -> bool {
        let ip = &self.address;
        let is_loopback = ip.is_ipv4_loopback() || ip.is_ipv6_loopback();
        let loopback_allowed =
            matches!(from, PeerFrom::Incoming | PeerFrom::Lpd | PeerFrom::Resume);

        self.port != 0
            && !ip.is_ipv6_link_local()
            && !ip.is_ipv6_ipv4_mapped()
            && !ip.is_ipv4_current_network()
            && !ip.is_ipv6_unspecified()
            && !ip.is_ipv4_multicast()
            && !ip.is_ipv6_multicast()
            && (loopback_allowed || !is_loopback)
    }
}

impl std::fmt::Display for SocketAddress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.address {
            IpAddr::V4(ip) => write!(f, "{ip}:{}", self.port),
            IpAddr::V6(ip) => write!(f, "[{ip}]:{}", self.port),
        }
    }
}

impl From<SocketAddr> for SocketAddress {
    fn from(from: SocketAddr) -> Self {
        Self { address: from.ip(), port: from.port() }
    }
}

impl From<SocketAddress> for SocketAddr {
    fn from(from: SocketAddress) -> Self {
        Self::new(from.address, from.port)
    }
}

/// A peer address and the flags sent with it in peer exchange messages.
#[derive(Clone, Copy, Debug)]
pub struct Pex {
    pub socket_address: SocketAddress,
    pub flags: u8,
}

/// Flags do not take part in comparisons: one address is one peer.
impl PartialEq for Pex {
    fn eq(&self, other: &Self) -> bool {
        self.socket_address == other.socket_address
    }
}

impl Eq for Pex {}

impl PartialOrd for Pex {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Pex {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.socket_address.cmp(&other.socket_address)
    }
}

impl Pex {
    #[must_use]
    pub fn new(socket_address: SocketAddress) -> Self {
        Self { socket_address, flags: 0 }
    }

    /// Reads a list of addresses. Extra bytes at the end are ignored.
    ///
    /// `flags` is used only if it has one byte for each address.
    #[must_use]
    pub fn from_compact(family: AddressFamily, bytes: &[u8], flags: &[u8]) -> Vec<Self> {
        let chunks = bytes.chunks_exact(family.compact_len());
        let flags = if flags.len() == chunks.len() { flags } else { &[] };
        chunks
            .enumerate()
            .filter_map(|(i, chunk)| {
                let socket_address = SocketAddress::from_compact(chunk)?;
                Some(Self { socket_address, flags: flags.get(i).copied().unwrap_or(0) })
            })
            .collect()
    }

    #[must_use]
    pub fn to_compact(peers: &[Self]) -> Vec<u8> {
        let mut out = Vec::new();
        for peer in peers {
            peer.socket_address.write_compact(&mut out);
        }
        out
    }
}
