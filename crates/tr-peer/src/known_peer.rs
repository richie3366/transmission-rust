//! What we remember about a peer, whether we are connected or not.

use std::cmp::{Ordering, Reverse, max, min};
use std::net::IpAddr;

use tr_base::net::{AddressExt, SocketAddress};
use tr_base::types::{PeerFrom, Timestamp};
use tr_crypto::hash::crc32c;

/// Flags in peer exchange messages.
pub mod flags {
    pub const PREFERS_ENCRYPTION: u8 = 1;
    pub const UPLOAD_ONLY: u8 = 2;
    pub const UTP: u8 = 4;
    pub const HOLEPUNCH: u8 = 8;
    pub const CONNECTABLE: u8 = 16;
}

/// Seconds before the first attempt to connect again.
const MIN_RECONNECT_INTERVAL: Timestamp = 5;
/// A peer that was gone for this long is the first to be forgotten.
const INACTIVE_AFTER: Timestamp = 60 * 60;
const MAX_HOLEPUNCH_ATTEMPTS: u8 = 2;

/// How a connection ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum End {
    /// We closed it because of the peer.
    Dropped,
    /// It ended for another reason, such as a stopped torrent.
    Other,
}

/// Times are zero if something never happened.
#[derive(Clone, Debug)]
pub struct KnownPeer {
    /// Where the peer accepts connections. The port is zero if we do not know it.
    address: SocketAddress,
    /// Our own address, as far as it is known, and port.
    own_address: Option<SocketAddress>,
    canonical_priority: u32,
    from_first: PeerFrom,
    from_best: PeerFrom,

    attempted_at: Timestamp,
    /// When a connection began or ended.
    changed_at: Timestamp,
    piece_data_at: Timestamp,
    /// Connections in a row that brought nothing.
    fruitless: u8,
    holepunch_attempts: u8,

    is_connected: bool,
    pub is_connecting: bool,
    pub is_banned: bool,
    pub is_blocked: bool,
    pub is_seed: bool,
    is_upload_only: bool,
    /// `None` means that we do not know.
    pub is_connectable: Option<bool>,
    pub supports_utp: Option<bool>,
    pub prefers_encryption: Option<bool>,
    pub supports_holepunch: Option<bool>,
}

/// Which of two peers to prefer. Both sides get the same result
/// ([BEP 40](https://www.bittorrent.org/beps/bep_0040.html)), which leads to good networks.
fn canonical_priority(ours: SocketAddress, theirs: SocketAddress) -> u32 {
    if ours.address == theirs.address {
        let ports = [min(ours.port, theirs.port), max(ours.port, theirs.port)];
        return crc32c(ports.map(u16::to_be_bytes).as_flattened());
    }
    let mut first = min(ours.address, theirs.address).compact();
    let mut second = max(ours.address, theirs.address).compact();
    // The closer both addresses are, the more of them counts.
    let network_len = if ours.address.is_ipv4() { 2 } else { 6 };
    let equal_len = first.iter().zip(&second).take_while(|(a, b)| a == b).count();
    let exact_len = if equal_len >= network_len { equal_len + 1 } else { network_len };
    for byte in first.iter_mut().skip(exact_len).chain(second.iter_mut().skip(exact_len)) {
        *byte &= 0x55;
    }
    crc32c(&[first, second].concat())
}

impl KnownPeer {
    #[must_use]
    pub fn new(address: SocketAddress, from: PeerFrom, own_address: Option<SocketAddress>) -> Self {
        let mut peer = Self {
            address,
            own_address: None,
            canonical_priority: 0,
            from_first: from,
            from_best: from,
            attempted_at: 0,
            changed_at: 0,
            piece_data_at: 0,
            fruitless: 0,
            holepunch_attempts: 0,
            is_connected: false,
            is_connecting: false,
            is_banned: false,
            is_blocked: false,
            is_seed: false,
            is_upload_only: false,
            is_connectable: None,
            supports_utp: None,
            prefers_encryption: None,
            supports_holepunch: None,
        };
        peer.set_own_address(own_address);
        peer
    }

    #[must_use]
    pub fn address(&self) -> SocketAddress {
        self.address
    }

    pub fn set_port(&mut self, port: u16) {
        if port != 0 {
            self.address.port = port;
            self.update_priority();
        }
    }

    /// Takes our own address, as we or the peer see it.
    pub fn set_own_address(&mut self, own_address: Option<SocketAddress>) {
        let is_same_family = |own: &SocketAddress| own.family() == self.address.family();
        if let Some(own) = own_address.filter(is_same_family) {
            self.own_address = Some(own);
            self.update_priority();
        }
    }

    fn update_priority(&mut self) {
        if let Some(own) = self.own_address.filter(|_| self.address.port != 0) {
            self.canonical_priority = canonical_priority(own, self.address);
        }
    }

