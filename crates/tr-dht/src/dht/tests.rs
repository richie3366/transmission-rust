//! Many nodes talk over a simulated network.

use std::collections::BTreeMap;
use std::net::IpAddr;

use super::*;
use crate::message::{self, Body, Query, Want};
use crate::{DEFAULT_BOOTSTRAP_HOSTS, read_bootstrap_hosts};

const DELAY: Duration = Duration::from_millis(50);
const PORT: u16 = 6881;

fn address(family: AddressFamily, n: usize) -> SocketAddress {
    let n = u16::try_from(n + 1).expect("small");
    let ip = match family {
        AddressFamily::V4 => IpAddr::from([10, 0, n.to_be_bytes()[0], n.to_be_bytes()[1]]),
        AddressFamily::V6 => IpAddr::from([0x2001, 0xdb8, 0, 0, 0, 0, 0, n]),
    };
    SocketAddress::new(ip, PORT)
}

fn options() -> Options {
    Options { peer_port: 51413, has_v4: true, has_v6: true }
}

fn node(n: usize, options: Options, now: Instant) -> Dht {
    let mut random = Random::repeatable(n as u64 + 1);
    let id = random.id();
    let state = State { id, id_timestamp: 0, nodes: Vec::new() };
    Dht::with_random(options, state, random, now)
}

struct Network {
    now: Instant,
    nodes: Vec<Dht>,
    torrents: Vec<Vec<Sha1Digest>>,
    found: Vec<Vec<FoundPeers>>,
    /// Ordered by arrival. The counter keeps the order of messages that arrive together.
    in_transit: BTreeMap<(Instant, usize), (SocketAddress, Datagram)>,
    counter: usize,
}

impl Network {
    /// Every node only knows the first one.
    fn new(count: usize, options: Options) -> Self {
        let now = Instant::now();
        let mut nodes: Vec<_> = (0..count).map(|n| node(n, options, now)).collect();
        for node in &mut nodes[1..] {
            node.add_bootstrap_nodes(
                [address(AddressFamily::V4, 0), address(AddressFamily::V6, 0)],
                now,
            );
        }
        Self {
            now,
            nodes,
            torrents: vec![Vec::new(); count],
            found: vec![Vec::new(); count],
            in_transit: BTreeMap::new(),
            counter: 0,
        }
    }

    fn settle(&mut self, n: usize) {
        while let Some(datagram) = self.nodes[n].next_datagram() {
            let from = address(datagram.to.family(), n);
            self.counter += 1;
            self.in_transit.insert((self.now + DELAY, self.counter), (from, datagram));
        }
        while let Some(found) = self.nodes[n].next_found_peers() {
            self.found[n].push(found);
        }
    }

    fn run(&mut self, duration: Duration) {
        let end = self.now + duration;
        loop {
            let wake = self.nodes.iter().map(Dht::next_wake).min().expect("nodes");
            let arrival = self.in_transit.keys().next().map(|(at, _)| *at);
            let next = arrival.map_or(wake, |at| at.min(wake)).max(self.now);
            if next > end {
                self.now = end;
                return;
            }
            self.now = next;
            while let Some(entry) = self.in_transit.first_entry()
                && entry.key().0 <= next
            {
                let (from, datagram) = entry.remove();
                let to = datagram.to;
                if let Some(n) = (0..self.nodes.len()).find(|&n| address(to.family(), n) == to) {
                    self.nodes[n].receive(&datagram.data, from, next);
                    self.settle(n);
                }
            }
            for n in 0..self.nodes.len() {
                if self.nodes[n].next_wake() <= next {
                    let torrents = self.torrents[n].clone();
                    self.nodes[n].poll(next, || torrents);
                    self.settle(n);
                }
            }
        }
    }
}

#[test]
fn a_network_forms_and_finds_peers() {
    let mut network = Network::new(100, options());
    network.run(Duration::from_secs(3600));
    for n in 0..100 {
        for family in FAMILIES {
            let health = network.nodes[n].health(family, network.now);
            assert!(health >= Health::Poor, "{n} {family}: {health:?}");
        }
    }

    let info_hash = [0xab; 20];
    network.torrents[17].push(info_hash);
    network.run(Duration::from_secs(120));
    network.torrents[83].push(info_hash);
    network.run(Duration::from_secs(120));
    for family in FAMILIES {
        let peer = SocketAddress::new(address(family, 17).address, 51413);
        assert!(
            network.found[83]
                .iter()
                .any(|found| found.info_hash == info_hash && found.peers.contains(&peer)),
            "{family}"
        );
    }
    assert!(network.found[50].is_empty());
}

