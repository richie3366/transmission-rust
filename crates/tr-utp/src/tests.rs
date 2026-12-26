//! Two contexts talk over a simulated network.

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr};
use std::time::{Duration, Instant};

use tr_base::net::SocketAddress;

use crate::packet::{self, Kind};
use crate::{Context, Event, Failure, Options, SocketId};

/// A small generator, so that failures can be repeated.
#[derive(Clone)]
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, limit: u64) -> u64 {
        self.next() % limit
    }

    #[expect(clippy::cast_possible_truncation, reason = "any bits will do")]
    fn next_u16(&mut self) -> u16 {
        (self.next() >> 20) as u16
    }
}

#[derive(Clone, Copy)]
struct Link {
    delay: Duration,
    jitter: Duration,
    /// Lost packets in a thousand.
    loss: u64,
    /// Bytes per second. Packets queue up behind each other.
    rate: u64,
    /// Larger packets disappear if they may not be fragmented.
    mtu: usize,
}

impl Default for Link {
    fn default() -> Self {
        Self {
            delay: Duration::from_millis(20),
            jitter: Duration::ZERO,
            loss: 0,
            rate: 2_000_000,
            mtu: 1500,
        }
    }
}

struct Host {
    context: Context,
    address: SocketAddress,
    received: BTreeMap<SocketId, Vec<u8>>,
    events: Vec<Event>,
    /// Off while the program does not read.
    reads: bool,
    sent_packets: usize,
}

/// Gets the sending host and a packet.
type Filter = dyn FnMut(usize, &[u8]) -> bool;

struct Network {
    start: Instant,
    now: Duration,
    link: Link,
    random: Random,
    busy_until: [Duration; 2],
    /// Sorted by arrival. The counter keeps the order of packets that arrive together.
    in_transit: BTreeMap<(Duration, u64), (usize, Vec<u8>)>,
    counter: u64,
    hosts: [Host; 2],
    /// Decides what the network drops. Returns true to drop.
    filter: Box<Filter>,
}

impl Network {
    fn new(link: Link, seed: u64, options: Options) -> Self {
        let start = Instant::now();
        let host = |index: u8| {
            let mut random = Random(seed + u64::from(index) + 1);
            Host {
                context: Context::with_random(options, start, move || random.next_u16()),
                address: SocketAddress::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, index)), 6881),
                received: BTreeMap::new(),
                events: Vec::new(),
                reads: true,
                sent_packets: 0,
            }
        };
        Self {
            start,
            now: Duration::ZERO,
            link,
            random: Random(seed),
            busy_until: [Duration::ZERO; 2],
            in_transit: BTreeMap::new(),
            counter: 0,
            hosts: [host(0), host(1)],
            filter: Box::new(|_, _| false),
        }
    }

    fn instant(&self) -> Instant {
        self.start + self.now
    }

    fn connect(&mut self) -> SocketId {
        let to = self.hosts[1].address;
        let now = self.instant();
        let id = self.hosts[0].context.connect(to, now);
        self.settle(0);
        id
    }

    fn accepted(&self) -> Option<SocketId> {
        self.hosts[1].events.iter().find_map(|event| match event {
            Event::Accepted { id, .. } => Some(*id),
            _ => None,
        })
    }

    /// Moves packets from a host to the network and handles its events.
    fn settle(&mut self, index: usize) {
        let now = self.instant();
        let host = &mut self.hosts[index];
        while let Some(event) = host.context.next_event() {
            host.events.push(event);
        }
        if host.reads {
            let mut buffer = [0; 4096];
            for id in host.context.socket_ids() {
                loop {
                    let len = host.context.read(id, &mut buffer, now);
                    if len == 0 {
                        break;
                    }
                    host.received.entry(id).or_default().extend(&buffer[..len]);
                }
            }
        }
        while let Some(datagram) = self.hosts[index].context.next_datagram() {
            assert_eq!(datagram.to, self.hosts[1 - index].address);
            self.hosts[index].sent_packets += 1;
            let len = u64::try_from(datagram.data.len()).expect("small");
            let leaves = self.busy_until[index].max(self.now)
                + Duration::from_micros(len * 1_000_000 / self.link.rate);
            self.busy_until[index] = leaves;
            let jitter = u64::try_from(self.link.jitter.as_micros()).expect("small");
            let jitter = Duration::from_micros(self.random.below(jitter + 1));
            let is_lost = self.random.below(1000) < self.link.loss
                || (datagram.dont_fragment && datagram.data.len() > self.link.mtu)
                || (self.filter)(index, &datagram.data);
            if !is_lost {
                self.counter += 1;
                let arrival = (leaves + self.link.delay + jitter, self.counter);
                self.in_transit.insert(arrival, (1 - index, datagram.data));
            }
        }
    }

    /// Handles everything that happens in the next millisecond.
    fn step(&mut self) {
        self.now += Duration::from_millis(1);
        let now = self.instant();
        let mut arrived = [false; 2];
        while let Some(entry) = self.in_transit.first_entry()
            && entry.key().0 <= self.now
        {
            let (index, data) = entry.remove();
            let from = self.hosts[1 - index].address;
            assert!(self.hosts[index].context.receive(&data, from, now));
            arrived[index] = true;
        }
        for (index, arrived) in arrived.into_iter().enumerate() {
            if arrived {
                self.hosts[index].context.send_pending_acks(now);
            }
            self.hosts[index].context.check_timeouts(now);
            self.settle(index);
        }
    }

    fn run(&mut self, duration: Duration) {
        let end = self.now + duration;
        while self.now < end {
            self.step();
        }
    }

    /// Sends `data` from one host. Returns how long it took to arrive.
    fn transfer(&mut self, from: usize, id: SocketId, to: SocketId, data: &[u8]) -> Duration {
        let begin = self.now;
        let limit = begin + Duration::from_secs(600);
        let before = self.hosts[1 - from].received.get(&to).map_or(0, Vec::len);
        let mut rest = data;
        while self.hosts[1 - from].received.get(&to).map_or(0, Vec::len) < before + data.len() {
            let now = self.instant();
            let sent = self.hosts[from].context.write(id, rest, now);
            rest = &rest[sent..];
            self.settle(from);
            self.step();
            assert!(self.now < limit, "stalled with {} bytes to write", rest.len());
        }
        let received = &self.hosts[1 - from].received[&to][before..];
        assert!(received == data, "the data was damaged");
        self.now - begin
    }

    /// Opens a connection. The accepting side is usable once it has received something.
    fn connected(link: Link, seed: u64) -> (Self, SocketId, SocketId) {
        let mut network = Self::new(link, seed, Options::default());
        let id = network.connect();
        while !network.hosts[0].events.contains(&Event::Connected(id)) {
            network.step();
            assert!(network.now < Duration::from_secs(20), "not connected");
        }
        let peer = network.accepted().expect("accepted");
        network.transfer(0, id, peer, b"hello");
        (network, id, peer)
    }
}

