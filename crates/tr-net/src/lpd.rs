//! Local peer discovery (BEP 14): finds peers on the same network with multicast.

use std::fmt::Write;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::{Duration, Instant};

use socket2::{Protocol, SockRef, Socket, Type};
use tokio::net::UdpSocket;
use tr_base::net::{AddressFamily, SocketAddress};
use tr_base::num::parse_int_prefix;
use tr_base::types::Sha1Digest;
use tr_crypto::{encoding, random};

const PORT: u16 = 6771;
const GROUP_V4: Ipv4Addr = Ipv4Addr::new(239, 192, 152, 143);
const GROUP_V6: Ipv6Addr = Ipv6Addr::new(0xff15, 0, 0, 0, 0, 0, 0xefc0, 0x988f);
/// Messages stay within the local network.
const HOPS: u32 = 1;

const MAX_MESSAGE_LEN: usize = 1400;
const COOKIE_LEN: usize = 12;

/// How often [`Lpd::announce`] should be called.
pub const ANNOUNCE_INTERVAL: Duration = Duration::from_secs(60);
/// How long before the same torrent is announced again.
pub const TORRENT_INTERVAL: Duration = Duration::from_secs(240);

const FLOOD_INTERVAL: Duration = Duration::from_secs(5);
const MAX_MESSAGES_PER_INTERVAL: usize = 50;

const REQUEST: &str = "BT-SEARCH * HTTP/";
const FAMILIES: [AddressFamily; 2] = [AddressFamily::V4, AddressFamily::V6];

#[derive(Clone, Debug, PartialEq, Eq)]
struct Message {
    port: u16,
    info_hashes: Vec<Sha1Digest>,
    /// Lets a program recognise its own messages.
    cookie: String,
}

fn group(family: AddressFamily) -> SocketAddr {
    match family {
        AddressFamily::V4 => (GROUP_V4, PORT).into(),
        AddressFamily::V6 => (GROUP_V6, PORT).into(),
    }
}

impl Message {
    fn encode(&self, family: AddressFamily) -> String {
        let mut text =
            format!("{REQUEST}1.1\r\nHost: {}\r\nPort: {}\r\n", group(family), self.port);
        for info_hash in &self.info_hashes {
            let hash = encoding::to_hex(info_hash).to_ascii_uppercase();
            // Writing to a string cannot fail.
            let _ = write!(text, "Infohash: {hash}\r\n");
        }
        let _ = write!(text, "cookie: {}\r\n\r\n\r\n", self.cookie);
        text
    }

    fn parse(data: &[u8]) -> Option<Self> {
        let text = String::from_utf8_lossy(data);
        let (_, rest) = text.split_once(REQUEST)?;
        let (major, rest) = parse_int_prefix::<u32>(rest)?;
        let (minor, rest) = parse_int_prefix::<u32>(rest.strip_prefix('.')?)?;
        if major != 1 || minor < 1 || !rest.starts_with("\r\n") {
            return None;
        }
        let mut message = Self { port: 0, info_hashes: Vec::new(), cookie: String::new() };
        for line in rest.split("\r\n") {
            let Some((name, value)) = line.split_once(": ") else {
                continue;
            };
            if name.eq_ignore_ascii_case("port") {
                message.port = value.trim().parse().ok()?;
            } else if name.eq_ignore_ascii_case("cookie") {
                message.cookie = value.to_owned();
            } else if name.eq_ignore_ascii_case("infohash") {
                message.info_hashes.extend(encoding::from_hex::<20>(value.trim()));
            }
        }
        Some(message)
    }
}

/// A torrent that is running and may be announced.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Torrent {
    pub info_hash: Sha1Digest,
    pub is_seeding: bool,
    /// When it was announced last.
    pub announced_at: Option<Instant>,
}

/// A peer that has some torrents.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Found {
    pub peer: SocketAddress,
    pub info_hashes: Vec<Sha1Digest>,
}

pub struct Lpd {
    /// For IPv4 and IPv6.
    sockets: [Option<UdpSocket>; 2],
    cookie: String,
    interval_started_at: Instant,
    messages_in_interval: usize,
}

impl Lpd {
    /// Joins the multicast groups. Returns `None` if that works for neither family.
    #[must_use]
    pub fn new(bind_to: [IpAddr; 2]) -> Option<Self> {
        const CHARACTERS: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";
        let sockets = FAMILIES.map(|family| {
            open(family, bind_to[family as usize])
                .inspect_err(|error| log::warn!("Couldn't initialize {family} LPD: {error}"))
                .ok()
        });
        sockets.iter().any(Option::is_some).then(|| Self {
            sockets,
            cookie: (0..COOKIE_LEN)
                .map(|_| char::from(CHARACTERS[random::below(CHARACTERS.len())]))
                .collect(),
            interval_started_at: Instant::now(),
            messages_in_interval: 0,
        })
    }

