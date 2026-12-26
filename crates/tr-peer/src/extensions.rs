//! Messages of the extension protocol ([BEP 10](https://www.bittorrent.org/beps/bep_0010.html)).

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use tr_base::net::{AddressExt, AddressFamily, Pex, SocketAddress};
use tr_base::strings::to_utf8;
use tr_variant::{Map, Variant, benc};

/// The IDs under which we accept messages. Each side chooses its own.
pub const HANDSHAKE_ID: u8 = 0;
pub const PEX_ID: u8 = 1;
pub const HOLEPUNCH_ID: u8 = 2;
pub const METADATA_ID: u8 = 3;

/// Some programs refuse messages with more peers.
pub const MAX_PEX_PEERS: usize = 50;

fn parse_map(payload: &[u8]) -> Option<Map> {
    match benc::parse(payload).ok()? {
        Variant::Map(map) => Some(map),
        _ => None,
    }
}

fn bytes<'a>(map: &'a Map, key: &str) -> Option<&'a [u8]> {
    map.get(key)?.as_bytes()
}

fn int(map: &Map, key: &str) -> Option<i64> {
    map.get(key)?.as_i64()
}

/// The IDs under which a peer accepts messages. Zero means that it does not.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MessageIds {
    pub pex: u8,
    pub holepunch: u8,
    pub metadata: u8,
}

/// What peers tell about themselves. Everything is optional.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Handshake {
    pub ids: MessageIds,
    /// The name and version of the program.
    pub client: Option<String>,
    pub prefers_encryption: Option<bool>,
    /// The port on which the peer accepts connections.
    pub port: Option<u16>,
    pub ipv4: Option<Ipv4Addr>,
    pub ipv6: Option<Ipv6Addr>,
    /// The address of the receiver, as the sender sees it.
    pub your_ip: Option<IpAddr>,
    /// How many requests may wait for an answer.
    pub request_limit: Option<usize>,
    /// Does not want to download anything (BEP 21).
    pub is_upload_only: Option<bool>,
    /// The size of the torrent's description (BEP 9).
    pub metadata_size: Option<i64>,
}

impl Handshake {
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut map = Map::new();
        if let Some(prefers) = self.prefers_encryption {
            map.insert("e", prefers);
        }
        if let Some(ip) = self.ipv4 {
            map.insert("ipv4", &ip.octets()[..]);
        }
        if let Some(ip) = self.ipv6 {
            map.insert("ipv6", &ip.octets()[..]);
        }
        let ids = [
            ("ut_holepunch", self.ids.holepunch),
            ("ut_metadata", self.ids.metadata),
            ("ut_pex", self.ids.pex),
        ];
        let ids = ids.into_iter().filter(|(_, id)| *id != 0);
        let ids: Map = ids.map(|(name, id)| (name, Variant::Int(id.into()))).collect();
        if !ids.is_empty() {
            map.insert("m", ids);
        }
        if let Some(size) = self.metadata_size {
            map.insert("metadata_size", Variant::Int(size));
        }
        if let Some(port) = self.port {
            map.insert("p", Variant::Int(port.into()));
        }
        if let Some(limit) = self.request_limit {
            map.insert("reqq", limit);
        }
        if let Some(is_upload_only) = self.is_upload_only {
            map.insert("upload_only", is_upload_only);
        }
        if let Some(client) = &self.client {
            map.insert("v", client.as_str());
        }
        if let Some(ip) = self.your_ip {
            map.insert("yourip", &ip.compact()[..]);
        }
        benc::to_bytes(&map.into())
    }

    #[must_use]
    pub fn parse(payload: &[u8]) -> Option<Self> {
        let map = parse_map(payload)?;
        let id = |name| {
            let id = map.map("m").and_then(|ids| int(ids, name));
            id.and_then(|id| u8::try_from(id).ok()).unwrap_or(0)
        };
        let flag = |name| int(&map, name).map(|value| value != 0);
        let v4 = |name| bytes(&map, name)?.try_into().ok().map(<[u8; 4]>::into);
        let v6 = |name| bytes(&map, name)?.try_into().ok().map(<[u8; 16]>::into);
        let your_v4 = v4("yourip").map(IpAddr::V4);
        Some(Self {
            ids: MessageIds {
                pex: id("ut_pex"),
                holepunch: id("ut_holepunch"),
                metadata: id("ut_metadata"),
            },
            client: bytes(&map, "v").map(to_utf8),
            prefers_encryption: flag("e"),
            port: int(&map, "p").and_then(|port| port.try_into().ok()).filter(|port| *port != 0),
            ipv4: v4("ipv4"),
            ipv6: v6("ipv6"),
            your_ip: your_v4.or_else(|| v6("yourip").map(IpAddr::V6)),
            request_limit: int(&map, "reqq")
                .and_then(|limit| limit.try_into().ok())
                .filter(|limit| *limit > 0),
            is_upload_only: flag("upload_only"),
            metadata_size: int(&map, "metadata_size"),
        })
    }
}