#[test]
fn one_family_is_enough() {
    let mut network = Network::new(60, Options { has_v6: false, ..options() });
    network.run(Duration::from_secs(1800));
    assert_eq!(network.nodes[5].health(AddressFamily::V6, network.now), Health::Stopped);
    assert!(network.nodes[5].health(AddressFamily::V4, network.now) >= Health::Poor);
}

#[test]
fn good_state_is_saved_and_restored() {
    let mut network = Network::new(100, options());
    assert_eq!(network.nodes[3].state(network.now), None);
    network.run(Duration::from_secs(3600));
    let folder = tempfile::tempdir().expect("a folder");
    let mut state = network.nodes[3].state(network.now).expect("enough nodes");
    assert!(state.nodes.len() >= 40);
    state.id_timestamp = State::new().id_timestamp - 1000;
    state.save(folder.path()).expect("saved");
    assert_eq!(State::load(folder.path()), state);
}

#[test]
fn an_old_id_is_replaced() {
    let folder = tempfile::tempdir().expect("a folder");
    let old = State {
        id: [9; 20],
        id_timestamp: 0,
        nodes: vec![address(AddressFamily::V4, 1), address(AddressFamily::V6, 2)],
    };
    old.save(folder.path()).expect("saved");
    let state = State::load(folder.path());
    assert_ne!(state.id, old.id);
    assert_ne!(state.id_timestamp, 0);
    assert_eq!(state.nodes, old.nodes);
}

#[test]
fn missing_or_damaged_state_starts_afresh() {
    let folder = tempfile::tempdir().expect("a folder");
    assert!(State::load(folder.path()).nodes.is_empty());
    std::fs::write(folder.path().join("dht.dat"), b"d5:nodes3:abce").expect("written");
    assert!(State::load(folder.path()).nodes.is_empty());
}

#[test]
fn bootstrap_file_is_read() {
    let folder = tempfile::tempdir().expect("a folder");
    assert!(read_bootstrap_hosts(folder.path()).is_empty());
    let contents = "91.121.74.28 8080\nbroken\n\nexample.org   6881\r\n";
    std::fs::write(folder.path().join("dht.bootstrap"), contents).expect("written");
    let hosts = [("91.121.74.28".to_owned(), 8080), ("example.org".to_owned(), 6881)];
    assert_eq!(read_bootstrap_hosts(folder.path()), hosts);
    assert_eq!(DEFAULT_BOOTSTRAP_HOSTS.len(), 3);
}

/// Runs one node alone. Returns the addresses it contacted.
fn contacts(dht: &mut Dht, end: Instant) -> Vec<SocketAddress> {
    let mut contacts = Vec::new();
    while dht.next_wake() <= end {
        dht.poll(dht.next_wake(), Vec::new);
        contacts.extend(std::iter::from_fn(|| dht.next_datagram()).map(|datagram| datagram.to));
    }
    contacts
}

#[test]
fn bootstrap_nodes_are_contacted_slowly_and_in_order() {
    let start = Instant::now();
    let mut dht = node(1, options(), start);
    let nodes: Vec<_> = (0..20).map(|n| address(AddressFamily::V4, n)).collect();
    dht.add_bootstrap_nodes(nodes.clone(), start);
    assert_eq!(contacts(&mut dht, start + Duration::from_secs(15)), nodes[..8]);
    assert_eq!(contacts(&mut dht, start + Duration::from_secs(600)), nodes[8..]);
}

#[test]
fn bootstrap_nodes_added_later_are_contacted() {
    let start = Instant::now();
    let mut dht = node(1, Options { has_v6: false, ..options() }, start);
    assert!(contacts(&mut dht, start + Duration::from_secs(60)).is_empty());
    let nodes = [address(AddressFamily::V6, 1), address(AddressFamily::V4, 1)];
    dht.add_bootstrap_nodes(nodes, start + Duration::from_secs(60));
    assert_eq!(contacts(&mut dht, start + Duration::from_secs(120)), [nodes[1]]);
}

/// Sends one message and returns the answer.
fn ask(dht: &mut Dht, from: SocketAddress, data: &[u8], now: Instant) -> Option<Vec<u8>> {
    dht.receive(data, from, now);
    let mut answer = None;
    while let Some(datagram) = dht.next_datagram() {
        if datagram.to == from {
            answer = Some(datagram.data);
        }
    }
    answer
}