    /// Announces the torrents that are due, as far as they fit in one message.
    ///
    /// Returns those that were announced.
    pub fn announce(&self, port: u16, torrents: &[Torrent], now: Instant) -> Vec<Sha1Digest> {
        let mut message =
            Message { port, info_hashes: choose(torrents, now), cookie: self.cookie.clone() };
        if message.info_hashes.is_empty() {
            return Vec::new();
        }
        let len = |message: &Message| message.encode(AddressFamily::V6).len();
        let full = len(&message);
        let per_torrent = "Infohash: \r\n".len() + 40;
        let excess = full.saturating_sub(MAX_MESSAGE_LEN).div_ceil(per_torrent);
        message.info_hashes.truncate(message.info_hashes.len().saturating_sub(excess));

        let mut was_sent = false;
        for family in FAMILIES {
            if let Some(socket) = &self.sockets[family as usize] {
                let text = message.encode(family);
                match SockRef::from(socket).send_to(text.as_bytes(), &group(family).into()) {
                    Ok(_) => was_sent = true,
                    Err(error) => log::debug!("Couldn't announce over {family}: {error}"),
                }
            }
        }
        if was_sent { message.info_hashes } else { Vec::new() }
    }

    /// Waits for the announcement of another peer.
    pub async fn receive(&mut self) -> Found {
        loop {
            let mut v4_buffer = [0; MAX_MESSAGE_LEN];
            let mut v6_buffer = [0; MAX_MESSAGE_LEN];
            let [v4, v6] = &self.sockets;
            let (data, from) = tokio::select! {
                (len, from) = receive_from(v4.as_ref(), &mut v4_buffer) => {
                    (&v4_buffer[..len], from)
                }
                (len, from) = receive_from(v6.as_ref(), &mut v6_buffer) => {
                    (&v6_buffer[..len], from)
                }
            };
            if let Some(found) = self.handle(data, from, Instant::now()) {
                return found;
            }
        }
    }

    fn handle(&mut self, data: &[u8], from: SocketAddr, now: Instant) -> Option<Found> {
        if now.saturating_duration_since(self.interval_started_at) >= FLOOD_INTERVAL {
            self.interval_started_at = now;
            self.messages_in_interval = 0;
        }
        self.messages_in_interval += 1;
        if self.messages_in_interval > MAX_MESSAGES_PER_INTERVAL {
            return None;
        }
        let message = Message::parse(data)?;
        (message.cookie != self.cookie && !message.info_hashes.is_empty()).then(|| Found {
            peer: SocketAddress::new(from.ip(), message.port),
            info_hashes: message.info_hashes,
        })
    }
}

async fn receive_from(socket: Option<&UdpSocket>, buffer: &mut [u8]) -> (usize, SocketAddr) {
    let Some(socket) = socket else {
        return std::future::pending().await;
    };
    loop {
        match socket.recv_from(buffer).await {
            Ok(received) => return received,
            Err(error) => log::trace!("Couldn't receive: {error}"),
        }
    }
}

/// The torrents that are due: downloads first, then those that waited longest.
fn choose(torrents: &[Torrent], now: Instant) -> Vec<Sha1Digest> {
    let mut due: Vec<_> = torrents
        .iter()
        .filter(|torrent| torrent.announced_at.is_none_or(|at| now >= at + TORRENT_INTERVAL))
        .collect();
    due.sort_by_key(|torrent| (torrent.is_seeding, torrent.announced_at));
    due.into_iter().map(|torrent| torrent.info_hash).collect()
}

fn open(family: AddressFamily, bind_to: IpAddr) -> io::Result<UdpSocket> {
    let socket = Socket::new(crate::sockets::domain(family), Type::DGRAM, Some(Protocol::UDP))?;
    socket.set_nonblocking(true)?;
    // Other programs on this computer listen on the same port.
    socket.set_reuse_address(true)?;
    #[cfg(unix)]
    socket.set_reuse_port(true)?;
    match (family, bind_to) {
        (AddressFamily::V4, IpAddr::V4(interface)) => {
            socket.bind(&SocketAddr::new(family.any(), PORT).into())?;
            socket.join_multicast_v4(&GROUP_V4, &interface)?;
            socket.set_multicast_ttl_v4(HOPS)?;
            socket.set_multicast_if_v4(&interface)?;
            // Peers on the same computer should hear us too.
            socket.set_multicast_loop_v4(true)?;
        }
        (AddressFamily::V6, IpAddr::V6(address)) => {
            let interface = interface_index(address);
            socket.set_only_v6(true)?;
            socket.bind(&SocketAddr::new(family.any(), PORT).into())?;
            socket.join_multicast_v6(&GROUP_V6, interface)?;
            socket.set_multicast_hops_v6(HOPS)?;
            socket.set_multicast_if_v6(interface)?;
            socket.set_multicast_loop_v6(true)?;
        }
        _ => return Err(io::ErrorKind::InvalidInput.into()),
    }
    UdpSocket::from_std(socket.into())
}