fn pattern(len: usize) -> Vec<u8> {
    let mut random = Random(42);
    (0..len).map(|_| random.next().to_le_bytes()[3]).collect()
}

#[test]
fn both_directions_work() {
    let (mut network, id, peer) = Network::connected(Link::default(), 1);
    network.transfer(0, id, peer, &pattern(300_000));
    network.transfer(1, peer, id, &pattern(300_000));
}

#[test]
fn data_survives_loss_and_reordering() {
    for seed in 1..=20 {
        let link = Link { loss: 30, jitter: Duration::from_millis(15), ..Link::default() };
        let (mut network, id, peer) = Network::connected(link, seed);
        network.transfer(0, id, peer, &pattern(200_000));
        network.transfer(1, peer, id, &pattern(100_000));
    }
}

#[test]
fn heavy_loss_only_slows_down() {
    let link = Link { loss: 150, ..Link::default() };
    let (mut network, id, peer) = Network::connected(link, 5);
    network.transfer(0, id, peer, &pattern(50_000));
}

#[test]
fn a_fast_link_is_used() {
    let (mut network, id, peer) = Network::connected(Link::default(), 3);
    let took = network.transfer(0, id, peer, &pattern(20_000_000));
    // The link needs 10 seconds.
    assert!(took < Duration::from_secs(14), "{took:?}");
}

#[test]
fn queuing_delay_stays_near_the_target() {
    let link = Link { rate: 200_000, ..Link::default() };
    let (mut network, id, peer) = Network::connected(link, 3);
    network.transfer(0, id, peer, &pattern(4_000_000));
    let data = pattern(4_000_000);
    let mut rest = &data[..];
    let mut longest = Duration::ZERO;
    while !rest.is_empty() {
        let now = network.instant();
        let sent = network.hosts[0].context.write(id, rest, now);
        rest = &rest[sent..];
        network.settle(0);
        longest = longest.max(network.busy_until[0].saturating_sub(network.now));
        network.step();
    }
    assert!(longest < Duration::from_millis(150), "{longest:?}");
    assert!(longest > Duration::from_millis(50), "{longest:?}");
}

