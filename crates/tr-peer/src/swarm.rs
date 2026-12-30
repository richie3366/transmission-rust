//! All peers of one torrent: whom to know, to download from and to upload to.
//!
//! This performs no I/O. The owner of the sockets passes data in, sends what connections have in
//! their streams, and carries out the [`Effect`]s.

use std::cmp::{Ordering, Reverse};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::net::IpAddr;
use std::ops::Range;

use tr_base::bitfield::Bitfield;
use tr_base::block_info::BlockInfo;
use tr_base::net::{AddressFamily, Pex, SocketAddress};
use tr_base::types::{
    BlockIndex, ByteIndex, PeerFrom, PieceIndex, Priority, Sha1Digest, Timestamp,
};
use tr_base::values::Speed;
use tr_crypto::random;

use crate::bandwidth::{Bandwidth, Direction, NodeId};
use crate::connection::{self, Connection, Event, Origin};
use crate::extensions::{Handshake, HolepunchError, HolepunchMessage, MAX_PEX_PEERS};
use crate::handshake::Connected;
use crate::introducers::Introducers;
use crate::known_peer::{End, KnownPeer, flags};
use crate::messages::BlockRequest;
use crate::metadata::{self, MetadataDownload};
use crate::stream::Sent;
use crate::webseed::{self, Fetch, FilePosition, TaskId, Webseed};
use crate::wishlist::{self, Wishlist};

/// A peer that took part in this many bad pieces is banned.
const MAX_STRIKES: u8 = 5;
/// An optimistic unchoke lasts for this many calls of [`Swarm::rechoke`].
const OPTIMISTIC_ROUNDS: u8 = 4;

/// Seconds that two seeds stay connected, so that they can exchange peers.
const SEED_IDLE_LIMIT: Timestamp = 30;
/// Seconds without piece data before a connection is closed, if there are many or few of them.
const MIN_IDLE_LIMIT: Timestamp = 60;
const MAX_IDLE_LIMIT: Timestamp = 5 * 60;

/// How many peers to remember for each one that may be connected.
const KNOWN_PEERS_FACTOR: usize = 3;

/// One moment on both clocks.
#[derive(Clone, Copy, Debug, Default)]
pub struct Now {
    /// Unix time.
    pub seconds: Timestamp,
    /// Never goes back. The start does not matter.
    pub ms: u64,
}

/// Transferred torrent data.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Traffic {
    Uploaded(usize),
    Downloaded(usize),
    /// A complete piece that came from peers. Web seeds do not count.
    Verified(u32),
    /// A complete piece with bad contents.
    Corrupt(u32),
}

/// The result of checking a piece after its last block has arrived.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CheckedPiece {
    pub piece: PieceIndex,
    pub is_good: bool,
}

/// The torrent of a swarm, and the parts of the program that it needs.
pub trait Host: connection::Torrent {
    fn info_hash(&self) -> Sha1Digest;
    fn priority(&self, piece: PieceIndex) -> Priority;
    /// The piece to start with if pieces should be downloaded in order. This only happens while
    /// a connected peer or a working web seed has all of them.
    fn sequential_from(&self) -> Option<PieceIndex>;
    fn can_upload(&self) -> bool;
    /// The lowest limit that applies to this torrent.
    fn download_limit(&self) -> Option<Speed>;
    fn peer_limit(&self) -> usize;
    /// To how many peers to upload at once.
    fn upload_slots(&self) -> usize;

    /// Our public address, if it is known.
    fn own_address(&self, family: AddressFamily) -> Option<IpAddr>;
    /// The port that others can connect to.
    fn own_port(&self) -> u16;
    fn is_own_address(&self, address: SocketAddress) -> bool;
    fn is_blocked(&self, address: IpAddr) -> bool;

    fn webseeds(&self) -> Vec<String>;
    fn file_position(&self, byte: ByteIndex) -> Option<FilePosition>;
    /// The part of the torrent file that peers can ask for.
    fn info_dict(&self) -> Option<Vec<u8>>;
    /// Takes the torrent's description from peers. Returns whether it is the right one.
    fn receive_info_dict(&mut self, info_dict: &[u8]) -> bool;

    /// Whether the files can be read and written now. They cannot while they are moved.
    fn can_use_files(&self) -> bool;
    /// Whether the disk keeps up with what arrives.
    fn accepts_data(&self) -> bool;
    /// Begins to read a part of a piece that we have. The result goes to
    /// [`Swarm::on_block_read`].
    fn read_block(&mut self, link: LinkId, request: BlockRequest);
    /// Begins to store a block. [`Swarm::on_block_stored`] is called afterwards. Returns `false`
    /// if this is impossible now.
    fn store_block(&mut self, block: BlockIndex, data: Vec<u8>) -> bool;
    fn on_traffic(&mut self, traffic: Traffic);
}

/// What the methods of [`Swarm`] work with.
pub struct Context<'a, H> {
    pub host: &'a mut H,
    pub bandwidth: &'a mut Bandwidth,
    pub now: Now,
}

/// Identifies a connection in the whole program.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LinkId(pub u64);

