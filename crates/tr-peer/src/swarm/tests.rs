use std::collections::HashSet;
use std::sync::LazyLock;

use tr_base::block_info::BLOCK_SIZE;
use tr_base::values::Scale;
use tr_crypto::hash::sha1;
use tr_crypto::mse::Cipher;

use super::*;
use crate::extensions::{HOLEPUNCH_ID, METADATA_ID, MessageIds, PEX_ID};
use crate::handshake::Decryptor;
use crate::webseed::PARTIAL_CONTENT;

const PIECE_SIZE: u32 = BLOCK_SIZE * 2;
const PIECE_COUNT: PieceIndex = 40;
const INFO_DICT: &[u8] = b"d4:name4:teste";

/// The last piece is short.
fn info() -> BlockInfo {
    BlockInfo::new(u64::from(PIECE_SIZE * (PIECE_COUNT - 1) + 1000), PIECE_SIZE)
}

static CONTENTS: LazyLock<Vec<u8>> = LazyLock::new(|| {
    (0..info().total_size())
        .map(|i| u8::try_from((i * 7 + i / 251) % 256).expect("a byte"))
        .collect()
});

fn contents() -> &'static [u8] {
    &CONTENTS
}

struct FakeHost {
    info: Option<BlockInfo>,
    data: Vec<u8>,
    blocks: HashSet<BlockIndex>,
    unwanted: HashSet<PieceIndex>,
    traffic: Vec<Traffic>,
    webseeds: Vec<String>,
    is_private: bool,
    peer_limit: usize,
    upload_slots: usize,
    blocked: Option<IpAddr>,
    sequential_from: Option<PieceIndex>,
    /// Sends other data than was asked for.
    is_evil: bool,
    /// Results that the swarm does not know yet.
    stored: VecDeque<Vec<CheckedPiece>>,
    read: VecDeque<(LinkId, BlockRequest, Vec<u8>)>,
    /// Keeps the results back.
    is_disk_slow: bool,
}

impl FakeHost {
    fn new() -> Self {
        Self {
            info: Some(info()),
            data: vec![0; contents().len()],
            blocks: HashSet::new(),
            unwanted: HashSet::new(),
            traffic: Vec::new(),
            webseeds: Vec::new(),
            is_private: false,
            peer_limit: 50,
            upload_slots: 8,
            blocked: None,
            sequential_from: None,
            is_evil: false,
            stored: VecDeque::new(),
            read: VecDeque::new(),
            is_disk_slow: false,
        }
    }

    fn seed() -> Self {
        let blocks = (0..info().block_count()).collect();
        Self { data: contents().to_vec(), blocks, ..Self::new() }
    }

    fn total(&self, select: impl Fn(&Traffic) -> usize) -> usize {
        self.traffic.iter().map(select).sum()
    }
}

impl connection::Torrent for FakeHost {
    fn block_info(&self) -> Option<&BlockInfo> {
        self.info.as_ref()
    }
    fn has_block(&self, block: BlockIndex) -> bool {
        self.blocks.contains(&block)
    }
    fn has_piece(&self, piece: PieceIndex) -> bool {
        self.info.is_some_and(|info| {
            info.block_span_for_piece(piece).all(|block| self.blocks.contains(&block))
        })
    }
    fn wants_piece(&self, piece: PieceIndex) -> bool {
        !self.unwanted.contains(&piece)
    }
    fn pieces(&self) -> Bitfield {
        let count = self.info.map_or(0, |info| info.piece_count());
        let mut pieces = Bitfield::new(count as usize);
        (0..count).for_each(|piece| pieces.assign(piece as usize, self.has_piece(piece)));
        pieces
    }
    fn is_done(&self) -> bool {
        self.info.is_some_and(|info| {
            (0..info.piece_count()).all(|piece| !self.wants_piece(piece) || self.has_piece(piece))
        })
    }
    fn is_private(&self) -> bool {
        self.is_private
    }
    fn allows_pex(&self) -> bool {
        !self.is_private
    }
    fn allows_holepunch(&self) -> bool {
        true
    }
    fn can_download(&self) -> bool {
        true
    }
    fn request_limit(&self) -> usize {
        100
    }
    fn own_handshake(&self, _peer: SocketAddress) -> Handshake {
        Handshake {
            ids: MessageIds { pex: PEX_ID, holepunch: HOLEPUNCH_ID, metadata: METADATA_ID },
            metadata_size: self.info.map(|_| INFO_DICT.len() as i64),
            is_upload_only: Some(self.is_done()),
            ..Handshake::default()
        }
    }
}