#[test]
fn packet_size_adapts_to_the_path() {
    let link = Link { mtu: 1100, ..Link::default() };
    let (mut network, id, peer) = Network::connected(link, 9);
    network.transfer(0, id, peer, &pattern(500_000));
    let mtu = network.hosts[0].context.socket(id).expect("open").mtu();
    assert!((1084..=1100).contains(&mtu), "{mtu}");
}

#[test]
fn full_receive_window_pauses_the_sender_until_data_is_read() {
    let options = Options { receive_buffer: 50_000, ..Options::default() };
    let mut network = Network::new(Link::default(), 4, options);
    let id = network.connect();
    network.run(Duration::from_millis(100));
    let peer = network.accepted().expect("accepted");
    network.hosts[1].reads = false;

    let data = pattern(200_000);
    let mut rest = &data[..];
    for _ in 0..5000 {
        let now = network.instant();
        rest = &rest[network.hosts[0].context.write(id, rest, now)..];
        network.settle(0);
        network.step();
    }
    let waiting = network.hosts[1].context.readable(peer);
    assert!((45_000..=52_000).contains(&waiting), "{waiting}");

    network.hosts[1].reads = true;
    let resumed = network.now;
    while network.hosts[1].received.get(&peer).map_or(0, Vec::len) < data.len() {
        let now = network.instant();
        rest = &rest[network.hosts[0].context.write(id, rest, now)..];
        network.settle(0);
        network.step();
        assert!(network.now - resumed < Duration::from_secs(3), "slow to resume");
    }
    assert_eq!(network.hosts[1].received[&peer], data);
}

#[test]
fn closing_delivers_pending_data_first() {
    let (mut network, id, peer) = Network::connected(Link { loss: 50, ..Link::default() }, 8);
    let data = pattern(10_000);
    let mut rest = &data[..];
    while !rest.is_empty() {
        let now = network.instant();
        rest = &rest[network.hosts[0].context.write(id, rest, now)..];
        network.settle(0);
        network.step();
    }
    let now = network.instant();
    network.hosts[0].context.close(id, now);
    network.settle(0);
    network.run(Duration::from_secs(5));
    assert!(network.hosts[1].events.contains(&Event::Eof(peer)));
    assert_eq!(network.hosts[1].received[&peer][5..], data);

    let now = network.instant();
    network.hosts[1].context.close(peer, now);
    network.run(Duration::from_secs(5));
    assert!(network.hosts.iter().all(|host| host.context.is_empty()));
}

#[test]
fn connecting_to_nobody_times_out() {
    let mut network = Network::new(Link { loss: 1000, ..Link::default() }, 1, Options::default());
    let id = network.connect();
    network.run(Duration::from_secs(30));
    assert_eq!(network.hosts[0].events, [Event::Failed(id, Failure::TimedOut)]);
    let now = network.instant();
    network.hosts[0].context.close(id, now);
    network.run(Duration::from_secs(1));
    assert!(network.hosts[0].context.is_empty());
}

#[test]
fn a_dead_peer_times_out() {
    let (mut network, id, peer) = Network::connected(Link::default(), 1);
    network.filter = Box::new(|_, _| true);
    let now = network.instant();
    network.hosts[0].context.write(id, b"anyone there?", now);
    network.settle(0);
    network.run(Duration::from_secs(60));
    assert!(network.hosts[0].events.contains(&Event::Failed(id, Failure::TimedOut)));
    assert!(!network.hosts[1].events.contains(&Event::Failed(peer, Failure::TimedOut)));
}

#[test]
fn unknown_connections_are_reset() {
    let (mut network, id, peer) = Network::connected(Link::default(), 1);
    // The other program has restarted.
    let mut random = Random(77);
    network.hosts[1].context =
        Context::with_random(Options::default(), network.start, move || random.next_u16());
    let now = network.instant();
    network.hosts[0].context.write(id, b"hello?", now);
    network.settle(0);
    network.run(Duration::from_secs(1));
    assert!(network.hosts[0].events.contains(&Event::Failed(id, Failure::Reset)));
    assert_eq!(network.hosts[1].context.readable(peer), 0);
}

#[test]
fn a_lost_answer_to_a_connection_request_is_repeated() {
    let mut network = Network::new(Link::default(), 1, Options::default());
    let mut answers = 0;
    network.filter = Box::new(move |from, _| {
        answers += usize::from(from == 1);
        from == 1 && answers == 1
    });
    let id = network.connect();
    network.run(Duration::from_secs(5));
    assert!(network.hosts[0].events.contains(&Event::Connected(id)));
    let accepted = network.hosts[1].events.iter().filter(|e| matches!(e, Event::Accepted { .. }));
    assert_eq!(accepted.count(), 1);
}