/// A connection that has finished its handshake.
pub struct NewConnection {
    pub link: LinkId,
    /// Its place in the bandwidth tree. The swarm moves it below the torrent.
    pub node: NodeId,
    pub origin: Origin,
    pub connected: Connected,
    /// What the handshake has received too much.
    pub input: Vec<u8>,
    /// What the handshake has not sent yet.
    pub output: Vec<u8>,
    /// Our port, if we take part in the DHT.
    pub dht_port: Option<u16>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct WebseedId(u64);

#[derive(Debug, PartialEq, Eq)]
pub enum Effect {
    /// Close the socket.
    Close(LinkId),
    /// Connect to this address with uTP now. It is trying to reach us at the same time.
    Connect(SocketAddress),
    /// Someone who takes part in the DHT.
    DhtNode(SocketAddress),
    Fetch(WebseedId, Fetch),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct KnownId(u64);

/// Tracks who has sent bad data.
#[derive(Default)]
struct Suspect {
    pieces: BTreeSet<PieceIndex>,
    strikes: u8,
}

struct Peer {
    connection: Connection,
    node: NodeId,
    known: KnownId,
    suspect: Suspect,
    metadata_size: Option<i64>,
}

struct WebPeer {
    webseed: Webseed,
    node: NodeId,
    suspect: Suspect,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Source {
    Peer(LinkId),
    Webseed(WebseedId),
}

/// A peer that we could connect to. The lowest score is the best.
#[derive(Clone, Copy, Debug)]
pub struct Candidate {
    pub address: SocketAddress,
    pub score: Score,
}

/// In this order: is fruitless, last attempt, torrent has low priority, torrent runs for long,
/// torrent is done, peer may be unreachable, peer only uploads, source, random.
pub type Score = (bool, Timestamp, Reverse<Priority>, bool, bool, bool, bool, PeerFrom, u8);

/// Counts for the user interface.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    pub connected: BTreeMap<PeerFrom, usize>,
    pub known: BTreeMap<PeerFrom, usize>,
    pub uploading_to: usize,
    pub downloading_from: usize,
    pub active_webseeds: usize,
}

/// A connected peer, as shown to the user.
#[derive(Clone, Debug)]
pub struct PeerView {
    pub address: SocketAddress,
    pub peer_id: tr_base::types::PeerId,
    pub client: String,
    pub from: PeerFrom,
    pub progress: f32,
    pub is_encrypted: bool,
    pub is_incoming: bool,
    pub is_utp: bool,
    pub is_seed: bool,
    pub is_downloading_from: bool,
    pub is_uploading_to: bool,
    pub supports_holepunch: bool,
    pub we_are_choked: bool,
    pub we_are_interested: bool,
    pub peer_is_choked: bool,
    pub peer_is_interested: bool,
    pub rate_to_us: Speed,
    pub rate_to_peer: Speed,
    /// Requests that wait for an answer.
    pub requests_to_peer: usize,
    pub requests_to_us: usize,
    /// These count the last minute.
    pub blocks_to_us: usize,
    pub blocks_to_peer: usize,
    pub bytes_to_us: usize,
    pub bytes_to_peer: usize,
    pub cancels_to_us: usize,
    pub cancels_to_peer: usize,
    /// The state as letters, such as `TDE`.
    pub flags: String,
}

#[derive(Clone, Debug)]
pub struct WebseedView {
    pub url: String,
    pub is_downloading: bool,
    pub speed: Speed,
}

pub struct Swarm {
    /// The place of the torrent in the bandwidth tree.
    node: NodeId,
    is_running: bool,
    last_id: u64,
    known: HashMap<KnownId, KnownPeer>,
    /// The peers that we could connect to. Those that have connected to us are missing here
    /// until they tell their port.
    pool: HashMap<SocketAddress, KnownId>,
    peers: BTreeMap<LinkId, Peer>,
    webseeds: Vec<(WebseedId, WebPeer)>,
    /// `None` unless we want something.
    wishlist: Option<Wishlist>,
    /// A peer that may prove itself without having sent us anything.
    optimistic: Option<LinkId>,
    optimistic_rounds: u8,
    introducers: Introducers,
    metadata: Option<(i64, MetadataDownload)>,
    effects: VecDeque<Effect>,
}

/// Connects the wishlist with the rest.
struct WishlistSource<'a, H> {
    host: &'a H,
    info: BlockInfo,
    peers: &'a BTreeMap<LinkId, Peer>,
    webseeds: &'a [(WebseedId, WebPeer)],
}

impl<H: Host> wishlist::Source for WishlistSource<'_, H> {
    fn piece_count(&self) -> PieceIndex {
        self.info.piece_count()
    }
    fn block_span(&self, piece: PieceIndex) -> Range<BlockIndex> {
        self.info.block_span_for_piece(piece)
    }
    fn has_block(&self, block: BlockIndex) -> bool {
        self.host.has_block(block)
    }
    fn has_piece(&self, piece: PieceIndex) -> bool {
        self.info.block_span_for_piece(piece).all(|block| self.host.has_block(block))
    }
    fn wants_piece(&self, piece: PieceIndex) -> bool {
        self.host.wants_piece(piece)
    }
    fn priority(&self, piece: PieceIndex) -> Priority {
        self.host.priority(piece)
    }
    fn replication(&self, piece: PieceIndex) -> usize {
        let has_piece = |peer: &&Peer| peer.connection.pieces().test(piece as usize);
        self.peers.values().filter(has_piece).count() + self.webseeds.len()
    }
    fn sequential_from(&self) -> Option<PieceIndex> {
        // Without a complete source, rare pieces have to spread first, or they may get lost.
        let is_complete = |peer: &Peer| peer.connection.pieces().has_all();
        let is_working = |(_, webseed): &(WebseedId, WebPeer)| webseed.webseed.is_working();
        let has_source =
            || self.peers.values().any(is_complete) || self.webseeds.iter().any(is_working);
        self.host.sequential_from().filter(|_| has_source())
    }
}

struct WebseedTorrent<'a, H> {
    host: &'a H,
    info: BlockInfo,
}

impl<H: Host> webseed::Torrent for WebseedTorrent<'_, H> {
    fn block_info(&self) -> &BlockInfo {
        &self.info
    }
    fn has_block(&self, block: BlockIndex) -> bool {
        self.host.has_block(block)
    }
    fn file_position(&self, byte: ByteIndex) -> Option<FilePosition> {
        self.host.file_position(byte)
    }
}

fn random_byte() -> u8 {
    let [byte] = random::bytes();
    byte
}

/// Creates a [`WishlistSource`] while other fields of the swarm are borrowed.
macro_rules! wishlist_source {
    ($swarm:ident, $cx:ident, $info:expr) => {
        &WishlistSource {
            host: &*$cx.host,
            info: $info,
            peers: &$swarm.peers,
            webseeds: &$swarm.webseeds,
        }
    };
}

impl Swarm {
    #[must_use]
    pub fn new(node: NodeId) -> Self {
        Self {
            node,
            is_running: false,
            last_id: 0,
            known: HashMap::new(),
            pool: HashMap::new(),
            peers: BTreeMap::new(),
            webseeds: Vec::new(),
            wishlist: None,
            optimistic: None,
            optimistic_rounds: 0,
            introducers: Introducers::default(),
            metadata: None,
            effects: VecDeque::new(),
        }
    }

    fn new_id(&mut self) -> u64 {
        self.last_id += 1;
        self.last_id
    }

    /// The next thing for the owner to do.
    pub fn next_effect(&mut self) -> Option<Effect> {
        self.effects.pop_front()
    }

    #[must_use]
    pub fn is_running(&self) -> bool {
        self.is_running
    }

    #[must_use]
    pub fn node(&self) -> NodeId {
        self.node
    }

    #[must_use]
    pub fn peer_count(&self) -> usize {
        self.peers.len()
    }

    pub fn links(&self) -> impl Iterator<Item = LinkId> {
        self.peers.keys().copied()
    }

    #[must_use]
    pub fn connection(&self, link: LinkId) -> Option<&Connection> {
        self.peers.get(&link).map(|peer| &peer.connection)
    }

    /// For the owner of the socket, to transfer data.
    pub fn connection_mut(&mut self, link: LinkId) -> Option<&mut Connection> {
        self.peers.get_mut(&link).map(|peer| &mut peer.connection)
    }

    // --- Changes of the torrent

    pub fn start(&mut self, cx: &mut Context<impl Host>) {
        self.is_running = true;
        self.rebuild_webseeds(cx);
        self.on_wanted_changed(cx);
    }

    pub fn stop(&mut self, cx: &mut Context<impl Host>) {
        self.is_running = false;
        for link in self.links().collect::<Vec<_>>() {
            self.remove_peer(link, End::Other, cx);
        }
        self.remove_webseeds(cx);
        self.wishlist = None;
        self.metadata = None;
        self.optimistic = None;
        for known in self.known.values_mut() {
            known.is_connecting = false;
        }
    }

    /// Call this when the torrent wants other pieces than before.
    pub fn on_wanted_changed(&mut self, cx: &mut Context<impl Host>) {
        let info = cx.host.block_info().copied();
        let Some(info) = info.filter(|_| self.is_running && !cx.host.is_done()) else {
            self.on_nothing_wanted(cx);
            return;
        };
        let source = wishlist_source!(self, cx, info);
        match &mut self.wishlist {
            Some(wishlist) => wishlist.on_wanted_changed(source),
            none => *none = Some(Wishlist::new(source)),
        }
    }

    pub fn on_priority_changed(&mut self, cx: &mut Context<impl Host>) {
        if let (Some(wishlist), Some(&info)) = (&mut self.wishlist, cx.host.block_info()) {
            wishlist.on_priority_changed(wishlist_source!(self, cx, info));
        }
    }

    pub fn on_sequential_changed(&mut self, cx: &mut Context<impl Host>) {
        if let (Some(wishlist), Some(&info)) = (&mut self.wishlist, cx.host.block_info()) {
            wishlist.on_sequential_changed(wishlist_source!(self, cx, info));
        }
    }

    /// Call this when a peer was removed or has other pieces than before, or when a web seed has
    /// answered.
    fn on_peers_changed(&mut self, cx: &mut Context<impl Host>) {
        if let (Some(wishlist), Some(&info)) = (&mut self.wishlist, cx.host.block_info()) {
            wishlist.on_peers_changed(wishlist_source!(self, cx, info));
        }
    }