impl Host for FakeHost {
    fn info_hash(&self) -> Sha1Digest {
        [0; 20]
    }
    fn priority(&self, _piece: PieceIndex) -> Priority {
        Priority::Normal
    }
    fn sequential_from(&self) -> Option<PieceIndex> {
        self.sequential_from
    }
    fn can_upload(&self) -> bool {
        true
    }
    fn download_limit(&self) -> Option<Speed> {
        None
    }
    fn peer_limit(&self) -> usize {
        self.peer_limit
    }
    fn upload_slots(&self) -> usize {
        self.upload_slots
    }
    fn own_address(&self, _family: AddressFamily) -> Option<IpAddr> {
        None
    }
    fn own_port(&self) -> u16 {
        51413
    }
    fn is_own_address(&self, _address: SocketAddress) -> bool {
        false
    }
    fn is_blocked(&self, address: IpAddr) -> bool {
        self.blocked == Some(address)
    }
    fn webseeds(&self) -> Vec<String> {
        self.webseeds.clone()
    }
    fn file_position(&self, byte: ByteIndex) -> Option<FilePosition> {
        let file_size = self.info?.total_size();
        Some(FilePosition { path: "test".to_owned(), offset: byte, file_size })
    }
    fn info_dict(&self) -> Option<Vec<u8>> {
        self.info.map(|_| INFO_DICT.to_vec())
    }
    fn receive_info_dict(&mut self, info_dict: &[u8]) -> bool {
        let is_right = info_dict == INFO_DICT;
        if is_right {
            self.info = Some(info());
        }
        is_right
    }
    fn can_use_files(&self) -> bool {
        true
    }
    fn accepts_data(&self) -> bool {
        true
    }
    fn read_block(&mut self, link: LinkId, request: BlockRequest) {
        let span = info().byte_span_for_request(request.piece, request.offset, request.length);
        let mut data = self.data[span.start as usize..span.end as usize].to_vec();
        if self.is_evil {
            data[0] ^= 1;
        }
        self.read.push_back((link, request, data));
    }
    fn store_block(&mut self, block: BlockIndex, data: Vec<u8>) -> bool {
        let span = info().byte_span_for_block(block);
        self.data[span.start as usize..span.end as usize].copy_from_slice(&data);
        self.blocks.insert(block);
        let piece = info().block_loc(block).piece;
        if !connection::Torrent::has_piece(self, piece) {
            self.stored.push_back(Vec::new());
            return true;
        }
        let span = info().byte_span_for_piece(piece);
        let range = span.start as usize..span.end as usize;
        let is_good = sha1(&[&self.data[range.clone()]]) == sha1(&[&contents()[range]]);
        if !is_good {
            info().block_span_for_piece(piece).for_each(|block| {
                self.blocks.remove(&block);
            });
        }
        self.stored.push_back(vec![CheckedPiece { piece, is_good }]);
        true
    }
    fn on_traffic(&mut self, traffic: Traffic) {
        self.traffic.push(traffic);
    }
}

/// One program with one torrent.
struct Node {
    swarm: Swarm,
    host: FakeHost,
    bandwidth: Bandwidth,
    address: SocketAddress,
    effects: Vec<Effect>,
}

struct Network {
    nodes: Vec<Node>,
    /// Each connection has the same ID on both sides.
    links: Vec<(LinkId, usize, usize)>,
    now: Now,
}

fn address(index: usize) -> SocketAddress {
    let last = u8::try_from(index + 1).expect("few nodes");
    SocketAddress::new(IpAddr::from([10, 0, 0, last]), 1000 + u16::from(last))
}

fn connected() -> Connected {
    Connected {
        info_hash: [0; 20],
        peer_id: [0; 20],
        supports_dht: false,
        supports_extensions: true,
        supports_fast: true,
        is_encrypted: false,
        encryptor: Cipher::default(),
        decryptor: Decryptor::default(),
    }
}