    /// Where we heard of the peer first.
    #[must_use]
    pub fn from_first(&self) -> PeerFrom {
        self.from_first
    }

    /// The most reliable source that named the peer.
    #[must_use]
    pub fn from_best(&self) -> PeerFrom {
        self.from_best
    }

    pub fn found_by(&mut self, from: PeerFrom) {
        self.from_best = min(self.from_best, from);
    }

    // --- Properties

    pub fn set_upload_only(&mut self, is_upload_only: bool) {
        self.is_upload_only = is_upload_only;
    }

    /// Seeds and partial seeds do not download.
    #[must_use]
    pub fn is_upload_only(&self) -> bool {
        self.is_upload_only || self.is_seed
    }

    /// Learns from flags. A missing flag proves nothing.
    pub fn add_flags(&mut self, bits: u8) {
        let known = |flag: u8, old: Option<bool>| if bits & flag != 0 { Some(true) } else { old };
        self.is_connectable = known(flags::CONNECTABLE, self.is_connectable);
        self.supports_utp = known(flags::UTP, self.supports_utp);
        self.prefers_encryption = known(flags::PREFERS_ENCRYPTION, self.prefers_encryption);
        self.supports_holepunch = known(flags::HOLEPUNCH, self.supports_holepunch);
        self.is_upload_only |= bits & flags::UPLOAD_ONLY != 0;
    }

    #[must_use]
    pub fn flags(&self) -> u8 {
        [
            (flags::CONNECTABLE, self.is_connectable == Some(true)),
            (flags::UTP, self.supports_utp == Some(true)),
            (flags::PREFERS_ENCRYPTION, self.prefers_encryption == Some(true)),
            (flags::HOLEPUNCH, self.supports_holepunch == Some(true)),
            (flags::UPLOAD_ONLY, self.is_upload_only()),
        ]
        .into_iter()
        .filter(|(_, is_set)| *is_set)
        .fold(0, |bits, (flag, _)| bits | flag)
    }

    // --- Connections

    #[must_use]
    pub fn is_connected(&self) -> bool {
        self.is_connected
    }

    #[must_use]
    pub fn is_in_use(&self) -> bool {
        self.is_connected || self.is_connecting
    }

    pub fn on_connected(&mut self, now: Timestamp) {
        self.is_connected = true;
        self.changed_at = now;
        self.piece_data_at = 0;
        self.holepunch_attempts = 0;
    }

    pub fn on_disconnected(&mut self, end: End, now: Timestamp) {
        if !self.is_connected {
            return;
        }
        self.is_connected = false;
        self.changed_at = now;
        if self.piece_data_at != 0 {
            self.fruitless = 0;
        } else if end == End::Dropped {
            self.on_fruitless();
        }
    }

    pub fn on_attempt(&mut self, now: Timestamp) {
        self.attempted_at = now;
    }

    pub fn on_fruitless(&mut self) {
        self.fruitless = self.fruitless.saturating_add(1);
    }

    pub fn on_piece_data(&mut self, now: Timestamp) {
        self.piece_data_at = now;
    }

    #[must_use]
    pub fn piece_data_at(&self) -> Timestamp {
        self.piece_data_at
    }

    #[must_use]
    pub fn attempted_at(&self) -> Timestamp {
        self.attempted_at
    }

    #[must_use]
    pub fn is_fruitless(&self) -> bool {
        self.fruitless > 0
    }

    /// Seconds since a connected peer sent or got any part of the torrent.
    #[must_use]
    pub fn idle_seconds(&self, now: Timestamp) -> Option<Timestamp> {
        self.is_connected.then(|| now - max(self.piece_data_at, self.changed_at))
    }

    /// Whether the peer can be forgotten.
    #[must_use]
    pub fn is_inactive(&self, now: Timestamp) -> bool {
        !self.is_in_use() && self.changed_at > 0 && now - self.changed_at >= INACTIVE_AFTER
    }

    /// Whether enough time has passed for another attempt.
    #[must_use]
    pub fn can_reconnect(&self, now: Timestamp) -> bool {
        now - max(self.attempted_at, self.changed_at) >= self.reconnect_interval(now)
    }

    fn reconnect_interval(&self, now: Timestamp) -> Timestamp {
        if self.is_holepunch_attempt() {
            return 0;
        }
        let is_unreachable = self.is_connectable == Some(false);
        // Network trouble should not cost us a good peer.
        if !is_unreachable && now - self.piece_data_at <= MIN_RECONNECT_INTERVAL * 2 {
            return MIN_RECONNECT_INTERVAL;
        }
        match self.fruitless.saturating_add(if is_unreachable { 2 } else { 0 }) {
            0 => 0,
            1 => 10,
            2 => 2 * 60,
            3 => 15 * 60,
            4 => 30 * 60,
            5 => 60 * 60,
            _ => 120 * 60,
        }
    }

