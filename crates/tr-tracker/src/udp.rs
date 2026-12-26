//! Trackers that speak UDP ([BEP 15](https://www.bittorrent.org/beps/bep_0015.html)).
//!
//! [`UdpTrackers`] performs no I/O. After any call, take out what it wants with
//! [`UdpTrackers::next_output`].

use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, Ipv4Addr};

use tr_base::net::{AddressExt, AddressFamily, SocketAddress};
use tr_base::strings::to_utf8;
use tr_crypto::random;
use tr_metainfo::url::Url;

use crate::{
    ANNOUNCE_TIMEOUT, AnnounceRequest, AnnounceResponse, Attempts, Event, SCRAPE_TIMEOUT,
    ScrapeRequest, ScrapeResponse,
};

const PROTOCOL_ID: u64 = 0x0417_2710_1980;
const ACTION_CONNECT: u32 = 0;
const ACTION_ANNOUNCE: u32 = 1;
const ACTION_SCRAPE: u32 = 2;
const ACTION_ERROR: u32 = 3;

/// A tracker accepts a connection ID for two minutes, but we are supposed to use it for one.
const CONNECTION_LIFETIME: i64 = 45;
const CONNECT_TIMEOUT: i64 = 30;
const LOOKUP_LIFETIME: i64 = 3600;
const FAILED_LOOKUP_LIFETIME: i64 = 60;

const FAMILIES: [AddressFamily; 2] = [AddressFamily::V4, AddressFamily::V6];

/// Links a response to its request. The caller chooses it.
pub type Ticket = u64;

/// A host name to look up. The answer goes to [`UdpTrackers::resolve`].
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Lookup {
    pub host: String,
    pub port: u16,
    pub family: AddressFamily,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Output {
    Lookup(Lookup),
    Datagram {
        to: SocketAddress,
        data: Vec<u8>,
    },
    /// An announcement succeeds up to twice, once for each address family.
    Announced(Ticket, AnnounceResponse),
    Scraped(Ticket, ScrapeResponse),
}

enum Kind {
    Announce(AddressFamily),
    /// Statistics are the same for both families, so any will do.
    Scrape(ScrapeRequest),
}

struct Request {
    ticket: Ticket,
    kind: Kind,
    transaction: u32,
    /// Everything after the connection ID.
    payload: Vec<u8>,
    is_sent: bool,
    expires_at: i64,
}

impl Request {
    fn can_use(&self, family: AddressFamily) -> bool {
        match self.kind {
            Kind::Announce(own) => own == family,
            Kind::Scrape(_) => true,
        }
    }
}

#[derive(Clone, Copy)]
enum Connection {
    None,
    Requested { transaction: u32, at: i64 },
    Open { id: u64, expires_at: i64 },
}

/// How to reach a tracker over one address family.
struct Route {
    address: Option<SocketAddress>,
    is_looking_up: bool,
    lookup_expires_at: i64,
    connection: Connection,
}

struct Tracker {
    host: String,
    port: u16,
    /// For IPv4 and IPv6.
    routes: [Route; 2],
    requests: Vec<Request>,
}

#[derive(Default)]
pub struct UdpTrackers {
    /// By host and port.
    trackers: HashMap<(String, u16), Tracker>,
    announcements: HashMap<Ticket, Attempts>,
    output: VecDeque<Output>,
}

fn new_transaction() -> u32 {
    u32::from_ne_bytes(random::bytes())
}

fn read_u32(data: &mut &[u8]) -> Option<u32> {
    let (value, rest) = data.split_first_chunk()?;
    *data = rest;
    Some(u32::from_be_bytes(*value))
}

fn announce_payload(
    request: &AnnounceRequest,
    announce_ip: Option<Ipv4Addr>,
    transaction: u32,
) -> Vec<u8> {
    let event: u32 = match request.event {
        Event::None => 0,
        Event::Completed => 1,
        Event::Started => 2,
        Event::Stopped => 3,
    };
    let mut out = Vec::with_capacity(90);
    out.extend(ACTION_ANNOUNCE.to_be_bytes());
    out.extend(transaction.to_be_bytes());
    out.extend(request.info_hash);
    out.extend(request.peer_id);
    out.extend(request.downloaded.to_be_bytes());
    out.extend(request.left.to_be_bytes());
    out.extend(request.uploaded.to_be_bytes());
    out.extend(event.to_be_bytes());
    // Zero stands for the address the packet comes from.
    out.extend(announce_ip.unwrap_or(Ipv4Addr::UNSPECIFIED).octets());
    out.extend(request.key.to_be_bytes());
    out.extend(request.wanted_peers.to_be_bytes());
    out.extend(request.port.to_be_bytes());
    out
}

fn scrape_payload(request: &ScrapeRequest, transaction: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + request.info_hashes.len() * 20);
    out.extend(ACTION_SCRAPE.to_be_bytes());
    out.extend(transaction.to_be_bytes());
    out.extend(request.info_hashes.iter().flatten());
    out
}