impl Network {
    fn new(hosts: Vec<FakeHost>) -> Self {
        let now = Now { seconds: 100_000, ms: 100_000_000 };
        let mut network = Self { nodes: Vec::new(), links: Vec::new(), now };
        for (index, host) in hosts.into_iter().enumerate() {
            let mut bandwidth = Bandwidth::new();
            let root = bandwidth.add_group(None);
            let swarm = Swarm::new(bandwidth.add_torrent(root));
            let address = address(index);
            network.nodes.push(Node { swarm, host, bandwidth, address, effects: Vec::new() });
            network.with(index, |swarm, cx| swarm.start(cx));
        }
        network
    }

    fn with<R>(
        &mut self,
        index: usize,
        action: impl FnOnce(&mut Swarm, &mut Context<FakeHost>) -> R,
    ) -> R {
        let node = &mut self.nodes[index];
        let (host, bandwidth) = (&mut node.host, &mut node.bandwidth);
        let mut cx = Context { host, bandwidth, now: self.now };
        let result = action(&mut node.swarm, &mut cx);
        while !cx.host.is_disk_slow {
            if let Some(pieces) = cx.host.stored.pop_front() {
                node.swarm.on_block_stored(&pieces, &mut cx);
            } else if let Some((link, request, data)) = cx.host.read.pop_front() {
                node.swarm.on_block_read(link, request, Some(&data), &mut cx);
            } else {
                break;
            }
        }
        while let Some(effect) = node.swarm.next_effect() {
            node.effects.push(effect);
        }
        result
    }

    fn accept(
        &mut self,
        index: usize,
        link: LinkId,
        from: SocketAddress,
        is_incoming: bool,
    ) -> bool {
        let parent = self.nodes[index].swarm.node();
        let node = self.nodes[index].bandwidth.add_peer(parent);
        let origin = Origin { address: from, is_incoming, is_utp: false };
        self.with(index, |swarm, cx| {
            let connected = connected();
            let (input, output) = (Vec::new(), Vec::new());
            let new =
                NewConnection { link, node, origin, connected, input, output, dht_port: None };
            swarm.add_connection(new, cx)
        })
    }

    /// Connects one node to another. Returns `None` if one of them refuses.
    fn connect(&mut self, from: usize, to: usize) -> Option<LinkId> {
        let link = LinkId(self.links.len() as u64);
        let (own, target) = (self.nodes[from].address, self.nodes[to].address);
        let from_port = SocketAddress::new(own.address, 40_000 + own.port);
        self.with(from, |swarm, cx| {
            swarm.add_peers(&[Pex::new(target)], PeerFrom::Tracker, cx);
            swarm.begin_connecting(target, cx)
        })?;
        if !self.accept(to, link, from_port, true) {
            self.with(from, |swarm, cx| swarm.on_connecting_failed(target, true, cx));
            return None;
        }
        assert!(self.accept(from, link, target, false));
        self.links.push((link, from, to));
        Some(link)
    }

    /// Carries data until nobody has anything to send. Closes connections on both sides.
    fn settle(&mut self) {
        let mut is_busy = true;
        while is_busy {
            is_busy = false;
            for (link, a, b) in self.links.clone() {
                for (from, to) in [(a, b), (b, a)] {
                    let Some(connection) = self.nodes[from].swarm.connection_mut(link) else {
                        self.with(to, |swarm, cx| swarm.remove_peer(link, End::Other, cx));
                        continue;
                    };
                    let data = connection.stream.output().to_vec();
                    if data.is_empty() {
                        continue;
                    }
                    is_busy = true;
                    let sent = connection.stream.remove_output(data.len());
                    self.with(from, |swarm, cx| swarm.on_sent(link, sent, cx));
                    if let Some(connection) = self.nodes[to].swarm.connection_mut(link) {
                        connection.stream.receive(&data);
                        self.with(to, |swarm, cx| swarm.on_received(link, cx));
                    }
                }
            }
        }
    }

    /// Lets time pass, with everything that happens regularly.
    fn run(&mut self, seconds: Timestamp) {
        for _ in 0..seconds {
            self.now.seconds += 1;
            self.now.ms += 1000;
            for index in 0..self.nodes.len() {
                let is_rechoke_time = self.now.seconds % 10 == 0;
                self.with(index, |swarm, cx| {
                    for link in swarm.links().collect::<Vec<_>>() {
                        swarm.pulse(link, cx);
                    }
                    if is_rechoke_time {
                        swarm.rechoke(cx);
                    }
                    swarm.close_useless(cx);
                });
            }
            self.settle();
        }
    }

    fn has_everything(&self, index: usize) -> bool {
        self.nodes[index].host.data == contents()
    }
}