/// Peers that joined or left ([BEP 11](https://www.bittorrent.org/beps/bep_0011.html)).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PeerExchange {
    pub added: Vec<Pex>,
    pub dropped: Vec<Pex>,
}

impl PeerExchange {
    const KEYS: [(AddressFamily, [&'static str; 3]); 2] = [
        (AddressFamily::V4, ["added", "added.f", "dropped"]),
        (AddressFamily::V6, ["added6", "added6.f", "dropped6"]),
    ];

    /// Lists are cut to [`MAX_PEX_PEERS`] for each family.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut map = Map::new();
        for (family, [added_key, flags_key, dropped_key]) in Self::KEYS {
            let select = |peers: &[Pex]| -> Vec<Pex> {
                let peers = peers.iter().filter(|peer| peer.socket_address.family() == family);
                peers.take(MAX_PEX_PEERS).copied().collect()
            };
            let (added, dropped) = (select(&self.added), select(&self.dropped));
            if !added.is_empty() {
                let flags: Vec<u8> = added.iter().map(|peer| peer.flags).collect();
                map.insert(added_key, &Pex::to_compact(&added)[..]);
                map.insert(flags_key, &flags[..]);
            }
            if !dropped.is_empty() {
                map.insert(dropped_key, &Pex::to_compact(&dropped)[..]);
            }
        }
        benc::to_bytes(&map.into())
    }

    /// Reads the new peers. Others are of no use to us.
    #[must_use]
    pub fn parse(payload: &[u8]) -> Option<Self> {
        let map = parse_map(payload)?;
        let mut added = Vec::new();
        for (family, [added_key, flags_key, _]) in Self::KEYS {
            let flags = bytes(&map, flags_key).unwrap_or_default();
            let mut peers =
                Pex::from_compact(family, bytes(&map, added_key).unwrap_or_default(), flags);
            peers.truncate(MAX_PEX_PEERS);
            added.extend(peers);
        }
        Some(Self { added, dropped: Vec::new() })
    }
}

/// Transfers the description of a torrent ([BEP 9](https://www.bittorrent.org/beps/bep_0009.html)).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MetadataMessage<'a> {
    Request { piece: i64 },
    Data { piece: i64, total_size: i64, data: &'a [u8] },
    Reject { piece: i64 },
}

impl<'a> MetadataMessage<'a> {
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let (kind, piece) = match *self {
            Self::Request { piece } => (0, piece),
            Self::Data { piece, .. } => (1, piece),
            Self::Reject { piece } => (2, piece),
        };
        let mut map = Map::new();
        map.insert("msg_type", Variant::Int(kind));
        map.insert("piece", Variant::Int(piece));
        if let Self::Data { total_size, .. } = self {
            map.insert("total_size", Variant::Int(*total_size));
        }
        let mut out = benc::to_bytes(&map.into());
        if let Self::Data { data, .. } = self {
            // The data follows the map.
            out.extend_from_slice(data);
        }
        out
    }

    #[must_use]
    pub fn parse(payload: &'a [u8]) -> Option<Self> {
        let (map, len) = benc::parse_prefix(payload);
        let map = map.ok()?;
        let map = map.as_map()?;
        let piece = int(map, "piece")?;
        Some(match int(map, "msg_type")? {
            0 => Self::Request { piece },
            1 => {
                let total_size = int(map, "total_size").unwrap_or(0);
                Self::Data { piece, total_size, data: payload.get(len..)? }
            }
            2 => Self::Reject { piece },
            _ => return None,
        })
    }
}

/// Why a peer cannot introduce us to another one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum HolepunchError {
    NoSuchPeer = 1,
    NotConnected = 2,
    NoSupport = 3,
    NoSelf = 4,
}

/// Connects two peers behind routers with the help of a third one
/// ([BEP 55](https://www.bittorrent.org/beps/bep_0055.html)).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HolepunchMessage {
    /// Asks to be introduced to a peer.
    Rendezvous(SocketAddress),
    /// Asks to connect to a peer now. It gets the same message about us.
    Connect(SocketAddress),
    /// The code may be one that we do not know.
    Error(SocketAddress, u32),
}