impl Tracker {
    fn new(host: String, port: u16) -> Self {
        let route = || Route {
            address: None,
            is_looking_up: false,
            lookup_expires_at: 0,
            connection: Connection::None,
        };
        Self { host, port, routes: [route(), route()], requests: Vec::new() }
    }

    fn open_connection(&self, family: AddressFamily, now: i64) -> Option<(SocketAddress, u64)> {
        let route = &self.routes[family as usize];
        match route.connection {
            Connection::Open { id, expires_at } if now < expires_at => Some((route.address?, id)),
            _ => None,
        }
    }

    /// Removes the requests that cannot be answered because a family does not work.
    fn take_unreachable(&mut self, family: AddressFamily) -> Vec<Request> {
        let other = match family {
            AddressFamily::V4 => AddressFamily::V6,
            AddressFamily::V6 => AddressFamily::V4,
        };
        let route = &self.routes[other as usize];
        let has_other = route.address.is_some() || route.is_looking_up;
        self.requests
            .extract_if(.., |request| match request.kind {
                Kind::Announce(own) => own == family,
                Kind::Scrape(_) => !has_other,
            })
            .collect()
    }
}

impl UdpTrackers {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether all requests are answered.
    #[must_use]
    pub fn is_idle(&self) -> bool {
        self.trackers.values().all(|tracker| tracker.requests.is_empty())
    }

    pub fn next_output(&mut self) -> Option<Output> {
        self.output.pop_front()
    }

    fn tracker(&mut self, url: &str) -> Option<&mut Tracker> {
        let url = Url::parse_tracker(url)?;
        let host = url.host_without_brackets().to_owned();
        let tracker = Tracker::new(host.clone(), url.port);
        Some(self.trackers.entry((host, url.port)).or_insert(tracker))
    }

    /// Announces a torrent over both address families.
    ///
    /// `announce_ip` replaces our own address in the tracker's list.
    pub fn announce(
        &mut self,
        ticket: Ticket,
        request: &AnnounceRequest,
        announce_ip: Option<IpAddr>,
        now: i64,
    ) {
        let announce_ip = match announce_ip {
            Some(IpAddr::V4(ip)) => Some(ip),
            _ => None,
        };
        let Some(tracker) = self.tracker(&request.announce_url) else {
            let response = AnnounceResponse::failed(false, false, "Invalid URL");
            self.output.push_back(Output::Announced(ticket, response));
            return;
        };
        tracker.requests.extend(FAMILIES.map(|family| {
            let transaction = new_transaction();
            Request {
                ticket,
                kind: Kind::Announce(family),
                transaction,
                payload: announce_payload(request, announce_ip, transaction),
                is_sent: false,
                expires_at: now + ANNOUNCE_TIMEOUT.as_secs().cast_signed(),
            }
        }));
        self.announcements.insert(ticket, Attempts::new(FAMILIES.len()));
        self.advance(now);
    }