#[test]
fn everybody_gets_everything() {
    let hosts = vec![FakeHost::seed(), FakeHost::new(), FakeHost::new(), FakeHost::new()];
    let mut network = Network::new(hosts);
    for (from, to) in [(0, 1), (2, 0), (1, 2), (3, 2)] {
        network.connect(from, to).expect("welcome");
    }
    network.run(60);
    for index in 1..4 {
        assert!(network.has_everything(index), "node {index}");
        let host = &network.nodes[index].host;
        let size = contents().len();
        let downloaded = host.total(|traffic| match traffic {
            Traffic::Downloaded(bytes) => *bytes,
            _ => 0,
        });
        // Nothing is downloaded twice.
        assert_eq!(downloaded, size);
        let verified = host.total(|traffic| match traffic {
            Traffic::Verified(bytes) => *bytes as usize,
            _ => 0,
        });
        assert_eq!(verified, size);
    }
    let uploaded: usize = (0..4)
        .map(|index| {
            network.nodes[index].host.total(|traffic| match traffic {
                Traffic::Uploaded(bytes) => *bytes,
                _ => 0,
            })
        })
        .sum();
    // This includes the headers of the messages, unlike the count of the receiver.
    let headers = 3 * info().block_count() as usize * 13;
    assert_eq!(uploaded, 3 * contents().len() + headers);
}

#[test]
fn a_slow_disk_only_delays_the_download() {
    for slow in [0, 1] {
        let mut network = Network::new(vec![FakeHost::seed(), FakeHost::new()]);
        network.connect(1, 0).expect("welcome");
        network.nodes[slow].host.is_disk_slow = true;
        network.run(30);
        let is_interested = |network: &Network| {
            let swarm = &network.nodes[1].swarm;
            swarm.links().any(|link| swarm.peers[&link].connection.we_are_interested())
        };
        assert!(is_interested(&network), "nothing is known to be complete");
        assert_eq!(network.has_everything(1), slow == 1);

        network.nodes[slow].host.is_disk_slow = false;
        network.run(30);
        assert!(network.has_everything(1));
        assert!(!is_interested(&network));
        let downloaded = network.nodes[1].host.total(|traffic| match traffic {
            Traffic::Downloaded(bytes) => *bytes,
            _ => 0,
        });
        assert_eq!(downloaded, contents().len());
    }
}

#[test]
fn only_wanted_pieces_are_downloaded() {
    let mut host = FakeHost::new();
    host.unwanted = (5..PIECE_COUNT).collect();
    let mut network = Network::new(vec![FakeHost::seed(), host]);
    network.connect(1, 0).expect("welcome");
    network.run(20);
    assert_eq!(network.nodes[1].host.blocks.len(), 10);
    let link = network.nodes[1].swarm.links().next().expect("still connected");
    let is_interested = |network: &Network| {
        network.nodes[1].swarm.connection(link).map(Connection::we_are_interested)
    };
    assert_eq!(is_interested(&network), Some(false));

    network.nodes[1].host.unwanted.clear();
    network.with(1, |swarm, cx| swarm.on_wanted_changed(cx));
    network.run(20);
    assert!(network.has_everything(1));
}

/// The order in which the next pieces will be requested.
fn next_pieces(network: &Network, index: usize) -> Vec<PieceIndex> {
    let wishlist = network.nodes[index].swarm.wishlist.as_ref().expect("wants something");
    let mut order = Vec::new();
    for count in 1..=info().block_count() as usize {
        for block in wishlist.next(count, |_| true).into_iter().flatten() {
            let piece = info().block_loc(block).piece;
            if !order.contains(&piece) {
                order.push(piece);
            }
        }
    }
    order
}