/// The network interface with an address. Zero lets the system choose.
fn interface_index(address: Ipv6Addr) -> u32 {
    if address.is_unspecified() {
        return 0;
    }
    netdev::get_interfaces()
        .into_iter()
        .find(|interface| interface.ipv6.iter().any(|network| network.addr() == address))
        .map_or(0, |interface| interface.index)
}

#[cfg(test)]
mod tests {
    use super::*;

    const HASH: Sha1Digest = [0xab; 20];
    const HASH_TEXT: &str = "ABABABABABABABABABABABABABABABABABABABAB";

    fn lpd() -> Lpd {
        Lpd {
            sockets: [None, None],
            cookie: "mine".to_owned(),
            interval_started_at: Instant::now(),
            messages_in_interval: 0,
        }
    }

    #[test]
    fn messages_follow_the_specification() {
        let message = Message { port: 51413, info_hashes: vec![HASH], cookie: "abc".to_owned() };
        assert_eq!(
            message.encode(AddressFamily::V4),
            format!(
                "BT-SEARCH * HTTP/1.1\r\nHost: 239.192.152.143:6771\r\nPort: 51413\r\n\
                 Infohash: {HASH_TEXT}\r\ncookie: abc\r\n\r\n\r\n"
            )
        );
        let v6 = message.encode(AddressFamily::V6);
        assert!(v6.contains("Host: [ff15::efc0:988f]:6771\r\n"));
        assert_eq!(Message::parse(v6.as_bytes()), Some(message));
    }

    #[test]
    fn unusable_messages_are_ignored() {
        for text in [
            "",
            "GET / HTTP/1.1\r\n",
            "BT-SEARCH * HTTP/2.0\r\nPort: 1\r\n",
            "BT-SEARCH * HTTP/1.0\r\nPort: 1\r\n",
            "BT-SEARCH * HTTP/1.1\r\nPort: x\r\n",
            "BT-SEARCH * HTTP/1.1\r\nPort: 99999\r\n",
        ] {
            assert_eq!(Message::parse(text.as_bytes()), None, "{text}");
        }
    }

    #[test]
    fn our_own_messages_and_floods_are_ignored() {
        let mut lpd = lpd();
        let now = Instant::now();
        let from = SocketAddr::from(([192, 168, 1, 7], 6771));
        let text = |cookie: &str| {
            Message { port: 9, info_hashes: vec![HASH], cookie: cookie.to_owned() }
                .encode(AddressFamily::V4)
        };
        assert_eq!(lpd.handle(text("mine").as_bytes(), from, now), None);
        let found = Found {
            peer: SocketAddress::parse("192.168.1.7:9").expect("valid"),
            info_hashes: vec![HASH],
        };
        assert_eq!(lpd.handle(text("other").as_bytes(), from, now), Some(found));
        let count = (0..100).filter_map(|_| lpd.handle(text("x").as_bytes(), from, now)).count();
        assert_eq!(count, 48);
        assert!(lpd.handle(text("x").as_bytes(), from, now + FLOOD_INTERVAL).is_some());
    }

    #[test]
    fn downloads_are_announced_first_and_not_too_often() {
        let now = Instant::now() + Duration::from_secs(1000);
        let torrent = |n, is_seeding, seconds_ago: Option<u64>| Torrent {
            info_hash: [n; 20],
            is_seeding,
            announced_at: seconds_ago.map(|seconds| now - Duration::from_secs(seconds)),
        };
        let torrents = [
            torrent(1, true, None),
            torrent(2, false, Some(300)),
            torrent(3, false, Some(100)),
            torrent(4, false, Some(400)),
        ];
        assert_eq!(choose(&torrents, now), [[4; 20], [2; 20], [1; 20]]);
    }

    #[tokio::test]
    async fn programs_on_one_computer_find_each_other() {
        let any = FAMILIES.map(AddressFamily::any);
        // Some build machines have no network.
        let (Some(sender), Some(mut receiver)) = (Lpd::new(any), Lpd::new(any)) else {
            return;
        };
        let torrents: Vec<_> = (0..100)
            .map(|n| Torrent { info_hash: [n; 20], is_seeding: true, announced_at: None })
            .collect();
        let announced = sender.announce(51413, &torrents, Instant::now());
        if announced.is_empty() {
            return;
        }
        assert!((20..30).contains(&announced.len()), "{}", announced.len());
        let wait = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let found = receiver.receive().await;
                if found.info_hashes == announced {
                    return found;
                }
            }
        });
        if let Ok(found) = wait.await {
            assert_eq!(found.peer.port, 51413);
        }
    }
}