    pub fn scrape(&mut self, ticket: Ticket, request: &ScrapeRequest, now: i64) {
        let Some(tracker) = self.tracker(&request.scrape_url) else {
            let mut response = ScrapeResponse::new(request);
            "Invalid URL".clone_into(&mut response.error);
            self.output.push_back(Output::Scraped(ticket, response));
            return;
        };
        let transaction = new_transaction();
        tracker.requests.push(Request {
            ticket,
            kind: Kind::Scrape(request.clone()),
            transaction,
            payload: scrape_payload(request, transaction),
            is_sent: false,
            expires_at: now + SCRAPE_TIMEOUT.as_secs().cast_signed(),
        });
        self.advance(now);
    }

    /// Takes the result of a [`Lookup`].
    pub fn resolve(&mut self, lookup: &Lookup, address: Option<IpAddr>, now: i64) {
        let Some(tracker) = self.trackers.get_mut(&(lookup.host.clone(), lookup.port)) else {
            return;
        };
        // Some systems return IPv4 addresses in the form of IPv6 ones.
        let address = address
            .filter(|ip| ip.family() == lookup.family && !ip.is_ipv6_ipv4_mapped())
            .map(|ip| SocketAddress::new(ip, lookup.port));
        let route = &mut tracker.routes[lookup.family as usize];
        if route.address != address {
            route.connection = Connection::None;
        }
        route.address = address;
        route.is_looking_up = false;
        route.lookup_expires_at =
            now + if address.is_some() { LOOKUP_LIFETIME } else { FAILED_LOOKUP_LIFETIME };
        if address.is_none() {
            let requests = tracker.take_unreachable(lookup.family);
            self.fail(requests, false, false, "");
        }
        self.advance(now);
    }

    /// Repeats what got no answer. Call this about twice a second.
    pub fn check_timeouts(&mut self, now: i64) {
        let mut expired = Vec::new();
        let mut unreachable = Vec::new();
        for tracker in self.trackers.values_mut() {
            for family in FAMILIES {
                let route = &mut tracker.routes[family as usize];
                if let Connection::Requested { at, .. } = route.connection
                    && at + CONNECT_TIMEOUT < now
                {
                    route.connection = Connection::None;
                    unreachable.push((family, tracker.take_unreachable(family)));
                }
            }
            expired.extend(tracker.requests.extract_if(.., |request| request.expires_at <= now));
        }
        for (family, requests) in unreachable {
            self.fail(requests, true, false, &format!("{family} connection failed"));
        }
        self.fail(expired, false, true, "");
        self.advance(now);
    }

    fn fail(&mut self, requests: Vec<Request>, did_connect: bool, did_time_out: bool, error: &str) {
        for request in requests {
            match request.kind {
                Kind::Announce(_) => {
                    let response = AnnounceResponse::failed(did_connect, did_time_out, error);
                    self.finish_announcement(request.ticket, response);
                }
                Kind::Scrape(scrape) => {
                    let response = ScrapeResponse {
                        did_connect,
                        did_time_out,
                        error: error.to_owned(),
                        ..ScrapeResponse::new(&scrape)
                    };
                    self.output.push_back(Output::Scraped(request.ticket, response));
                }
            }
        }
    }

    fn finish_announcement(&mut self, ticket: Ticket, response: AnnounceResponse) {
        let Some(attempts) = self.announcements.get_mut(&ticket) else {
            return;
        };
        if let Some(response) = attempts.finish(response) {
            self.output.push_back(Output::Announced(ticket, response));
        }
        if attempts.is_finished() {
            self.announcements.remove(&ticket);
        }
    }