    // --- Hole punching. The router only keeps the hole open for a moment, so attempts are quick.

    #[must_use]
    pub fn is_holepunch_attempt(&self) -> bool {
        self.holepunch_attempts > 0
    }

    #[must_use]
    pub fn can_retry_holepunch(&self) -> bool {
        self.holepunch_attempts < MAX_HOLEPUNCH_ATTEMPTS
    }

    pub fn on_holepunch_attempt(&mut self) {
        self.holepunch_attempts = self.holepunch_attempts.saturating_add(1);
    }

    pub fn reset_holepunch_attempts(&mut self) {
        self.holepunch_attempts = 0;
    }

    // --- Comparing

    /// The more useful peer comes first.
    #[must_use]
    pub fn compare_usefulness(&self, other: &Self) -> Ordering {
        let key = |peer: &Self| {
            (
                Reverse(peer.piece_data_at),
                Reverse(peer.canonical_priority),
                peer.from_best,
                peer.fruitless,
            )
        };
        key(self).cmp(&key(other))
    }

    /// The peer that sent or got data most recently comes first.
    #[must_use]
    pub fn compare_activity(&self, other: &Self) -> Ordering {
        other.piece_data_at.cmp(&self.piece_data_at)
    }

    /// Adds what another record knows, after both turned out to describe the same peer.
    pub fn merge(&mut self, other: &Self) {
        self.attempted_at = max(self.attempted_at, other.attempted_at);
        self.changed_at = max(self.changed_at, other.changed_at);
        self.piece_data_at = max(self.piece_data_at, other.piece_data_at);

        // Being connected speaks against a record that says that this is impossible.
        self.is_connectable = match (self.is_connectable, other.is_connectable) {
            (Some(a), Some(b)) => (a == b).then_some(a),
            (Some(true), None) | (None, Some(true)) => Some(true),
            (Some(false), None) => (!other.is_connected).then_some(false),
            (None, Some(false)) => (!self.is_connected).then_some(false),
            (None, None) => None,
        };
        self.supports_utp = self.supports_utp.or(other.supports_utp);
        self.prefers_encryption = self.prefers_encryption.or(other.prefers_encryption);
        self.supports_holepunch = self.supports_holepunch.or(other.supports_holepunch);
        self.found_by(other.from_best);
        self.is_banned |= other.is_banned;
        self.is_blocked |= other.is_blocked;
        if other.is_connected {
            self.is_upload_only = other.is_upload_only();
        }
        if other.is_connecting && !self.is_connecting {
            self.is_connecting = true;
            self.holepunch_attempts = max(self.holepunch_attempts, other.holepunch_attempts);
        }
    }