impl HolepunchMessage {
    /// Always has an error code, because not all programs accept messages without one.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let (kind, address, error) = match self {
            Self::Rendezvous(address) => (0, address, 0),
            Self::Connect(address) => (1, address, 0),
            Self::Error(address, error) => (2, address, *error),
        };
        let family = match address.family() {
            AddressFamily::V4 => 0,
            AddressFamily::V6 => 1,
        };
        let mut out = vec![kind, family];
        address.write_compact(&mut out);
        out.extend(error.to_be_bytes());
        out
    }

    #[must_use]
    pub fn parse(payload: &[u8]) -> Option<Self> {
        let (&[kind, family], rest) = payload.split_first_chunk()?;
        let family = match family {
            0 => AddressFamily::V4,
            1 => AddressFamily::V6,
            _ => return None,
        };
        let (address, rest) = rest.split_at_checked(family.compact_len())?;
        let address = SocketAddress::from_compact(address)?;
        let error = match rest {
            [] => None,
            _ => Some(u32::from_be_bytes(rest.try_into().ok()?)),
        };
        match (kind, error) {
            (0, None | Some(0)) => Some(Self::Rendezvous(address)),
            (1, None | Some(0)) => Some(Self::Connect(address)),
            (2, Some(error)) => Some(Self::Error(address, error)),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn address(text: &str) -> SocketAddress {
        SocketAddress::parse(text).expect("valid")
    }

    fn pex(text: &str, flags: u8) -> Pex {
        Pex { socket_address: address(text), flags }
    }

    #[test]
    fn handshakes_round_trip() {
        let full = Handshake {
            ids: MessageIds { pex: 1, holepunch: 2, metadata: 3 },
            client: Some("Transmission 4".to_owned()),
            prefers_encryption: Some(true),
            port: Some(51413),
            ipv4: Some(Ipv4Addr::new(1, 2, 3, 4)),
            ipv6: Some("2001:db8::1".parse().expect("valid")),
            your_ip: Some(IpAddr::from([5, 6, 7, 8])),
            request_limit: Some(2000),
            is_upload_only: Some(false),
            metadata_size: Some(12345),
        };
        assert_eq!(Handshake::parse(&full.encode()), Some(full));
        let v6 = Handshake { your_ip: Some("::1".parse().expect("valid")), ..Handshake::default() };
        assert_eq!(Handshake::parse(&v6.encode()), Some(v6));
        assert_eq!(Handshake::parse(b"de"), Some(Handshake::default()));
        assert_eq!(Handshake::parse(b"le"), None);
    }

    #[test]
    fn the_handshake_has_the_usual_form() {
        let handshake = Handshake {
            ids: MessageIds { pex: 1, holepunch: 0, metadata: 3 },
            port: Some(6881),
            prefers_encryption: Some(false),
            ..Handshake::default()
        };
        let expected = b"d1:ei0e1:md11:ut_metadatai3e6:ut_pexi1ee1:pi6881ee";
        assert_eq!(handshake.encode(), expected);
    }

    #[test]
    fn unusable_values_are_dropped() {
        let payload = b"d1:md6:ut_pexi999ee1:pi70000e4:reqqi-1e6:yourip3:abce";
        assert_eq!(Handshake::parse(payload), Some(Handshake::default()));
    }

    #[test]
    fn peers_are_exchanged() {
        let message = PeerExchange {
            added: vec![pex("1.2.3.4:5", 1), pex("[2001:db8::1]:6", 18)],
            dropped: vec![pex("9.9.9.9:9", 0)],
        };
        let bytes = message.encode();
        assert!(bytes.windows(9).any(|window| window == b"7:dropped"));
        let parsed = PeerExchange::parse(&bytes).expect("valid");
        assert_eq!(parsed.added, message.added);
        assert_eq!(parsed.added.iter().map(|peer| peer.flags).collect::<Vec<_>>(), [1, 18]);

        let many = PeerExchange { added: vec![pex("1.2.3.4:5", 0); 80], ..Default::default() };
        let parsed = PeerExchange::parse(&many.encode()).expect("valid");
        assert_eq!(parsed.added.len(), MAX_PEX_PEERS);
    }

    #[test]
    fn metadata_messages_round_trip() {
        for message in [
            MetadataMessage::Request { piece: 3 },
            MetadataMessage::Data { piece: 0, total_size: 5, data: b"de123" },
            MetadataMessage::Reject { piece: 7 },
        ] {
            assert_eq!(MetadataMessage::parse(&message.encode()), Some(message));
        }
        assert_eq!(MetadataMessage::parse(b"d8:msg_typei9e5:piecei0ee"), None);
        assert_eq!(MetadataMessage::parse(b"d8:msg_typei0ee"), None);
    }

    #[test]
    fn holepunch_messages_round_trip() {
        for address in [address("1.2.3.4:5"), address("[2001:db8::1]:6")] {
            for message in [
                HolepunchMessage::Rendezvous(address),
                HolepunchMessage::Connect(address),
                HolepunchMessage::Error(address, HolepunchError::NoSelf as u32),
            ] {
                let bytes = message.encode();
                assert_eq!(HolepunchMessage::parse(&bytes), Some(message));
                let short = &bytes[..bytes.len() - 4];
                let is_error = matches!(message, HolepunchMessage::Error(..));
                assert_eq!(HolepunchMessage::parse(short), (!is_error).then_some(message));
                assert_eq!(HolepunchMessage::parse(&bytes[..bytes.len() - 1]), None);
            }
        }
        let connect = [1, 0, 1, 2, 3, 4, 0, 5, 0, 0, 0, 0];
        assert_eq!(HolepunchMessage::Connect(address("1.2.3.4:5")).encode(), connect);
        for (index, value) in [(0, 3), (1, 2), (11, 1)] {
            let mut bad = connect;
            bad[index] = value;
            assert_eq!(HolepunchMessage::parse(&bad), None);
        }
    }
}