#[test]
fn announcements_need_the_right_token() {
    let now = Instant::now();
    let mut dht = node(1, options(), now);
    let from = address(AddressFamily::V4, 5);
    let my_id = [7; 20];
    let info_hash = Some([3; 20]);
    let encode = |query: &Query| message::encode_query(&my_id, query, None, b"tt");

    let answer = ask(&mut dht, from, &encode(&Query::GetPeers { info_hash }), now);
    let Some(Body::Reply(Some(reply))) =
        answer.and_then(|answer| message::parse(&answer)).map(|message| message.body)
    else {
        unreachable!("an answer");
    };
    assert_eq!(reply.token.len(), 8);
    assert!(reply.values.is_empty());

    let announce = |token: &[u8], port| {
        encode(&Query::AnnouncePeer { info_hash, port: Some(port), token: token.to_vec() })
    };
    let wrong = ask(&mut dht, from, &announce(b"12345678", 99), now).expect("an answer");
    assert_eq!(wrong, b"d1:eli203e30:Announce_peer with wrong tokene1:t2:tt1:y1:ee");
    let other = address(AddressFamily::V4, 6);
    let stolen = ask(&mut dht, other, &announce(&reply.token, 99), now).expect("an answer");
    assert_eq!(stolen, wrong);
    let no_port = ask(&mut dht, from, &announce(&reply.token, 0), now).expect("an answer");
    assert!(no_port.starts_with(b"d1:eli203e"));
    let good = ask(&mut dht, from, &announce(&reply.token, 99), now).expect("an answer");
    assert!(matches!(message::parse(&good).expect("valid").body, Body::Reply(Some(_))));

    let answer = ask(&mut dht, other, &encode(&Query::GetPeers { info_hash }), now);
    let Some(Body::Reply(Some(reply))) =
        answer.and_then(|answer| message::parse(&answer)).map(|message| message.body)
    else {
        unreachable!("an answer");
    };
    assert_eq!(reply.values, [SocketAddress::new(from.address, 99)]);
}

#[test]
fn requests_are_limited() {
    let now = Instant::now();
    let mut dht = node(1, options(), now);
    let ping = message::encode_query(&[7; 20], &Query::Ping, None, b"tt");
    let from = address(AddressFamily::V4, 5);
    let answers = |dht: &mut Dht, now| (0..1000).filter_map(|_| ask(dht, from, &ping, now)).count();
    assert_eq!(answers(&mut dht, now), 400);
    assert_eq!(answers(&mut dht, now + Duration::from_secs(2)), 200);
}

#[test]
fn unusable_senders_are_ignored() {
    let now = Instant::now();
    let mut dht = node(1, options(), now);
    let ping = message::encode_query(&[7; 20], &Query::Ping, None, b"tt");
    let unusable = [
        ("127.0.0.1", 1),
        ("10.0.0.1", 0),
        ("224.0.0.1", 5),
        ("::1", 5),
        ("fe80::1", 5),
        ("0.1.2.3", 4),
    ];
    for (ip, port) in unusable {
        let from = SocketAddress::new(ip.parse().expect("valid"), port);
        assert_eq!(ask(&mut dht, from, &ping, now), None, "{from}");
    }
}

#[test]
fn nodes_that_break_transactions_are_banned() {
    let now = Instant::now();
    let mut dht = node(1, options(), now);
    let from = address(AddressFamily::V4, 5);
    let ping = message::encode_query(&[7; 20], &Query::Ping, None, b"tt");
    assert!(ask(&mut dht, from, &ping, now).is_some());
    let broken = message::encode_reply(&[7; 20], &message::Reply::default(), b"pn");
    assert_eq!(ask(&mut dht, from, &broken, now), None);
    assert_eq!(ask(&mut dht, from, &ping, now), None);
}

#[test]
fn wanted_families_are_listed() {
    let mut network = Network::new(40, options());
    network.run(Duration::from_secs(1800));
    let query = Query::FindNode { target: [1; 20] };
    let families = |network: &mut Network, want| {
        let data = message::encode_query(&[7; 20], &query, want, b"tt");
        let from = address(AddressFamily::V4, 500);
        let now = network.now;
        let answer = ask(&mut network.nodes[0], from, &data, now).expect("an answer");
        let Some(Body::Reply(Some(reply))) = message::parse(&answer).map(|message| message.body)
        else {
            unreachable!("a reply");
        };
        FAMILIES.map(|family| reply.nodes.iter().filter(|(_, n)| n.family() == family).count())
    };
    assert_eq!(families(&mut network, None), [8, 0]);
    assert_eq!(families(&mut network, Some(Want { v4: true, v6: true })), [8, 8]);
    assert_eq!(families(&mut network, Some(Want { v4: false, v6: true })), [0, 8]);
}