#[test]
fn the_highest_connection_id_works() {
    for first in [0xffff, 0xfffe, 0] {
        let mut network = Network::new(Link::default(), 1, Options::default());
        network.hosts[0].context =
            Context::with_random(Options::default(), network.start, move || first);
        let id = network.connect();
        network.run(Duration::from_millis(200));
        let peer = network.accepted().expect("accepted");
        network.transfer(0, id, peer, &pattern(100_000));
        network.transfer(1, peer, id, &pattern(100_000));
    }
}

#[test]
fn idle_connections_are_kept_alive() {
    let (mut network, id, peer) = Network::connected(Link::default(), 1);
    network.run(Duration::from_secs(1));
    let before = network.hosts[0].sent_packets;
    network.run(Duration::from_secs(120));
    let sent = network.hosts[0].sent_packets - before;
    assert!((4..=16).contains(&sent), "{sent}");
    network.transfer(0, id, peer, b"still here");
    network.transfer(1, peer, id, b"me too");
}

#[test]
fn idle_connections_do_not_build_up_a_window() {
    let (mut network, id, peer) = Network::connected(Link::default(), 1);
    let before = network.hosts[0].context.socket(id).expect("open").window();
    for _ in 0..200 {
        network.transfer(0, id, peer, &pattern(100));
        network.run(Duration::from_millis(50));
    }
    let after = network.hosts[0].context.socket(id).expect("open").window();
    assert!(after <= before + 30_000, "{before} {after}");
}

#[test]
fn a_flood_beyond_the_window_is_dropped() {
    let options = Options { receive_buffer: 10_000, ..Options::default() };
    let now = Instant::now();
    let from = SocketAddress::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 1);
    let mut context = Context::with_random(options, now, || 500);
    let send = |context: &mut Context, kind, seq: u16, payload: &[u8]| {
        let id = if kind == Kind::Syn { 10 } else { 11 };
        let header = packet::Header {
            kind,
            connection_id: id,
            timestamp: 1,
            reply_delay: 0,
            window: 1000,
            seq,
            ack: 499,
        };
        let mut data = header.to_bytes();
        data.extend(payload);
        assert!(context.receive(&data, from, now));
    };
    send(&mut context, Kind::Syn, 1, &[]);
    let Some(Event::Accepted { id, .. }) = context.next_event() else {
        unreachable!("a connection was requested");
    };
    for seq in 2..200 {
        send(&mut context, Kind::Data, seq, &[0; 1000]);
    }
    assert!(context.readable(id) <= 21_000);
}

/// No input may cause a panic or break the internal rules, which debug builds check.
#[test]
fn hostile_packets_are_harmless() {
    for seed in 1..=300 {
        let mut random = Random(seed * 7919);
        let now = Instant::now();
        let from = SocketAddress::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 1);
        let mut context = Context::with_random(Options::default(), now, || 500);
        let mut time = now;
        let ours = context.connect(from, now);
        for round in 0..300_u32 {
            time += Duration::from_millis(random.below(100));
            let kind = [Kind::Data, Kind::Data, Kind::State, Kind::State, Kind::Fin, Kind::Syn]
                [usize::try_from(random.below(6)).expect("small")];
            let near = |random: &mut Random, value: u16| {
                value.wrapping_add(u16::try_from(random.below(12)).expect("small")).wrapping_sub(4)
            };
            let header = packet::Header {
                kind,
                connection_id: near(&mut random, 500),
                timestamp: u32::try_from(random.next() >> 32).expect("32 bits"),
                reply_delay: u32::try_from(random.next() >> 32).expect("32 bits"),
                window: u32::try_from(random.below(20_000)).expect("small"),
                seq: near(&mut random, 100),
                ack: near(&mut random, 500 + u16::try_from(round / 20).expect("small")),
            };
            let mask = u32::try_from(random.next() >> 32).expect("32 bits");
            let mut data = if random.below(2) == 0 {
                header.to_bytes()
            } else {
                header.to_bytes_with_selective_ack(mask)
            };
            data.extend(vec![0; usize::try_from(random.below(50)).expect("small")]);
            context.receive(&data, from, time);
            context.write(ours, &pattern(2000), time);
            context.send_pending_acks(time);
            context.check_timeouts(time);
            if random.below(200) == 0 {
                context.close(ours, time);
            }
            while context.next_datagram().is_some() {}
        }
    }
}