    fn on_nothing_wanted(&mut self, cx: &mut Context<impl Host>) {
        self.wishlist = None;
        for peer in self.peers.values_mut() {
            peer.connection.set_interested(false, cx.now.seconds);
        }
    }

    /// Call this when the torrent has got its description, unless it came from this swarm.
    pub fn on_description(&mut self, cx: &mut Context<impl Host>) {
        self.metadata = None;
        for peer in self.peers.values_mut() {
            peer.connection.on_description(&*cx.host);
            if let Some(known) = self.known.get_mut(&peer.known) {
                known.is_seed = peer.connection.pieces().has_all();
            }
        }
        if self.is_running {
            self.rebuild_webseeds(cx);
            self.on_wanted_changed(cx);
            self.update_interest(cx);
        }
    }

    /// Call this when the blocklists have changed.
    pub fn on_blocklists_changed(&mut self, cx: &mut Context<impl Host>) {
        for known in self.known.values_mut() {
            known.is_blocked = cx.host.is_blocked(known.address().address);
        }
        let is_blocked = |peer: &Peer| self.known.get(&peer.known).is_some_and(|k| k.is_blocked);
        let blocked = self.peers.iter().filter(|(_, peer)| is_blocked(peer));
        for link in blocked.map(|(link, _)| *link).collect::<Vec<_>>() {
            self.remove_peer(link, End::Dropped, cx);
        }
    }

    /// Marks all peers as seeds, because the tracker says that there is nobody else.
    pub fn on_all_upload_only(&mut self) {
        for id in self.pool.values() {
            if let Some(known) = self.known.get_mut(id) {
                known.set_upload_only(true);
            }
        }
    }

    // --- Known peers

    fn find_known(&mut self, address: SocketAddress) -> Option<&mut KnownPeer> {
        self.known.get_mut(self.pool.get(&address)?)
    }

    fn own_socket_address(host: &impl Host, family: AddressFamily) -> Option<SocketAddress> {
        host.own_address(family).map(|address| SocketAddress::new(address, host.own_port()))
    }

    /// Adds peers that we have heard of. Returns how many were usable.
    pub fn add_peers(
        &mut self,
        peers: &[Pex],
        from: PeerFrom,
        cx: &mut Context<impl Host>,
    ) -> usize {
        let mut count = 0;
        for peer in peers {
            let address = peer.socket_address;
            if address.is_valid_for_peers(from) && !cx.host.is_blocked(address.address) {
                self.add_known(address, peer.flags, from, cx);
                count += 1;
            }
        }
        count
    }

    fn add_known(
        &mut self,
        address: SocketAddress,
        flags: u8,
        from: PeerFrom,
        cx: &mut Context<impl Host>,
    ) -> &mut KnownPeer {
        let new_id = KnownId(self.new_id());
        let id = *self.pool.entry(address).or_insert(new_id);
        let known = self.known.entry(id).or_insert_with(|| {
            let own = Self::own_socket_address(cx.host, address.family());
            KnownPeer::new(address, from, own)
        });
        known.found_by(from);
        known.add_flags(flags);
        known
    }

    /// Forgets the least useful peers if there are too many.
    pub fn prune(&mut self, cx: &mut Context<impl Host>) {
        let factor = if cx.host.is_done() { 1 } else { KNOWN_PEERS_FACTOR };
        let max = cx.host.peer_limit() * factor;
        if self.pool.len() <= max {
            return;
        }
        let now = cx.now.seconds;
        let mut peers: Vec<(SocketAddress, KnownId)> =
            self.pool.iter().map(|(address, id)| (*address, *id)).collect();
        peers.sort_by(|(_, a), (_, b)| {
            let (a, b) = (&self.known[a], &self.known[b]);
            let key = |peer: &KnownPeer| (!peer.is_in_use(), peer.is_inactive(now));
            key(a).cmp(&key(b)).then_with(|| a.compare_usefulness(b))
        });
        for (address, id) in peers.into_iter().skip(max) {
            if !self.known[&id].is_in_use() {
                self.pool.remove(&address);
                self.known.remove(&id);
            }
        }
    }

    /// The most useful peers, in order of their addresses. They are meant for others who want
    /// to join the torrent, and for the next start of the program.
    #[must_use]
    pub fn useful_peers(&self, family: AddressFamily, max: usize, we_are_done: bool) -> Vec<Pex> {
        let is_useful = |known: &&KnownPeer| {
            !(we_are_done && known.is_upload_only()) && !known.is_blocked && !known.is_banned
        };
        let peers = self.pool.values().filter_map(|id| self.known.get(id)).filter(is_useful);
        Self::best(peers, family, max).into_iter().collect()
    }

    fn connected_peers(&self, family: AddressFamily) -> BTreeSet<Pex> {
        let peers = self.peers.values().filter_map(|peer| self.known.get(&peer.known));
        Self::best(peers.filter(|known| known.address().port != 0), family, MAX_PEX_PEERS)
    }