#[test]
fn pieces_come_in_order_while_somebody_has_all() {
    let in_order: Vec<_> = [0, PIECE_COUNT - 1].into_iter().chain(1..PIECE_COUNT - 1).collect();
    // Nobody has the last pieces except the seed. The first ones are the most common.
    let partial = |pieces: PieceIndex| {
        let mut host = FakeHost::seed();
        host.blocks.retain(|&block| info().block_loc(block).piece < pieces);
        host.unwanted = (pieces..PIECE_COUNT).collect();
        host
    };
    let mut downloader = FakeHost::new();
    downloader.sequential_from = Some(0);
    let mut network = Network::new(vec![downloader, partial(30), partial(20), FakeHost::seed()]);
    network.connect(0, 1).expect("welcome");
    network.connect(0, 2).expect("welcome");
    network.settle();
    let order = next_pieces(&network, 0);
    assert_eq!(order.len(), 30);
    assert!(order[..10].iter().all(|piece| (20..30).contains(piece)), "{order:?}");

    // A seed comes.
    let seed = network.connect(0, 3).expect("welcome");
    network.settle();
    assert_eq!(next_pieces(&network, 0), in_order);

    // The user turns it off and on.
    for (from, is_ordered) in [(None, false), (Some(0), true)] {
        network.nodes[0].host.sequential_from = from;
        network.with(0, |swarm, cx| swarm.on_sequential_changed(cx));
        assert_eq!(next_pieces(&network, 0) == in_order, is_ordered);
    }

    // The seed goes.
    network.with(0, |swarm, cx| swarm.remove_peer(seed, End::Other, cx));
    let order = next_pieces(&network, 0);
    assert!(order[..10].iter().all(|piece| (20..30).contains(piece)), "{order:?}");
}

#[test]
fn a_peer_that_gets_the_last_piece_counts_as_complete() {
    let mut downloader = FakeHost::new();
    downloader.sequential_from = Some(0);
    let mut other = FakeHost::seed();
    let missing = info().block_span_for_piece(7);
    other.blocks.retain(|block| !missing.contains(block));
    let mut network = Network::new(vec![downloader, other]);
    let link = network.connect(0, 1).expect("welcome");
    network.settle();
    let is_ordered = |network: &Network| {
        let wishlist = network.nodes[0].swarm.wishlist.as_ref().expect("wants something");
        wishlist.is_sequential()
    };
    assert!(!is_ordered(&network));
    network.nodes[1].host.blocks.extend(missing);
    let connection = network.nodes[1].swarm.connection_mut(link).expect("connected");
    connection.send_have(7, 100_000);
    network.settle();
    assert!(is_ordered(&network));
}

#[test]
fn working_web_seeds_count_as_complete() {
    let mut host = FakeHost::new();
    host.sequential_from = Some(0);
    host.webseeds = vec!["http://x/test".to_owned()];
    let mut network = Network::new(vec![host]);
    let is_ordered = |network: &Network| {
        let wishlist = network.nodes[0].swarm.wishlist.as_ref().expect("wants something");
        wishlist.is_sequential()
    };
    assert!(!is_ordered(&network));
    for is_working in [true, false, true] {
        network.with(0, |swarm, cx| swarm.pulse_webseeds(cx));
        let effects = std::mem::take(&mut network.nodes[0].effects);
        let fetch = effects.into_iter().rev().find_map(|effect| match effect {
            Effect::Fetch(id, fetch) => Some((id, fetch)),
            _ => None,
        });
        let (id, fetch) = fetch.expect("a request");
        // One block, so that the torrent does not get complete.
        let body = &contents()[*fetch.range.start() as usize..][..BLOCK_SIZE as usize];
        let status = if is_working { PARTIAL_CONTENT } else { 404 };
        network.with(0, |swarm, cx| swarm.on_fetched(id, fetch.task, status, body, cx));
        assert_eq!(is_ordered(&network), is_working);
    }
}

#[test]
fn magnet_links_get_their_description_from_peers() {
    let magnet = FakeHost { info: None, data: vec![0; contents().len()], ..FakeHost::new() };
    let mut network = Network::new(vec![FakeHost::seed(), magnet]);
    network.connect(1, 0).expect("welcome");
    network.run(2);
    assert!(network.nodes[1].host.info.is_some());
    network.run(20);
    assert!(network.has_everything(1));
}

#[test]
fn a_wrong_size_of_the_description_is_outvoted() {
    let mut swarm = Swarm::new(Bandwidth::new().add_group(None));
    swarm.choose_metadata_size(None);
    assert!(swarm.metadata.is_none());

    let magnet = FakeHost { info: None, ..FakeHost::new() };
    let mut network = Network::new(vec![magnet, FakeHost::seed(), FakeHost::seed()]);
    let links = [network.connect(0, 1), network.connect(0, 2)].map(|link| link.expect("welcome"));
    let swarm = &mut network.nodes[0].swarm;
    let mut choose = |sizes: [Option<i64>; 2], wrong| {
        for (link, size) in links.iter().zip(sizes) {
            swarm.peers.get_mut(link).expect("connected").metadata_size = size;
        }
        swarm.choose_metadata_size(wrong);
        swarm.metadata.as_ref().map(|(size, _)| *size)
    };
    assert_eq!(choose([Some(500), None], None), Some(500));
    assert_eq!(choose([Some(500), Some(14)], Some(500)), Some(14));
}