    /// Whether an address belongs to this peer.
    #[must_use]
    pub fn is_at(&self, ip: IpAddr) -> bool {
        self.address.address == ip
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: Timestamp = 1_000_000;

    fn address(text: &str) -> SocketAddress {
        SocketAddress::parse(text).expect("valid")
    }

    fn peer() -> KnownPeer {
        KnownPeer::new(address("1.2.3.4:5"), PeerFrom::Pex, None)
    }

    /// The expected values come from the C++ version, which matches libtorrent.
    #[test]
    fn canonical_priorities() {
        for (ours, theirs, expected) in [
            ("123.213.32.10:51413", "98.76.54.32:6881", 0xEC2D_7224),
            ("123.213.32.10:51413", "123.213.33.234:6881", 0xF618_50A9),
            ("123.213.32.10:51413", "123.213.32.234:6881", 0x9956_8189),
            ("123.213.32.10:51413", "123.213.32.10:6881", 0x9F85_2E9F),
            (
                "[2a03:2880:f277:1cd:face:b00c:0:167]:51413",
                "[2a03:2880:f177:185:face:b00c:0:25de]:6881",
                0xE4D0_F2E2,
            ),
            (
                "[2a03:2880:f177:f1cd:face:b00c:0:167]:51413",
                "[2a03:2880:f177:f285:face:b00c:0:25de]:6881",
                0xCD99_3D35,
            ),
            (
                "[2a03:2880:f177:1cd:face:b00c:0:167]:51413",
                "[2a03:2880:f177:185:face:b00c:0:25de]:6881",
                0xF47E_9889,
            ),
            (
                "[2a03:2880:f177:1cd:face:b00c:0:167]:51413",
                "[2a03:2880:f177:1cd:fbce:b00c:0:25de]:6881",
                0x2BC3_5C30,
            ),
            (
                "[2a03:2880:f177:1cd:face:b50c:0:167]:51413",
                "[2a03:2880:f177:1cd:face:b00d:0:25de]:6881",
                0xA0F9_6012,
            ),
            (
                "[2a03:2880:f177:1cd:face:b00c:0:167]:51413",
                "[2a03:2880:f177:1cd:face:b00c:0:16de]:6881",
                0x74CF_65F6,
            ),
            (
                "[2a03:2880:f177:1cd:face:b00c:0:167]:6882",
                "[2a03:2880:f177:1cd:face:b00c:0:167]:6881",
                0x67F8_FE57,
            ),
        ] {
            assert_eq!(canonical_priority(address(ours), address(theirs)), expected, "{theirs}");
        }
    }

    #[test]
    fn merging_decides_whether_a_peer_is_connectable() {
        const T: Option<bool> = Some(true);
        const F: Option<bool> = Some(false);
        for (own, own_connected, other, other_connected, expected) in [
            (T, true, T, true, T),
            (T, true, F, false, None),
            (T, true, None, true, T),
            (T, false, F, false, None),
            (T, false, None, false, T),
            (F, false, T, true, None),
            (F, false, T, false, None),
            (F, false, F, false, F),
            (F, false, None, true, None),
            (F, false, None, false, F),
            (None, true, T, false, T),
            (None, true, F, false, None),
            (None, true, None, true, None),
            (None, false, T, true, T),
            (None, false, F, false, F),
            (None, false, None, false, None),
        ] {
            let make = |connectable, connected| {
                let mut peer = peer();
                peer.is_connectable = connectable;
                peer.is_connected = connected;
                peer
            };
            let mut merged = make(own, own_connected);
            merged.merge(&make(other, other_connected));
            assert_eq!(merged.is_connectable, expected, "{own:?} {other:?}");
        }
    }

    #[test]
    fn failures_make_us_wait_longer() {
        let mut peer = peer();
        assert!(peer.can_reconnect(NOW));
        let waits = |peer: &KnownPeer| {
            (0..).find(|seconds| peer.can_reconnect(NOW + seconds)).expect("some day")
        };
        let mut expected = [0, 10, 120, 900, 1800, 3600, 7200, 7200].into_iter();
        peer.on_attempt(NOW);
        assert_eq!(Some(waits(&peer)), expected.next());
        for wait in expected {
            peer.on_fruitless();
            assert_eq!(waits(&peer), wait);
        }

        let mut unreachable = self::peer();
        unreachable.on_attempt(NOW);
        unreachable.is_connectable = Some(false);
        assert_eq!(waits(&unreachable), 120);

        // A useful peer gets another chance soon.
        peer.on_connected(NOW - 100);
        peer.on_piece_data(NOW);
        peer.on_disconnected(End::Dropped, NOW);
        assert!(!peer.is_fruitless());
        assert_eq!(waits(&peer), MIN_RECONNECT_INTERVAL);
    }

    #[test]
    fn only_dropped_connections_count_as_fruitless() {
        for (end, expected) in [(End::Dropped, true), (End::Other, false)] {
            let mut peer = peer();
            peer.on_connected(NOW);
            assert_eq!(peer.idle_seconds(NOW + 7), Some(7));
            peer.on_disconnected(end, NOW);
            assert_eq!(peer.is_fruitless(), expected);
            assert_eq!(peer.idle_seconds(NOW), None);
            assert!(!peer.is_inactive(NOW + 3599));
            assert!(peer.is_inactive(NOW + 3600));
        }
    }

    #[test]
    fn flags_add_up() {
        let mut peer = peer();
        assert_eq!(peer.flags(), 0);
        peer.add_flags(flags::UTP | flags::CONNECTABLE);
        peer.add_flags(flags::PREFERS_ENCRYPTION);
        assert_eq!(peer.flags(), 1 | 4 | 16);
        peer.supports_utp = Some(false);
        peer.is_seed = true;
        assert_eq!(peer.flags(), 1 | 2 | 16);
    }

    #[test]
    fn holepunch_attempts_are_limited() {
        let mut peer = peer();
        assert!(!peer.is_holepunch_attempt());
        peer.on_holepunch_attempt();
        assert!(peer.is_holepunch_attempt() && peer.can_retry_holepunch());
        peer.on_holepunch_attempt();
        assert!(!peer.can_retry_holepunch());
        peer.reset_holepunch_attempts();
        assert!(!peer.is_holepunch_attempt());
    }

    #[test]
    fn useful_peers_come_first() {
        let mut active = peer();
        active.on_piece_data(NOW);
        let mut trusted = peer();
        trusted.found_by(PeerFrom::Tracker);
        let mut peers = [peer(), trusted, active];
        peers.sort_by(KnownPeer::compare_usefulness);
        assert_eq!(peers[0].piece_data_at, NOW);
        assert_eq!(peers[1].from_best(), PeerFrom::Tracker);
        assert_eq!(peers[1].from_first(), PeerFrom::Pex);
    }
}