    /// Does whatever the waiting requests need: look up the host, connect, or send.
    fn advance(&mut self, now: i64) {
        for tracker in self.trackers.values_mut() {
            for family in FAMILIES {
                let is_needed = tracker
                    .requests
                    .iter()
                    .any(|request| !request.is_sent && request.can_use(family));
                if !is_needed {
                    continue;
                }
                let is_open = tracker.open_connection(family, now).is_some();
                let route = &mut tracker.routes[family as usize];
                if !route.is_looking_up && route.lookup_expires_at <= now {
                    route.is_looking_up = true;
                    self.output.push_back(Output::Lookup(Lookup {
                        host: tracker.host.clone(),
                        port: tracker.port,
                        family,
                    }));
                }
                let is_requested = matches!(route.connection, Connection::Requested { .. });
                if let Some(to) = route.address
                    && !is_open
                    && !is_requested
                {
                    let transaction = new_transaction();
                    route.connection = Connection::Requested { transaction, at: now };
                    let mut data = Vec::with_capacity(16);
                    data.extend(PROTOCOL_ID.to_be_bytes());
                    data.extend(ACTION_CONNECT.to_be_bytes());
                    data.extend(transaction.to_be_bytes());
                    self.output.push_back(Output::Datagram { to, data });
                }
            }

            let open = FAMILIES.map(|family| tracker.open_connection(family, now));
            for request in tracker.requests.iter_mut().filter(|request| !request.is_sent) {
                let connection = FAMILIES
                    .into_iter()
                    .filter(|&family| request.can_use(family))
                    .find_map(|family| open[family as usize]);
                if let Some((to, id)) = connection {
                    let data = [&id.to_be_bytes()[..], &request.payload].concat();
                    self.output.push_back(Output::Datagram { to, data });
                    request.is_sent = true;
                }
            }
        }
    }

    /// Handles a datagram. Returns false if it does not answer any request.
    pub fn receive(&mut self, mut data: &[u8], from: SocketAddress, now: i64) -> bool {
        let len = data.len();
        let (Some(action), Some(transaction)) = (read_u32(&mut data), read_u32(&mut data)) else {
            return false;
        };
        let is_plausible = match action {
            ACTION_CONNECT => len == 16,
            ACTION_ANNOUNCE | ACTION_SCRAPE => len >= 20,
            ACTION_ERROR => true,
            _ => false,
        };
        if !is_plausible {
            return false;
        }

        let family = from.family();
        for tracker in self.trackers.values_mut() {
            let route = &mut tracker.routes[family as usize];
            if let Connection::Requested { transaction: expected, .. } = route.connection
                && expected == transaction
            {
                if let (ACTION_CONNECT, Some(id)) = (action, data.first_chunk()) {
                    let id = u64::from_be_bytes(*id);
                    let expires_at = now + CONNECTION_LIFETIME;
                    route.connection = Connection::Open { id, expires_at };
                } else {
                    route.connection = Connection::None;
                    let error = error_text(action, data)
                        .unwrap_or_else(|| format!("{family} connection failed"));
                    let requests = tracker.take_unreachable(family);
                    self.fail(requests, true, false, &error);
                }
                self.advance(now);
                return true;
            }

            let position =
                tracker.requests.iter().position(|request| request.transaction == transaction);
            if let Some(position) = position {
                let request = tracker.requests.remove(position);
                self.handle_answer(request, action, data, family);
                return true;
            }
        }
        false
    }

    fn handle_answer(
        &mut self,
        request: Request,
        action: u32,
        mut data: &[u8],
        family: AddressFamily,
    ) {
        match (&request.kind, action) {
            (Kind::Announce(_), ACTION_ANNOUNCE) => {
                let mut response =
                    AnnounceResponse { did_connect: true, ..AnnounceResponse::default() };
                response.interval = read_u32(&mut data).map_or(0, i64::from);
                response.leechers = read_u32(&mut data).map(i64::from);
                response.seeders = read_u32(&mut data).map(i64::from);
                let peers = data.chunks_exact(family.compact_len());
                response.peers = peers.filter_map(SocketAddress::from_compact).collect();
                self.finish_announcement(request.ticket, response);
            }
            (Kind::Scrape(scrape), ACTION_SCRAPE) => {
                let mut response = ScrapeResponse::new(scrape);
                response.did_connect = true;
                for row in &mut response.rows {
                    let (Some(seeders), Some(downloads), Some(leechers)) =
                        (read_u32(&mut data), read_u32(&mut data), read_u32(&mut data))
                    else {
                        break;
                    };
                    row.seeders = Some(seeders.into());
                    row.downloads = Some(downloads.into());
                    row.leechers = Some(leechers.into());
                }
                self.output.push_back(Output::Scraped(request.ticket, response));
            }
            _ => {
                let error = error_text(action, data).unwrap_or_else(|| "Unknown error".to_owned());
                self.fail(vec![request], true, false, &error);
            }
        }
    }
}