#[test]
fn peers_that_send_bad_data_are_banned() {
    let evil = FakeHost { is_evil: true, ..FakeHost::seed() };
    let mut network = Network::new(vec![evil, FakeHost::new(), FakeHost::seed()]);
    network.connect(1, 0).expect("welcome");
    network.run(30);
    assert_eq!(network.nodes[1].swarm.peer_count(), 0);
    let evil = address(0);
    let node = &mut network.nodes[1];
    assert!(node.swarm.find_known(evil).expect("known").is_banned);
    let is_corrupt = |traffic: &&Traffic| matches!(traffic, Traffic::Corrupt(_));
    assert!(node.host.traffic.iter().filter(is_corrupt).count() >= usize::from(MAX_STRIKES));

    // A banned peer is not welcome when it connects to us, once it tells its port.
    network.connect(1, 2).expect("welcome");
    network.run(60);
    assert!(network.has_everything(1));
}

#[test]
fn banned_peers_cannot_come_back() {
    let mut network = Network::new(vec![FakeHost::new(), FakeHost::new()]);
    network.with(0, |swarm, cx| {
        swarm.add_peers(&[Pex::new(address(1))], PeerFrom::Tracker, cx);
        swarm.find_known(address(1)).expect("known").is_banned = true;
    });
    let link = network.connect(1, 0).expect("not recognized yet");
    network.with(0, |swarm, cx| swarm.on_port(link, address(1).port, cx));
    assert_eq!(network.nodes[0].swarm.peer_count(), 0);
    assert!(network.nodes[0].effects.contains(&Effect::Close(link)));
}

#[test]
fn peers_introduce_each_other() {
    let mut network = Network::new(vec![FakeHost::new(), FakeHost::new(), FakeHost::new()]);
    let to_first = network.connect(0, 1).expect("welcome");
    network.connect(0, 2).expect("welcome");
    network.run(1);
    // Node 1 did not hear of node 2 when it connected, so it takes another round.
    network.run(91);
    assert!(network.nodes[1].swarm.find_known(address(2)).is_some());

    // A failed attempt makes the node that knows both help.
    network.with(1, |swarm, cx| {
        assert_eq!(swarm.begin_connecting(address(2), cx), Some(true));
        swarm.on_connecting_failed(address(2), false, cx);
    });
    network.settle();
    assert!(network.nodes[1].effects.contains(&Effect::Connect(address(2))));
    // The other one is told the address that was seen.
    let seen = network.nodes[0].swarm.connection(to_first).expect("connected").origin.address;
    assert!(network.nodes[2].effects.contains(&Effect::Connect(seen)));
}

#[test]
fn two_connections_to_one_peer_become_one() {
    for this_is_better in [false, true] {
        let mut network = Network::new(vec![FakeHost::new(), FakeHost::new()]);
        let outgoing = network.connect(0, 1).expect("welcome");
        let incoming = network.connect(1, 0).expect("not recognized yet");
        assert_eq!(network.nodes[0].swarm.peer_count(), 2);
        let better = if this_is_better { incoming } else { outgoing };
        network.with(0, |swarm, cx| {
            let id = swarm.peers[&better].known;
            swarm.known.get_mut(&id).expect("known").on_piece_data(cx.now.seconds);
            swarm.on_port(incoming, address(1).port, cx);
        });
        let swarm = &mut network.nodes[0].swarm;
        assert_eq!(swarm.links().collect::<Vec<_>>(), [better]);
        assert_eq!((swarm.known.len(), swarm.pool.len()), (1, 1));
        assert!(swarm.find_known(address(1)).expect("known").is_connected());
    }
}

#[test]
fn limits_are_respected() {
    let mut hosts: Vec<_> = (0..6).map(|_| FakeHost::new()).collect();
    hosts[0].peer_limit = 4;
    let mut network = Network::new(hosts);
    let links: Vec<_> = (1..6).filter_map(|index| network.connect(index, 0)).collect();
    assert_eq!(links.len(), 4);

    let active = links[2];
    network.with(0, |swarm, cx| {
        let id = swarm.peers[&active].known;
        swarm.known.get_mut(&id).expect("known").on_piece_data(cx.now.seconds);
        cx.host.peer_limit = 1;
        swarm.close_useless(cx);
    });
    assert_eq!(network.nodes[0].swarm.links().collect::<Vec<_>>(), [active]);
}