    fn best<'a>(
        peers: impl Iterator<Item = &'a KnownPeer>,
        family: AddressFamily,
        max: usize,
    ) -> BTreeSet<Pex> {
        let mut peers: Vec<_> = peers.filter(|known| known.address().family() == family).collect();
        peers.sort_by(|a, b| a.compare_usefulness(b));
        peers
            .into_iter()
            .take(max)
            .map(|known| Pex { socket_address: known.address(), flags: known.flags() })
            .collect()
    }

    // --- Connecting

    /// Lists the peers that we could connect to.
    pub fn candidates(
        &self,
        priority: Priority,
        has_started_recently: bool,
        cx: &Context<impl Host>,
    ) -> Vec<Candidate> {
        let is_done = cx.host.is_done();
        let wants_seeds = !is_done || cx.host.allows_pex();
        let has_enough = self.peers.len() >= cx.host.peer_limit()
            || (is_done && cx.bandwidth.is_maxed_out(self.node, Direction::Up, cx.now.ms));
        if !self.is_running || has_enough {
            return Vec::new();
        }
        let is_candidate = |known: &&KnownPeer| {
            (wants_seeds || !known.is_upload_only())
                && !known.is_in_use()
                && known.can_reconnect(cx.now.seconds)
                && !known.is_blocked
                && !known.is_banned
        };
        self.pool
            .values()
            .filter_map(|id| self.known.get(id))
            .filter(is_candidate)
            .map(|known| Candidate {
                address: known.address(),
                score: (
                    known.is_fruitless(),
                    known.attempted_at(),
                    Reverse(priority),
                    !has_started_recently,
                    is_done,
                    known.is_connectable != Some(true),
                    known.is_upload_only(),
                    known.from_best(),
                    random_byte(),
                ),
            })
            .collect()
    }

    /// Prepares to connect to a candidate. Returns whether to try uTP, or `None` if the peer
    /// should not be connected in the usual way now.
    pub fn begin_connecting(
        &mut self,
        address: SocketAddress,
        cx: &mut Context<impl Host>,
    ) -> Option<bool> {
        let known = self.find_known(address).filter(|known| !known.is_in_use())?;
        if known.is_holepunch_attempt() {
            // Another kind of connection would not open the way through the router.
            self.connect_through_hole(address, cx);
            return None;
        }
        known.is_connecting = true;
        known.on_attempt(cx.now.seconds);
        Some(known.supports_utp.unwrap_or(true))
    }

    /// Remembers that a peer has not answered over uTP.
    pub fn on_utp_failed(&mut self, address: SocketAddress) {
        if let Some(known) = self.find_known(address)
            && !known.is_holepunch_attempt()
        {
            known.supports_utp = Some(false);
        }
    }

    /// Takes a connection after its handshake. Returns whether it is welcome.
    pub fn add_connection(&mut self, new: NewConnection, cx: &mut Context<impl Host>) -> bool {
        let NewConnection { link, node, origin, connected, input, output, dht_port } = new;
        let id = if origin.is_incoming {
            // The port of an incoming connection is not one that we can connect to.
            let address = SocketAddress::new(origin.address.address, 0);
            let own = Self::own_socket_address(cx.host, address.family());
            let id = KnownId(self.new_id());
            self.known.insert(id, KnownPeer::new(address, PeerFrom::Incoming, own));
            id
        } else {
            let Some(id) = self.pool.get(&origin.address) else {
                return false;
            };
            *id
        };
        let is_full = self.peers.len() >= cx.host.peer_limit();
        let Some(known) = self.known.get_mut(&id) else {
            return false;
        };
        known.is_connecting = false;
        if !origin.is_incoming {
            known.is_connectable = Some(true);
        }
        if origin.is_utp {
            known.supports_utp = Some(true);
        }
        known.reset_holepunch_attempts();
        if !self.is_running || is_full || known.is_banned || known.is_connected() {
            self.forget_unreachable(id);
            return false;
        }
        known.on_connected(cx.now.seconds);

        cx.bandwidth.set_parent(node, Some(self.node));
        let now = cx.now.seconds;
        let connection =
            Connection::new(origin, connected, &input, &output, &*cx.host, dht_port, now);
        let suspect = Suspect::default();
        let peer = Peer { connection, node, known: id, suspect, metadata_size: None };
        self.peers.insert(link, peer);
        true
    }

    /// Call this when an outgoing connection has failed.
    pub fn on_connecting_failed(
        &mut self,
        address: SocketAddress,
        has_received: bool,
        cx: &mut Context<impl Host>,
    ) {
        let Some(known) = self.find_known(address) else {
            return;
        };
        known.is_connecting = false;
        let was_holepunch = known.is_holepunch_attempt();
        if !known.is_connected() {
            known.on_fruitless();
            // A failed hole punch does not tell whether the peer can be reached otherwise.
            if !was_holepunch && !has_received {
                known.is_connectable = Some(false);
            }
        }
        if was_holepunch {
            if !known.can_retry_holepunch() {
                known.reset_holepunch_attempts();
            }
            return;
        }
        // Whoever told us about the peer may be able to introduce us.
        if self.is_running
            && cx.host.allows_pex()
            && cx.host.allows_holepunch()
            && !cx.host.is_own_address(address)
            && let Some(introducer) = self.introducers.find(address, cx.now.seconds)
            && let Some(introducer) = self.find_link(introducer)
            && let Some(peer) = self.peers.get_mut(&introducer)
        {
            log::debug!("Asking {} to introduce {address}", peer.connection.origin.address);
            let message = HolepunchMessage::Rendezvous(address);
            peer.connection.send_holepunch(message, &*cx.host, cx.now.seconds);
        }
    }

    /// Finds a connection by its own address, or the one that its peer listens on.
    fn find_link(&self, address: SocketAddress) -> Option<LinkId> {
        let is_match = |peer: &Peer| {
            peer.connection.origin.address == address
                || self.known.get(&peer.known).is_some_and(|known| known.address() == address)
        };
        self.peers.iter().find(|(_, peer)| is_match(peer)).map(|(link, _)| *link)
    }

    /// Forgets a peer that is gone and that nobody can connect to.
    fn forget_unreachable(&mut self, id: KnownId) {
        let address = self.known.get(&id).map(KnownPeer::address);
        if address.and_then(|address| self.pool.get(&address)) != Some(&id) {
            self.known.remove(&id);
        }
    }

    /// Closes a connection.
    pub fn remove_peer(&mut self, link: LinkId, end: End, cx: &mut Context<impl Host>) {
        let Some(peer) = self.peers.remove(&link) else {
            return;
        };
        if let Some(wishlist) = &mut self.wishlist {
            wishlist.on_peer_gone(peer.connection.pieces());
            for block in peer.connection.requests() {
                wishlist.on_request_ended(block);
            }
        }
        self.on_peers_changed(cx);
        if let Some(known) = self.known.get_mut(&peer.known) {
            known.on_disconnected(end, cx.now.seconds);
        }
        self.forget_unreachable(peer.known);
        if self.optimistic == Some(link) {
            self.optimistic = None;
        }
        cx.bandwidth.remove(peer.node);
        self.effects.push_back(Effect::Close(link));
    }

    // --- Data

    /// Handles what the connection's stream has received.
    pub fn on_received(&mut self, link: LinkId, cx: &mut Context<impl Host>) {
        let mut piece_bytes = 0;
        while let Some(peer) = self.peers.get_mut(&link) {
            match peer.connection.receive(&*cx.host, cx.now.seconds) {
                Ok(Some(bytes)) => piece_bytes += bytes,
                Ok(None) => break,
                Err(error) => {
                    log::debug!("{}: {error}", peer.connection.origin.address);
                    self.remove_peer(link, End::Dropped, cx);
                    return;
                }
            }
            self.handle_events(link, cx);
        }
        if let Some(peer) = self.peers.get(&link)
            && piece_bytes > 0
        {
            let node = peer.node;
            cx.bandwidth.consume_piece_data(node, Direction::Down, piece_bytes, cx.now.ms);
            self.request_blocks(link, cx);
        }
        self.answer_requests(link, cx);
    }

    /// Records what was sent to a peer.
    pub fn on_sent(&mut self, link: LinkId, sent: Sent, cx: &mut Context<impl Host>) {
        let Some(peer) = self.peers.get_mut(&link).filter(|_| sent.piece_data > 0) else {
            return;
        };
        cx.bandwidth.consume_piece_data(peer.node, Direction::Up, sent.piece_data, cx.now.ms);
        peer.connection.counters.bytes_to_peer.add(cx.now.seconds, sent.piece_data);
        if let Some(known) = self.known.get_mut(&peer.known) {
            known.on_piece_data(cx.now.seconds);
        }
        cx.host.on_traffic(Traffic::Uploaded(sent.piece_data));
    }

    fn handle_events(&mut self, link: LinkId, cx: &mut Context<impl Host>) {
        while let Some(peer) = self.peers.get_mut(&link)
            && let Some(event) = peer.connection.next_event()
        {
            self.handle_event(link, event, cx);
        }
    }

    fn handle_event(&mut self, link: LinkId, event: Event, cx: &mut Context<impl Host>) {
        let Some(peer) = self.peers.get_mut(&link) else {
            return;
        };
        let Some(known) = self.known.get_mut(&peer.known) else {
            return;
        };
        let address = peer.connection.origin.address;
        match event {
            Event::Pieces(old) => {
                let pieces = peer.connection.pieces();
                known.is_seed = pieces.has_all();
                if let Some(wishlist) = &mut self.wishlist {
                    wishlist.on_peer_gone(&old);
                    wishlist.on_peer_pieces(pieces);
                }
                self.on_peers_changed(cx);
            }
            Event::GotPiece(piece) => {
                known.is_seed = peer.connection.pieces().has_all();
                if let Some(wishlist) = &mut self.wishlist {
                    wishlist.on_peer_got_piece(piece);
                }
                self.on_peers_changed(cx);
            }
            Event::WantsRequests => self.request_blocks(link, cx),
            Event::Rejected(block) | Event::TimedOut(block) => self.free_blocks([block]),
            Event::RequestsEnded(blocks) => self.free_blocks(blocks),
            Event::PieceData(len) => {
                known.on_piece_data(cx.now.seconds);
                cx.host.on_traffic(Traffic::Downloaded(len));
            }
            Event::Block { block, data } => self.on_block(Source::Peer(link), block, data, cx),
            Event::Handshake(handshake) => self.on_handshake(link, &handshake, cx),
            Event::DhtPort(port) => {
                let node = SocketAddress::new(address.address, port);
                self.effects.push_back(Effect::DhtNode(node));
            }
            Event::NewPeers(peers) => {
                self.add_peers(&peers, PeerFrom::Pex, cx);
                for peer in peers {
                    // Peers may advertise themselves.
                    if peer.socket_address.address != address.address {
                        self.introducers.record(peer.socket_address, address, cx.now.seconds);
                    }
                }
            }
            Event::Holepunch(message) => self.on_holepunch(link, message, cx),
            Event::MetadataPiece { piece, data } => self.on_metadata(piece, &data, cx),
        }
    }

    /// Lets other peers send these blocks.
    fn free_blocks(&mut self, blocks: impl IntoIterator<Item = BlockIndex>) {
        if let Some(wishlist) = &mut self.wishlist {
            for block in blocks {
                wishlist.on_request_ended(block);
            }
        }
    }

    fn request_blocks(&mut self, link: LinkId, cx: &mut Context<impl Host>) {
        let (Some(peer), Some(wishlist)) = (self.peers.get_mut(&link), &mut self.wishlist) else {
            return;
        };
        let speed = cx.bandwidth.piece_speed(peer.node, Direction::Down, cx.now.ms);
        let speed = cx.host.download_limit().map_or(speed, |limit| speed.min(limit));
        let count = peer.connection.wanted_request_count(&*cx.host, speed);
        let Some(info) = cx.host.block_info().filter(|_| count > 0) else {
            return;
        };
        let pieces = peer.connection.pieces();
        for blocks in wishlist.next(count, |piece| pieces.test(piece as usize)) {
            peer.connection.request(blocks.clone(), info, cx.now.seconds);
            wishlist.on_requested(blocks);
        }
    }

    fn on_block(
        &mut self,
        source: Source,
        block: BlockIndex,
        data: Vec<u8>,
        cx: &mut Context<impl Host>,
    ) {
        let Some(info) = cx.host.block_info().copied() else {
            return;
        };
        let pieces = info.block_loc(block).piece..=info.block_last_loc(block).piece;
        for (&link, peer) in &mut self.peers {
            if source == Source::Peer(link) {
                peer.suspect.pieces.extend(pieces.clone());
            } else {
                peer.connection.cancel(block, &info, cx.now.seconds);
            }
        }
        for (id, webseed) in &mut self.webseeds {
            if source == Source::Webseed(*id) {
                webseed.suspect.pieces.extend(pieces.clone());
            }
        }
        if let Some(wishlist) = &mut self.wishlist {
            wishlist.on_block_received(block);
        }
        if !cx.host.store_block(block, data) {
            self.free_blocks([block]);
        }
    }

    /// Call this when a block was stored, with the pieces that it has completed. The blocks of
    /// those that are bad must count as missing again.
    pub fn on_block_stored(&mut self, pieces: &[CheckedPiece], cx: &mut Context<impl Host>) {
        let Some(info) = cx.host.block_info().copied() else {
            return;
        };
        for checked in pieces {
            if checked.is_good {
                self.on_piece_completed(checked.piece, &info, cx);
            } else {
                self.on_bad_piece(checked.piece, &info, cx);
            }
        }
        if self.wishlist.is_some() && cx.host.is_done() {
            self.on_nothing_wanted(cx);
        }
    }

    fn on_piece_completed(
        &mut self,
        piece: PieceIndex,
        info: &BlockInfo,
        cx: &mut Context<impl Host>,
    ) {
        if let Some(wishlist) = &mut self.wishlist {
            wishlist.on_piece_completed(piece);
        }
        let mut came_from_peers = false;
        for peer in self.peers.values_mut() {
            peer.connection.send_have(piece, cx.now.seconds);
            came_from_peers |= peer.suspect.pieces.remove(&piece);
        }
        for (_, webseed) in &mut self.webseeds {
            webseed.suspect.pieces.remove(&piece);
        }
        if came_from_peers {
            cx.host.on_traffic(Traffic::Verified(info.piece_size(piece)));
        }
    }

    fn on_bad_piece(&mut self, piece: PieceIndex, info: &BlockInfo, cx: &mut Context<impl Host>) {
        cx.host.on_traffic(Traffic::Corrupt(info.piece_size(piece)));
        let is_bad = |suspect: &mut Suspect| {
            // The next attempt can be somebody else's fault.
            suspect.strikes += u8::from(suspect.pieces.remove(&piece));
            suspect.strikes >= MAX_STRIKES
        };
        let mut bad = Vec::new();
        for (&link, peer) in &mut self.peers {
            if is_bad(&mut peer.suspect) {
                bad.push(link);
                if let Some(known) = self.known.get_mut(&peer.known) {
                    known.is_banned = true;
                }
            }
        }
        for (_, webseed) in &mut self.webseeds {
            if is_bad(&mut webseed.suspect) {
                webseed.webseed.ban();
            }
        }
        if let Some(wishlist) = &mut self.wishlist {
            wishlist.on_bad_piece(wishlist_source!(self, cx, *info), piece);
        }
        for link in bad {
            log::debug!("Banning a peer that has sent too much bad data");
            self.remove_peer(link, End::Dropped, cx);
        }
        self.handle_webseed_events(cx);
    }

    // --- Uploading

    fn answer_requests(&mut self, link: LinkId, cx: &mut Context<impl Host>) {
        let Some(peer) = self.peers.get_mut(&link) else {
            return;
        };
        if peer.connection.has_metadata_requests()
            && let Some(info_dict) = cx.host.info_dict()
        {
            peer.connection.answer_metadata_requests(&info_dict, cx.now.seconds);
        }
        if !cx.host.can_use_files() {
            return;
        }
        let speed = cx.bandwidth.piece_speed(peer.node, Direction::Up, cx.now.ms);
        while let Some(request) = peer.connection.next_peer_request(speed) {
            if cx.host.has_piece(request.piece) {
                cx.host.read_block(link, request);
            } else {
                peer.connection.answer(request, None, cx.now.seconds);
            }
        }
    }

    /// Sends a block that was read. `data` is `None` if that has failed.
    pub fn on_block_read(
        &mut self,
        link: LinkId,
        request: BlockRequest,
        data: Option<&[u8]>,
        cx: &mut Context<impl Host>,
    ) {
        if let Some(peer) = self.peers.get_mut(&link) {
            peer.connection.answer(request, data, cx.now.seconds);
        }
    }

    // --- Extensions

    fn on_handshake(&mut self, link: LinkId, handshake: &Handshake, cx: &mut Context<impl Host>) {
        let Some(peer) = self.peers.get_mut(&link) else {
            return;
        };
        let is_incoming = peer.connection.origin.is_incoming;
        let Some(known) = self.known.get_mut(&peer.known) else {
            return;
        };
        known.prefers_encryption = handshake.prefers_encryption.or(known.prefers_encryption);
        let supports_holepunch = handshake.ids.holepunch != 0;
        known.supports_holepunch = Some(supports_holepunch);
        if supports_holepunch {
            known.supports_utp = Some(true);
        }
        if let Some(is_upload_only) = handshake.is_upload_only {
            known.set_upload_only(is_upload_only);
        }
        if let Some(address) = handshake.your_ip {
            known.set_own_address(Some(SocketAddress::new(address, cx.host.own_port())));
        }
        let wants_metadata = cx.host.block_info().is_none() && !cx.host.is_private();
        if wants_metadata && handshake.ids.metadata != 0 {
            peer.metadata_size =
                handshake.metadata_size.filter(|size| metadata::is_valid_size(*size));
            self.choose_metadata_size(None);
        }
        if let Some(port) = handshake.port {
            self.on_port(link, port, cx);
        }

        // The peer may be reachable at other addresses too.
        let id = self.peers.get(&link).map(|peer| peer.known);
        let known = id.and_then(|id| self.known.get(&id));
        if let Some(known) = known.filter(|_| is_incoming) {
            let (port, flags) = (known.address().port, known.flags());
            let v4 = handshake.ipv4.map(IpAddr::V4);
            let v6 = handshake.ipv6.map(IpAddr::V6);
            let peers = [v4, v6]
                .into_iter()
                .flatten()
                .map(|address| Pex { socket_address: SocketAddress::new(address, port), flags });
            self.add_peers(&peers.collect::<Vec<_>>(), PeerFrom::Ltep, cx);
        }
    }

    /// Takes the port that a peer listens on.
    fn on_port(&mut self, link: LinkId, port: u16, cx: &mut Context<impl Host>) {
        let Some(id) = self.peers.get(&link).map(|peer| peer.known) else {
            return;
        };
        let Some(known) = self.known.get(&id).filter(|known| known.address().port != port) else {
            return;
        };
        let old = known.address();
        let new = SocketAddress::new(old.address, port);

        // We may know the peer already, and even have another connection to it.
        if let Some(&other_id) = self.pool.get(&new)
            && let Some(other) = self.known.get(&other_id).cloned()
        {
            if other.is_connected() && known.compare_usefulness(&other) != Ordering::Less {
                let known = known.clone();
                if let Some(other) = self.known.get_mut(&other_id) {
                    other.merge(&known);
                }
                self.pool.remove(&old);
                self.remove_peer(link, End::Dropped, cx);
                return;
            }
            let other_link = self.peers.iter().find(|(_, peer)| peer.known == other_id);
            if let Some((&other_link, _)) = other_link {
                self.remove_peer(other_link, End::Dropped, cx);
            }
            self.known.remove(&other_id);
            if let Some(known) = self.known.get_mut(&id) {
                known.merge(&other);
            }
        }
        if self.pool.get(&old) == Some(&id) {
            self.pool.remove(&old);
        }
        self.pool.insert(new, id);
        if let Some(known) = self.known.get_mut(&id) {
            known.set_port(port);
            known.is_blocked = cx.host.is_blocked(new.address);
            if known.is_banned {
                self.remove_peer(link, End::Dropped, cx);
            }
        }
    }

    fn on_holepunch(
        &mut self,
        link: LinkId,
        message: HolepunchMessage,
        cx: &mut Context<impl Host>,
    ) {
        match message {
            HolepunchMessage::Rendezvous(target) => self.introduce(link, target, cx),
            HolepunchMessage::Connect(address) => self.connect_through_hole(address, cx),
            // Anybody could send this about anybody, so it changes nothing.
            HolepunchMessage::Error(address, error) => {
                log::debug!("Can't be introduced to {address}: error {error}");
            }
        }
    }

    /// Lets two peers of ours connect to each other.
    fn introduce(&mut self, link: LinkId, target: SocketAddress, cx: &mut Context<impl Host>) {
        if cx.host.is_private() {
            return;
        }
        let target_link = self.find_link(target);
        let target_peer = target_link.and_then(|link| self.peers.get(&link));
        let error = match target_peer {
            None => Some(HolepunchError::NotConnected),
            Some(peer) if !peer.connection.supports_holepunch(&*cx.host) => {
                Some(HolepunchError::NoSupport)
            }
            Some(_) if target_link == Some(link) => Some(HolepunchError::NoSelf),
            Some(_) => None,
        };
        // The router of the sender knows this address, unlike the port that it listens on.
        let sender = self.peers.get(&link).map(|peer| peer.connection.origin.address);
        let mut send = |link, message| {
            if let Some(peer) = self.peers.get_mut(&link) {
                peer.connection.send_holepunch(message, &*cx.host, cx.now.seconds);
            }
        };
        match (error, target_link, sender) {
            (None, Some(target_link), Some(sender)) => {
                send(link, HolepunchMessage::Connect(target));
                send(target_link, HolepunchMessage::Connect(sender));
            }
            (error, ..) => {
                let error = error.unwrap_or(HolepunchError::NotConnected);
                send(link, HolepunchMessage::Error(target, error as u32));
            }
        }
    }

    fn connect_through_hole(&mut self, address: SocketAddress, cx: &mut Context<impl Host>) {
        let is_allowed = self.is_running
            && address.is_valid_for_peers(PeerFrom::Holepunch)
            && cx.host.allows_holepunch()
            && self.peers.len() < cx.host.peer_limit()
            && !cx.host.is_blocked(address.address)
            && !cx.host.is_own_address(address)
            && self.find_link(address).is_none();
        if !is_allowed {
            return;
        }
        let bits = flags::HOLEPUNCH | flags::UTP;
        let known = self.add_known(address, bits, PeerFrom::Holepunch, cx);
        if !known.can_retry_holepunch() {
            known.reset_holepunch_attempts();
            return;
        }
        if known.is_banned || known.is_in_use() {
            return;
        }
        known.on_holepunch_attempt();
        known.is_connecting = true;
        known.on_attempt(cx.now.seconds);
        self.effects.push_back(Effect::Connect(address));
    }

    /// Most peers tell the truth about the size of the torrent's description.
    fn choose_metadata_size(&mut self, wrong: Option<i64>) {
        let mut votes = BTreeMap::<i64, usize>::new();
        for size in self.peers.values().filter_map(|peer| peer.metadata_size) {
            *votes.entry(size).or_default() += 1;
        }
        let best = votes.iter().max_by_key(|(size, count)| (Some(**size) != wrong, **count));
        let current = self.metadata.as_ref().map(|(size, _)| *size);
        let Some(size) = best.map(|(size, _)| *size).filter(|size| Some(*size) != current) else {
            return;
        };
        self.metadata = MetadataDownload::new(size).map(|download| (size, download));
    }

    fn on_metadata(&mut self, piece: i64, data: &[u8], cx: &mut Context<impl Host>) {
        let Some((size, download)) = &mut self.metadata else {
            return;
        };
        if !download.receive(piece, data) {
            return;
        }
        if cx.host.receive_info_dict(download.data()) {
            self.on_description(cx);
        } else {
            log::debug!("Got a wrong description of the torrent. Trying again");
            let size = *size;
            self.metadata = None;
            self.choose_metadata_size(Some(size));
        }
    }

    /// How much of the torrent's description has arrived, from zero to one.
    #[must_use]
    pub fn metadata_progress(&self) -> f64 {
        self.metadata.as_ref().map_or(0.0, |(_, download)| download.progress())
    }

    // --- Regular work

    /// Makes requests and answers those of a peer. Call this twice a second.
    pub fn pulse(&mut self, link: LinkId, cx: &mut Context<impl Host>) {
        let now = cx.now.seconds;
        if let Some(peer) = self.peers.get_mut(&link) {
            peer.connection.check_time(&*cx.host, now);
        }
        self.handle_events(link, cx);
        self.request_blocks(link, cx);
        if let Some(peer) = self.peers.get_mut(&link) {
            let metadata = &mut self.metadata;
            peer.connection.request_metadata(&*cx.host, now, || {
                metadata.as_mut().and_then(|(_, download)| download.next_request(now))
            });
        }
        self.answer_requests(link, cx);

        let wants_peers = |peer: &Peer| peer.connection.wants_peers(&*cx.host, now);
        if self.peers.get(&link).is_some_and(wants_peers) {
            let mut connected = self.connected_peers(AddressFamily::V4);
            connected.append(&mut self.connected_peers(AddressFamily::V6));
            if let Some(peer) = self.peers.get_mut(&link) {
                peer.connection.send_peers(connected, now);
            }
        }
    }

    /// Decides anew to whom to upload, and from whom to download. Call this every ten seconds.
    pub fn rechoke(&mut self, cx: &mut Context<impl Host>) {
        self.rechoke_uploads(cx);
        self.update_interest(cx);
    }

    fn rechoke_uploads(&mut self, cx: &mut Context<impl Host>) {
        struct Choice {
            link: LinkId,
            speed: Speed,
            was_choked: bool,
            salt: u8,
            is_interested: bool,
            is_choked: bool,
        }

        let now = cx.now.seconds;
        if self.optimistic_rounds > 0 {
            self.optimistic_rounds -= 1;
        } else {
            self.optimistic = None;
        }
        let is_done = cx.host.is_done();
        let mut choices = Vec::new();
        for (&link, peer) in &mut self.peers {
            let known = self.known.get(&peer.known);
            if known.is_some_and(KnownPeer::is_upload_only) || !cx.host.can_upload() {
                peer.connection.set_peer_choked(true, now);
                continue;
            }
            if self.optimistic == Some(link) {
                continue;
            }
            let speed = |direction| cx.bandwidth.piece_speed(peer.node, direction, cx.now.ms);
            let (up, down) = (speed(Direction::Up), speed(Direction::Down));
            choices.push(Choice {
                link,
                speed: if is_done {
                    up
                } else if cx.host.is_private() {
                    // Such torrents may not have time to reward those who share with us later.
                    up + down
                } else {
                    down
                },
                was_choked: peer.connection.peer_is_choked(),
                salt: random_byte(),
                is_interested: peer.connection.peer_is_interested(),
                is_choked: true,
            });
        }
        choices.sort_by_key(|choice| (Reverse(choice.speed), choice.was_choked, choice.salt));

        // The fastest peers get a slot. Even faster ones that want nothing are unchoked as well,
        // so that they can start at once when that changes.
        let is_maxed_out = cx.bandwidth.is_maxed_out(self.node, Direction::Up, cx.now.ms);
        let slots = cx.host.upload_slots();
        let mut checked = 0;
        let mut used_slots = 0;
        for choice in &mut choices {
            if used_slots >= slots {
                break;
            }
            choice.is_choked = is_maxed_out && choice.was_choked;
            used_slots += usize::from(choice.is_interested);
            checked += 1;
        }

        if self.optimistic.is_none() && !is_maxed_out {
            let mut rest: Vec<_> =
                choices[checked..].iter_mut().filter(|choice| choice.is_interested).collect();
            if !rest.is_empty() {
                let index = random::below(rest.len());
                let chosen = &mut *rest[index];
                chosen.is_choked = false;
                self.optimistic = Some(chosen.link);
                self.optimistic_rounds = OPTIMISTIC_ROUNDS;
            }
        }
        for choice in choices {
            if let Some(peer) = self.peers.get_mut(&choice.link) {
                peer.connection.set_peer_choked(choice.is_choked, now);
            }
        }
    }

    /// Tells peers whether they have something that we want.
    fn update_interest(&mut self, cx: &mut Context<impl Host>) {
        let Some(info) = cx.host.block_info() else {
            return;
        };
        if cx.host.is_done() || !cx.host.can_download() {
            return;
        }
        let mut wanted = Bitfield::new(info.piece_count() as usize);
        for piece in 0..info.piece_count() {
            if cx.host.wants_piece(piece) && !cx.host.has_piece(piece) {
                wanted.set(piece as usize);
            }
        }
        for link in self.links().collect::<Vec<_>>() {
            if let Some(peer) = self.peers.get_mut(&link) {
                let pieces = peer.connection.pieces();
                let is_interesting = pieces.has_all() || pieces.intersects(&wanted);
                peer.connection.set_interested(is_interesting, cx.now.seconds);
            }
            self.handle_events(link, cx);
        }
    }

    /// Closes connections that are of no use any more.
    pub fn close_useless(&mut self, cx: &mut Context<impl Host>) {
        let now = cx.now.seconds;
        let is_done = cx.host.is_done();
        #[expect(clippy::cast_precision_loss, reason = "the numbers are small")]
        let strictness = {
            let relaxed_below = (cx.host.peer_limit() as f64 * 0.9).round().max(1.0);
            (self.peers.len() as f64 / relaxed_below).min(1.0)
        };
        #[expect(clippy::cast_precision_loss, clippy::cast_possible_truncation, reason = "small")]
        let reduction = ((MAX_IDLE_LIMIT - MIN_IDLE_LIMIT) as f64 * strictness) as Timestamp;
        let idle_limit = MAX_IDLE_LIMIT - reduction;
        let is_useless = |peer: &Peer| {
            let Some(known) = self.known.get(&peer.known) else {
                return true;
            };
            let idle = known.idle_seconds(now).unwrap_or(0);
            if is_done && known.is_upload_only() {
                !cx.host.allows_pex() || idle >= SEED_IDLE_LIMIT
            } else {
                idle > idle_limit
            }
        };
        let useless = self.peers.iter().filter(|(_, peer)| is_useless(peer));
        for link in useless.map(|(link, _)| *link).collect::<Vec<_>>() {
            self.remove_peer(link, End::Other, cx);
        }
        let limit = cx.host.peer_limit();
        if self.peers.len() > limit {
            let mut links: Vec<_> = self.links().collect();
            links.sort_by_key(|link| Reverse(self.active_at(*link)));
            for link in links.into_iter().skip(limit) {
                self.remove_peer(link, End::Other, cx);
            }
        }
    }

    /// When a peer has last exchanged torrent data. Zero if never.
    #[must_use]
    pub fn active_at(&self, link: LinkId) -> Timestamp {
        let known = self.peers.get(&link).and_then(|peer| self.known.get(&peer.known));
        known.map_or(0, KnownPeer::piece_data_at)
    }

    // --- Web seeds

    fn remove_webseeds(&mut self, cx: &mut Context<impl Host>) {
        for (_, webseed) in self.webseeds.drain(..) {
            cx.bandwidth.remove(webseed.node);
        }
    }

    fn rebuild_webseeds(&mut self, cx: &mut Context<impl Host>) {
        self.remove_webseeds(cx);
        for url in cx.host.webseeds() {
            let id = WebseedId(self.new_id());
            let node = cx.bandwidth.add_torrent(self.node);
            let suspect = Suspect::default();
            let webseed = WebPeer { webseed: Webseed::new(url), node, suspect };
            self.webseeds.push((id, webseed));
        }
    }

    /// Starts downloads from web seeds. Call this every two seconds.
    pub fn pulse_webseeds(&mut self, cx: &mut Context<impl Host>) {
        for index in 0..self.webseeds.len() {
            self.pulse_webseed(index, cx);
        }
    }

    fn pulse_webseed(&mut self, index: usize, cx: &mut Context<impl Host>) {
        let (Some(info), Some(wishlist)) = (cx.host.block_info().copied(), &mut self.wishlist)
        else {
            return;
        };
        let Some((id, WebPeer { webseed, .. })) = self.webseeds.get_mut(index) else {
            return;
        };
        let (task_count, block_count) = webseed.wanted(cx.now.seconds);
        let can_download = self.is_running && cx.host.can_download() && cx.host.accepts_data();
        if !can_download || task_count == 0 {
            return;
        }
        let torrent = WebseedTorrent { host: &*cx.host, info };
        for blocks in wishlist.next(block_count, |_| true).into_iter().take(task_count) {
            wishlist.on_requested(blocks.clone());
            webseed.start(blocks, &torrent);
        }
        while let Some(fetch) = webseed.next_fetch() {
            self.effects.push_back(Effect::Fetch(*id, fetch));
        }
        self.handle_webseed_events(cx);
    }

    /// The place of a web seed in the bandwidth tree.
    #[must_use]
    pub fn webseed_node(&self, id: WebseedId) -> Option<NodeId> {
        self.webseeds.iter().find(|(other, _)| *other == id).map(|(_, webseed)| webseed.node)
    }

    /// Records data that has arrived from a web seed.
    pub fn on_webseed_data(&mut self, id: WebseedId, len: usize, cx: &mut Context<impl Host>) {
        if let Some(node) = self.webseed_node(id).filter(|_| len > 0) {
            cx.bandwidth.consume(node, Direction::Down, len, cx.now.ms);
            cx.bandwidth.consume_piece_data(node, Direction::Down, len, cx.now.ms);
            cx.host.on_traffic(Traffic::Downloaded(len));
        }
    }

    /// Takes the answer to an [`Effect::Fetch`].
    pub fn on_fetched(
        &mut self,
        id: WebseedId,
        task: TaskId,
        status: u16,
        body: &[u8],
        cx: &mut Context<impl Host>,
    ) {
        let index = self.webseeds.iter().position(|(other, _)| *other == id);
        let (Some(index), Some(&info)) = (index, cx.host.block_info()) else {
            return;
        };
        let torrent = WebseedTorrent { host: &*cx.host, info };
        let webseed = &mut self.webseeds[index].1.webseed;
        webseed.on_fetched(task, status, body, &torrent, cx.now.seconds);
        while let Some(fetch) = webseed.next_fetch() {
            self.effects.push_back(Effect::Fetch(id, fetch));
        }
        self.handle_webseed_events(cx);
        self.on_peers_changed(cx);
        if status == webseed::PARTIAL_CONTENT {
            self.pulse_webseed(index, cx);
        }
    }

    fn handle_webseed_events(&mut self, cx: &mut Context<impl Host>) {
        let mut index = 0;
        while let Some((id, webseed)) = self.webseeds.get_mut(index) {
            let id = *id;
            match webseed.webseed.next_event() {
                None => index += 1,
                Some(webseed::Event::Rejected(blocks)) => self.free_blocks(blocks),
                Some(webseed::Event::Block { block, data }) => {
                    if !cx.host.has_block(block) {
                        self.on_block(Source::Webseed(id), block, data, cx);
                    }
                }
            }
        }
    }

    // --- Information for the user

    #[must_use]
    pub fn counts(&self, cx: &Context<impl Host>) -> Counts {
        let mut counts = Counts::default();
        for peer in self.peers.values() {
            if let Some(known) = self.known.get(&peer.known) {
                *counts.connected.entry(known.from_first()).or_default() += 1;
            }
            let is_active = |direction| peer.connection.is_active(direction, &*cx.host);
            counts.uploading_to += usize::from(is_active(Direction::Up));
            counts.downloading_from += usize::from(is_active(Direction::Down));
        }
        for known in self.pool.values().filter_map(|id| self.known.get(id)) {
            *counts.known.entry(known.from_first()).or_default() += 1;
        }
        let is_active = |(_, webseed): &&(WebseedId, WebPeer)| {
            !cx.bandwidth.piece_speed(webseed.node, Direction::Down, cx.now.ms).is_zero()
        };
        counts.active_webseeds = self.webseeds.iter().filter(is_active).count();
        counts
    }

    #[must_use]
    pub fn webseed_views(&self, bandwidth: &Bandwidth, now: Now) -> Vec<WebseedView> {
        let view = |(_, webseed): &(WebseedId, WebPeer)| WebseedView {
            url: webseed.webseed.url().to_owned(),
            is_downloading: webseed.webseed.is_downloading(),
            speed: bandwidth.piece_speed(webseed.node, Direction::Down, now.ms),
        };
        self.webseeds.iter().map(view).collect()
    }

    /// How many connected peers have a piece.
    #[must_use]
    pub fn availability(&self, piece: PieceIndex) -> usize {
        let has_piece = |peer: &&Peer| peer.connection.pieces().test(piece as usize);
        self.peers.values().filter(has_piece).count()
    }

    /// The pieces that at least one connected peer has.
    #[must_use]
    pub fn available_pieces(&self, piece_count: PieceIndex) -> Bitfield {
        let mut available = Bitfield::new(piece_count as usize);
        for peer in self.peers.values() {
            available |= peer.connection.pieces();
        }
        available
    }

    #[must_use]
    pub fn peer_views(&self, cx: &Context<impl Host>) -> Vec<PeerView> {
        self.peers.iter().map(|(link, peer)| self.peer_view(*link, peer, cx)).collect()
    }

    fn peer_view(&self, link: LinkId, peer: &Peer, cx: &Context<impl Host>) -> PeerView {
        const MINUTE: u32 = 60;
        let now = cx.now.seconds;
        let (connection, counters) = (&peer.connection, &peer.connection.counters);
        let from = self.known.get(&peer.known).map_or(PeerFrom::Incoming, KnownPeer::from_first);
        let speed = |direction| cx.bandwidth.piece_speed(peer.node, direction, cx.now.ms);
        let mut view = PeerView {
            address: connection.origin.address,
            peer_id: connection.peer_id,
            client: connection.client().to_owned(),
            from,
            progress: connection.pieces().percent(),
            is_encrypted: connection.is_encrypted,
            is_incoming: connection.origin.is_incoming,
            is_utp: connection.origin.is_utp,
            is_seed: connection.pieces().has_all(),
            is_downloading_from: connection.is_active(Direction::Down, &*cx.host),
            is_uploading_to: connection.is_active(Direction::Up, &*cx.host),
            supports_holepunch: connection.supports_holepunch(&*cx.host),
            we_are_choked: connection.we_are_choked(),
            we_are_interested: connection.we_are_interested(),
            peer_is_choked: connection.peer_is_choked(),
            peer_is_interested: connection.peer_is_interested(),
            rate_to_us: speed(Direction::Down),
            rate_to_peer: speed(Direction::Up),
            requests_to_peer: connection.request_count(),
            requests_to_us: connection.peer_request_count(),
            blocks_to_us: counters.blocks_to_us.count(now, MINUTE),
            blocks_to_peer: counters.blocks_to_peer.count(now, MINUTE),
            bytes_to_us: counters.bytes_to_us.count(now, MINUTE),
            bytes_to_peer: counters.bytes_to_peer.count(now, MINUTE),
            cancels_to_us: counters.cancels_to_us.count(now, MINUTE),
            cancels_to_peer: counters.cancels_to_peer.count(now, MINUTE),
            flags: String::new(),
        };
        let letters = [
            ('T', view.is_utp),
            ('O', self.optimistic == Some(link)),
            ('D', view.is_downloading_from),
            ('d', !view.is_downloading_from && view.we_are_interested),
            ('U', view.is_uploading_to),
            ('u', !view.is_uploading_to && view.peer_is_interested),
            ('K', !view.we_are_choked && !view.we_are_interested),
            ('?', !view.peer_is_choked && !view.peer_is_interested),
            ('E', view.is_encrypted),
            ('h', view.supports_holepunch),
            ('H', from == PeerFrom::Dht),
            ('X', from == PeerFrom::Pex),
            ('I', view.is_incoming),
        ];
        view.flags = letters.iter().filter(|(_, is_set)| *is_set).map(|(c, _)| *c).collect();
        view
    }
}

#[cfg(test)]
mod tests;