fn error_text(action: u32, data: &[u8]) -> Option<String> {
    (action == ACTION_ERROR && !data.is_empty()).then(|| to_utf8(data))
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_000_000;
    const CONNECTION: u64 = 0x1122_3344_5566_7788;

    /// The trackers with a simulated network.
    struct Fixture {
        trackers: UdpTrackers,
        /// The addresses of `tracker.example`.
        v4: Option<IpAddr>,
        v6: Option<IpAddr>,
        sent: VecDeque<(SocketAddress, Vec<u8>)>,
        announced: Vec<AnnounceResponse>,
        scraped: Vec<ScrapeResponse>,
        lookups: usize,
    }

    impl Fixture {
        fn new(has_v4: bool, has_v6: bool) -> Self {
            Self {
                trackers: UdpTrackers::new(),
                v4: has_v4.then(|| IpAddr::from([10, 0, 0, 1])),
                v6: has_v6.then(|| IpAddr::from([0xfd00, 0, 0, 0, 0, 0, 0, 1])),
                sent: VecDeque::new(),
                announced: Vec::new(),
                scraped: Vec::new(),
                lookups: 0,
            }
        }

        fn settle(&mut self, now: i64) {
            while let Some(output) = self.trackers.next_output() {
                match output {
                    Output::Lookup(lookup) => {
                        assert_eq!((lookup.host.as_str(), lookup.port), ("tracker.example", 80));
                        self.lookups += 1;
                        let address = match lookup.family {
                            AddressFamily::V4 => self.v4,
                            AddressFamily::V6 => self.v6,
                        };
                        self.trackers.resolve(&lookup, address, now);
                    }
                    Output::Datagram { to, data } => self.sent.push_back((to, data)),
                    Output::Announced(7, response) => self.announced.push(response),
                    Output::Scraped(7, response) => self.scraped.push(response),
                    _ => unreachable!("an unknown ticket"),
                }
            }
        }

        fn announce(&mut self, now: i64) -> AnnounceRequest {
            let request = AnnounceRequest {
                announce_url: "udp://tracker.example:80/announce".to_owned(),
                event: Event::Started,
                info_hash: [0xaa; 20],
                peer_id: [0xbb; 20],
                key: 0xCAFE,
                port: 51413,
                uploaded: 1,
                downloaded: 2,
                corrupt: 3,
                left: 100,
                wanted_peers: 20,
                is_partial_seed: false,
                tracker_id: String::new(),
            };
            self.trackers.announce(7, &request, None, now);
            self.settle(now);
            request
        }

        fn scrape(&mut self, now: i64) -> ScrapeRequest {
            let request = ScrapeRequest {
                scrape_url: "udp://tracker.example:80/announce".to_owned(),
                info_hashes: vec![[1; 20], [2; 20]],
            };
            self.trackers.scrape(7, &request, now);
            self.settle(now);
            request
        }

        /// Takes a connection request and returns its transaction.
        fn expect_connect(&mut self) -> (SocketAddress, [u8; 4]) {
            let (to, data) = self.sent.pop_front().expect("a connection request");
            assert_eq!(data[..12], [0, 0, 4, 0x17, 0x27, 0x10, 0x19, 0x80, 0, 0, 0, 0]);
            (to, data[12..].try_into().expect("16 bytes"))
        }

        fn reply(&mut self, from: SocketAddress, parts: &[&[u8]], now: i64) -> bool {
            let is_known = self.trackers.receive(&parts.concat(), from, now);
            self.settle(now);
            is_known
        }

        fn connect(&mut self, now: i64) -> SocketAddress {
            let (to, transaction) = self.expect_connect();
            let id = CONNECTION.to_be_bytes();
            assert!(self.reply(to, &[&[0, 0, 0, 0], &transaction, &id], now));
            to
        }

        /// Takes a request with an open connection. Returns its transaction and the rest.
        fn expect_request(&mut self, action: u8) -> (SocketAddress, [u8; 4], Vec<u8>) {
            let (to, data) = self.sent.pop_front().expect("a request");
            assert_eq!(data[..8], CONNECTION.to_be_bytes());
            assert_eq!(data[8..12], [0, 0, 0, action]);
            (to, data[12..16].try_into().expect("4 bytes"), data[16..].to_vec())
        }
    }

    #[test]
    fn scrapes_return_statistics() {
        let mut fixture = Fixture::new(true, false);
        let request = fixture.scrape(NOW);
        let to = fixture.connect(NOW);
        let (_, transaction, payload) = fixture.expect_request(2);
        assert_eq!(payload, request.info_hashes.concat());
        let numbers = [0, 0, 0, 1, 0, 0, 0, 3, 0, 0, 0, 2, 0, 0, 0, 4, 0, 0, 0, 6, 0, 0, 0, 5];
        assert!(fixture.reply(to, &[&[0, 0, 0, 2], &transaction, &numbers], NOW));
        let response = &fixture.scraped[0];
        assert!(response.did_connect && !response.did_time_out && response.error.is_empty());
        let rows: Vec<_> =
            response.rows.iter().map(|row| (row.seeders, row.leechers, row.downloads)).collect();
        assert_eq!(rows, [(Some(1), Some(2), Some(3)), (Some(4), Some(5), Some(6))]);
    }

    #[test]
    fn an_open_connection_is_reused_until_it_expires() {
        let mut fixture = Fixture::new(true, false);
        fixture.scrape(NOW);
        fixture.connect(NOW);
        fixture.expect_request(2);
        fixture.scrape(NOW + 44);
        fixture.expect_request(2);
        fixture.scrape(NOW + 45);
        fixture.expect_connect();
    }

    #[test]
    fn announcements_use_both_families() {
        let mut fixture = Fixture::new(true, true);
        fixture.announce(NOW);
        let mut expected = Vec::new();
        for _ in FAMILIES {
            fixture.connect(NOW);
        }
        for _ in FAMILIES {
            let (to, transaction, payload) = fixture.expect_request(1);
            assert_eq!(payload[..40], [[0xaa; 20], [0xbb; 20]].concat());
            assert_eq!(payload[40..64], [2, 100, 1].map(u64::to_be_bytes).concat());
            assert_eq!(payload[64..80], [2, 0, 0xCAFE, 20].map(u32::to_be_bytes).concat());
            assert_eq!(payload[80..], 51413_u16.to_be_bytes());

            let peer = SocketAddress::new(to.address, 2021);
            let mut compact = Vec::new();
            peer.write_compact(&mut compact);
            let numbers = [3600, 10, 20].map(u32::to_be_bytes).concat();
            assert!(fixture.reply(to, &[&[0, 0, 0, 1], &transaction, &numbers, &compact], NOW));
            expected.push(AnnounceResponse {
                did_connect: true,
                interval: 3600,
                leechers: Some(10),
                seeders: Some(20),
                peers: vec![peer],
                ..AnnounceResponse::default()
            });
        }
        assert_eq!(fixture.announced, expected);
        assert!(fixture.trackers.is_idle());
        assert!(fixture.trackers.announcements.is_empty());
    }

    #[test]
    fn errors_are_passed_on() {
        let mut fixture = Fixture::new(true, false);
        fixture.scrape(NOW);
        let to = fixture.connect(NOW);
        let (_, transaction, _) = fixture.expect_request(2);
        fixture.reply(to, &[&[0, 0, 0, 3], &transaction, b"Unrecognized info-hash"], NOW);
        assert_eq!(fixture.scraped[0].error, "Unrecognized info-hash");
        assert!(fixture.scraped[0].did_connect);

        let mut fixture = Fixture::new(true, false);
        fixture.announce(NOW);
        let (to, transaction) = fixture.expect_connect();
        fixture.reply(to, &[&[0, 0, 0, 3], &transaction, b"Unable to Connect"], NOW);
        assert_eq!(fixture.announced, [AnnounceResponse::failed(true, false, "Unable to Connect")]);
    }

    #[test]
    fn unrelated_messages_are_refused() {
        let mut fixture = Fixture::new(true, false);
        fixture.scrape(NOW);
        let (to, transaction) = fixture.expect_connect();
        let id = CONNECTION.to_be_bytes();
        let other = [transaction[0], transaction[1], transaction[2], transaction[3] ^ 1];
        assert!(!fixture.reply(to, &[&[0, 0, 0, 0], &other, &id], NOW));
        assert!(!fixture.reply(to, &[&[0, 0, 0, 2], &transaction, &id], NOW));
        assert!(!fixture.reply(to, &[&[0, 0, 0, 0], &transaction], NOW));
        assert!(!fixture.reply(to, &[&[0, 0, 0]], NOW));
        assert!(fixture.reply(to, &[&[0, 0, 0, 0], &transaction, &id], NOW));
    }

    #[test]
    fn a_silent_family_does_not_hinder_the_other() {
        let mut fixture = Fixture::new(true, true);
        fixture.announce(NOW);
        let (v4, _) = fixture.expect_connect();
        assert_eq!(v4.family(), AddressFamily::V4);
        let v6 = fixture.connect(NOW);
        fixture.trackers.check_timeouts(NOW + 31);
        fixture.settle(NOW + 31);
        assert!(fixture.announced.is_empty());
        let (_, transaction, _) = fixture.expect_request(1);
        let numbers = [3600, 10, 20].map(u32::to_be_bytes).concat();
        fixture.reply(v6, &[&[0, 0, 0, 1], &transaction, &numbers], NOW + 31);
        assert_eq!(fixture.announced.len(), 1);
        assert_eq!(fixture.announced[0].interval, 3600);
    }

    #[test]
    fn silence_is_a_timeout() {
        let mut fixture = Fixture::new(true, false);
        fixture.announce(NOW);
        fixture.trackers.check_timeouts(NOW + 30);
        fixture.settle(NOW + 30);
        assert!(fixture.announced.is_empty());
        fixture.trackers.check_timeouts(NOW + 31);
        fixture.settle(NOW + 31);
        assert_eq!(
            fixture.announced,
            [AnnounceResponse::failed(true, false, "IPv4 connection failed")]
        );

        let mut fixture = Fixture::new(true, false);
        fixture.scrape(NOW);
        fixture.connect(NOW);
        fixture.trackers.check_timeouts(NOW + 30);
        fixture.settle(NOW + 30);
        assert!(!fixture.scraped[0].did_connect && fixture.scraped[0].did_time_out);
        assert!(fixture.trackers.is_idle());
    }

    #[test]
    fn unknown_hosts_fail_at_once_and_are_looked_up_again() {
        let mut fixture = Fixture::new(false, false);
        fixture.announce(NOW);
        assert_eq!(fixture.announced, [AnnounceResponse::failed(false, false, "")]);
        assert_eq!(fixture.lookups, 2);
        fixture.v4 = Some(IpAddr::from([10, 0, 0, 1]));
        fixture.announce(NOW + 60);
        assert_eq!(fixture.lookups, 4);
        fixture.expect_connect();
    }
}