#[test]
fn idle_connections_are_closed() {
    // With one of fifty possible peers, idle ones may stay for nearly five minutes.
    for (is_seed, limit) in [(false, 295), (true, 30)] {
        let new = if is_seed { FakeHost::seed } else { FakeHost::new };
        let mut network = Network::new(vec![new(), new()]);
        network.connect(0, 1).expect("welcome");
        network.run(limit - 1);
        assert_eq!(network.nodes[0].swarm.peer_count(), 1, "{is_seed}");
        network.run(2);
        assert_eq!(network.nodes[0].swarm.peer_count(), 0, "{is_seed}");
    }
}

#[test]
fn few_peers_are_unchoked() {
    let mut hosts = vec![FakeHost::seed()];
    hosts[0].upload_slots = 2;
    hosts.extend((0..6).map(|_| FakeHost::new()));
    let mut network = Network::new(hosts);
    let links: Vec<_> = (1..7).map(|index| network.connect(index, 0).expect("welcome")).collect();
    network.settle();
    for link in &links {
        let peer = network.nodes[0].swarm.peers.get_mut(link).expect("connected");
        let mut message = Vec::new();
        crate::messages::Message::Interested.encode(&mut message);
        peer.connection.stream.receive(&message);
        network.with(0, |swarm, cx| swarm.on_received(*link, cx));
    }
    let unchoked = |network: &Network| -> Vec<LinkId> {
        let swarm = &network.nodes[0].swarm;
        let is_unchoked = |link: &LinkId| !swarm.peers[link].connection.peer_is_choked();
        swarm.links().filter(is_unchoked).collect()
    };
    let rechoke = |network: &mut Network, fastest: usize| {
        network.now.seconds += 10;
        network.now.ms += 10_000;
        let node = network.nodes[0].swarm.peers[&links[fastest]].node;
        let ms = network.now.ms;
        network.nodes[0].bandwidth.consume_piece_data(node, Direction::Up, 100_000, ms);
        network.with(0, |swarm, cx| swarm.rechoke(cx));
    };
    rechoke(&mut network, 3);
    // Two have slots, and another one gets a chance.
    let first = unchoked(&network);
    assert_eq!(first.len(), 3);
    assert!(first.contains(&links[3]));
    let optimistic = network.nodes[0].swarm.optimistic.expect("chosen");
    for _ in 0..4 {
        rechoke(&mut network, 3);
        assert_eq!(network.nodes[0].swarm.optimistic, Some(optimistic));
        assert!(unchoked(&network).contains(&optimistic));
    }

    // Without spare bandwidth, nobody new is unchoked.
    network.with(0, |swarm, cx| {
        let limit = Speed::new(1, Scale::Kilo);
        cx.bandwidth.set_limit(swarm.node(), Direction::Up, Some(limit));
        cx.bandwidth.consume(swarm.node(), Direction::Up, 1_000_000, cx.now.ms + 10_000);
    });
    let before: BTreeSet<_> = unchoked(&network).into_iter().collect();
    rechoke(&mut network, 0);
    assert!(unchoked(&network).into_iter().all(|link| before.contains(&link)));
}

#[test]
fn promising_peers_are_tried_first() {
    let mut network = Network::new(vec![FakeHost::new()]);
    let peers = [10, 11, 12, 13, 14].map(|index| Pex::new(address(index)));
    let order = network.with(0, |swarm, cx| {
        swarm.add_peers(&peers[..4], PeerFrom::Pex, cx);
        swarm.add_peers(&peers[4..], PeerFrom::Tracker, cx);
        let now = cx.now.seconds;
        swarm.find_known(address(10)).expect("known").on_fruitless();
        swarm.find_known(address(11)).expect("known").on_attempt(now - 1000);
        swarm.find_known(address(12)).expect("known").is_connectable = Some(true);
        swarm.find_known(address(13)).expect("known").is_banned = true;
        let mut candidates = swarm.candidates(Priority::Normal, true, cx);
        candidates.sort_by_key(|candidate| candidate.score);
        candidates.iter().map(|candidate| candidate.address).collect::<Vec<_>>()
    });
    assert_eq!(order, [12, 14, 11, 10].map(address));
}

#[test]
fn useless_peers_are_forgotten() {
    let mut host = FakeHost::new();
    host.peer_limit = 2;
    host.blocked = Some(address(20).address);
    let mut network = Network::new(vec![host, FakeHost::new()]);
    network.connect(0, 1).expect("welcome");
    network.with(0, |swarm, cx| {
        let peers: Vec<_> = (5..=20).map(|index| Pex::new(address(index))).collect();
        assert_eq!(swarm.add_peers(&peers, PeerFrom::Pex, cx), 15);
        swarm.find_known(address(7)).expect("known").on_piece_data(cx.now.seconds);
        swarm.prune(cx);
        assert_eq!((swarm.pool.len(), swarm.known.len()), (6, 6));
        assert!(swarm.find_known(address(1)).is_some());
        assert!(swarm.find_known(address(7)).is_some());
        assert_eq!(swarm.useful_peers(AddressFamily::V4, 100, false).len(), 6);
        assert_eq!(swarm.useful_peers(AddressFamily::V6, 100, false), []);
    });
}

#[test]
fn blocked_peers_are_disconnected() {
    let mut network = Network::new(vec![FakeHost::new(), FakeHost::new()]);
    network.connect(0, 1).expect("welcome");
    network.with(0, |swarm, cx| {
        cx.host.blocked = Some(address(1).address);
        swarm.on_blocklists_changed(cx);
        assert_eq!(swarm.peer_count(), 0);
        cx.now.seconds += 100_000;
        assert!(swarm.candidates(Priority::Normal, false, cx).is_empty());
    });
}

#[test]
fn web_seeds_complete_a_torrent() {
    let mut host = FakeHost::new();
    host.webseeds = vec!["http://x/test".to_owned()];
    let mut network = Network::new(vec![host]);
    network.with(0, |swarm, cx| swarm.pulse_webseeds(cx));
    let mut count = 0;
    while let Some(effect) = network.nodes[0].effects.pop() {
        let Effect::Fetch(id, fetch) = effect else {
            continue;
        };
        count += 1;
        // The first answers are errors.
        let range = *fetch.range.start() as usize..=*fetch.range.end() as usize;
        let (status, body) =
            if count <= 2 { (500, &b"x"[..]) } else { (PARTIAL_CONTENT, &contents()[range]) };
        network.with(0, |swarm, cx| {
            swarm.on_webseed_data(id, body.len(), cx);
            swarm.on_fetched(id, fetch.task, status, body, cx);
            swarm.pulse_webseeds(cx);
        });
    }
    assert!(network.has_everything(0));
    // This is not reported to trackers, as no peer has uploaded it.
    let is_verified = |traffic: &Traffic| matches!(traffic, Traffic::Verified(_));
    assert!(!network.nodes[0].host.traffic.iter().any(is_verified));
    let speed = network.nodes[0].swarm.webseed_views(&network.nodes[0].bandwidth, network.now);
    assert!(!speed[0].speed.is_zero());
}

#[test]
fn the_user_sees_the_state_of_peers() {
    let mut network = Network::new(vec![FakeHost::seed(), FakeHost::new()]);
    network.connect(1, 0).expect("welcome");
    network.run(1);
    let views = network.with(1, |swarm, cx| swarm.peer_views(cx));
    assert_eq!(views[0].flags, "h");
    assert!(views[0].is_seed);
    let counts = network.with(0, |swarm, cx| swarm.counts(cx));
    assert_eq!(counts.connected, BTreeMap::from([(PeerFrom::Incoming, 1)]));
    assert_eq!(counts.known, BTreeMap::new());
    assert_eq!(network.nodes[1].swarm.availability(3), 1);
    assert!(network.nodes[1].swarm.available_pieces(PIECE_COUNT).has_all());
}

#[test]
fn stopping_leaves_nothing_behind() {
    let mut network = Network::new(vec![FakeHost::seed(), FakeHost::new()]);
    network.connect(1, 0).expect("welcome");
    network.with(0, |swarm, cx| swarm.stop(cx));
    let swarm = &network.nodes[0].swarm;
    assert_eq!((swarm.peers.len(), swarm.known.len()), (0, 0));
    assert_eq!(network.connect(1, 0), None);
}
