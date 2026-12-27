//! One connection to a peer, after the handshake.
//!
//! It keeps the state of both sides and turns messages into [`Event`]s. It neither reads files
//! nor knows other peers. Handle the events after each message, because they affect how the next
//! one has to be understood.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ops::Range;

use tr_base::bitfield::Bitfield;
use tr_base::block_info::{BLOCK_SIZE, BlockInfo};
use tr_base::history::RecentHistory;
use tr_base::net::{Pex, SocketAddress};
use tr_base::types::{BlockIndex, PeerId, PieceIndex, Timestamp};
use tr_base::values::Speed;
use tr_metainfo::clients::client_name;

use crate::bandwidth::Direction;
use crate::extensions::{
    HANDSHAKE_ID, HOLEPUNCH_ID, Handshake, HolepunchMessage, METADATA_ID, MessageIds,
    MetadataMessage, PEX_ID, PeerExchange,
};
use crate::handshake::Connected;
use crate::messages::{self, BlockRequest, Message};
use crate::metadata;
use crate::stream::Stream;

/// Seconds between two changes of whether we send data to a peer. Too many changes would keep
/// transfers from reaching their full speed.
const MIN_CHOKE_INTERVAL: Timestamp = 10;
const KEEP_ALIVE_INTERVAL: Timestamp = 100;
const PEX_INTERVAL: Timestamp = 90;
const REQUEST_TIMEOUT: Timestamp = 25;

/// How many seconds of downloading the open requests should cover.
const REQUEST_BUFFER_SECONDS: u64 = 10;
const MIN_REQUESTS: usize = 32;
/// The request limit of peers that do not tell theirs.
const DEFAULT_REQUEST_LIMIT: usize = 500;
const MAX_METADATA_REQUESTS: usize = 64;

/// How many seconds of uploading to keep ready.
const OUTPUT_BUFFER_SECONDS: u64 = 15;
/// Three blocks and some messages.
const MIN_OUTPUT_BUFFER: usize = BLOCK_SIZE as usize * 7 / 2;

/// A peer sends the parts of a block together. One that waits while newer blocks arrive was most
/// likely given up.
const MAX_PARTIAL_BLOCKS: usize = 8;

/// Without a description, nothing limits the piece numbers. This is what fits in a bitfield
/// message.
const MAX_UNCHECKED_PIECE: PieceIndex = 8 * 1024 * 1024;

/// The torrent that a connection is about.
pub trait Torrent {
    /// `None` until we have the torrent's description.
    fn block_info(&self) -> Option<&BlockInfo>;
    /// Whether we have a block, or it is on its way to the disk.
    fn has_block(&self, block: BlockIndex) -> bool;
    fn has_piece(&self, piece: PieceIndex) -> bool;
    fn wants_piece(&self, piece: PieceIndex) -> bool;
    /// The pieces that we have.
    fn pieces(&self) -> Bitfield;
    /// Whether we have everything that we want.
    fn is_done(&self) -> bool;
    fn is_private(&self) -> bool;
    fn allows_pex(&self) -> bool;
    fn allows_holepunch(&self) -> bool;
    fn can_download(&self) -> bool;
    /// How many requests a peer may send before it has to wait for an answer.
    fn request_limit(&self) -> usize;
    /// What we tell a peer about ourselves.
    fn own_handshake(&self, peer: SocketAddress) -> Handshake;
}

#[derive(Debug, PartialEq, Eq)]
pub enum Event {
    /// The peer has told which pieces it has. Holds what we knew before.
    Pieces(Bitfield),
    GotPiece(PieceIndex),
    /// Now is a good time to call [`Connection::request`].
    WantsRequests,
    /// The peer will not send this block.
    Rejected(BlockIndex),
    /// The peer took too long, so we have cancelled the request.
    TimedOut(BlockIndex),
    /// The peer has stopped sending and dropped our requests.
    RequestsEnded(Vec<BlockIndex>),
    /// A part of a block has arrived.
    PieceData(usize),
    Block {
        block: BlockIndex,
        data: Vec<u8>,
    },
    /// What the peer tells about itself.
    Handshake(Box<Handshake>),
    DhtPort(u16),
    NewPeers(Vec<Pex>),
    Holepunch(HolepunchMessage),
    MetadataPiece {
        piece: i64,
        data: Vec<u8>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Message(#[from] messages::Error),
    #[error("the peer named a piece that does not exist")]
    NoSuchPiece,
    #[error("the peer used the fast extension without offering it")]
    NotFast,
}

/// Counts for the last minute.
#[derive(Default)]
pub struct Counters {
    pub blocks_to_peer: RecentHistory,
    pub blocks_to_us: RecentHistory,
    pub bytes_to_peer: RecentHistory,
    pub bytes_to_us: RecentHistory,
    pub cancels_to_peer: RecentHistory,
    pub cancels_to_us: RecentHistory,
}

struct PartialBlock {
    block: BlockIndex,
    data: Vec<u8>,
    /// Which bytes have arrived.
    received: Bitfield,
}

/// How a connection came about.
#[derive(Clone, Copy, Debug)]
pub struct Origin {
    pub address: SocketAddress,
    pub is_incoming: bool,
    pub is_utp: bool,
}

pub struct Connection {
    pub origin: Origin,
    pub peer_id: PeerId,
    pub is_encrypted: bool,
    pub stream: Stream,
    pub counters: Counters,
    /// The name and version of the peer's program.
    client: String,
    supports_fast: bool,
    supports_extensions: bool,

    /// The peer sends us no data.
    we_are_choked: bool,
    we_are_interested: bool,
    /// We send the peer no data.
    peer_is_choked: bool,
    peer_is_interested: bool,
    choke_changed_at: Timestamp,

    pieces: Bitfield,
    /// The blocks that we have requested, and when each has to arrive.
    requests: BTreeMap<BlockIndex, Timestamp>,
    /// What the peer has requested, oldest first.
    peer_requests: VecDeque<BlockRequest>,
    /// Those of them that are being read from the disk.
    reading: Vec<BlockRequest>,
    partial_blocks: VecDeque<PartialBlock>,

    has_sent_handshake: bool,
    ids: MessageIds,
    peer_request_limit: usize,
    metadata_requests: VecDeque<i64>,
    /// The peers that we have told this one about.
    known_peers: BTreeSet<Pex>,
    /// `None` until the peer accepts such messages.
    pex_due: Option<Timestamp>,
    sent_at: Timestamp,

    events: VecDeque<Event>,
}

/// A request must not cross the end of a piece, so blocks that do need two.
fn requests_for(info: &BlockInfo, block: BlockIndex) -> impl Iterator<Item = BlockRequest> {
    let mut span = info.byte_span_for_block(block);
    std::iter::from_fn(move || {
        if span.is_empty() {
            return None;
        }
        let start = info.byte_loc(span.start);
        let left_in_piece = info.piece_size(start.piece).saturating_sub(start.piece_offset);
        let left_in_block = u32::try_from(span.end - span.start).unwrap_or(u32::MAX);
        let length = left_in_block.min(left_in_piece).max(1);
        span.start += u64::from(length);
        Some(BlockRequest { piece: start.piece, offset: start.piece_offset, length })
    })
}

fn is_valid(info: &BlockInfo, request: &BlockRequest) -> bool {
    request.piece < info.piece_count()
        && (1..=BLOCK_SIZE).contains(&request.length)
        && request
            .offset
            .checked_add(request.length)
            .is_some_and(|end| end <= info.piece_size(request.piece))
}

impl Connection {
    /// Starts to exchange messages. `input` and `output` are what the handshake has left.
    #[must_use]
    pub fn new(
        origin: Origin,
        connected: Connected,
        input: &[u8],
        output: &[u8],
        torrent: &impl Torrent,
        dht_port: Option<u16>,
        now: Timestamp,
    ) -> Self {
        let has_peer_id = connected.peer_id != PeerId::default();
        let mut connection = Self {
            origin,
            peer_id: connected.peer_id,
            is_encrypted: connected.is_encrypted,
            stream: Stream::new(connected.encryptor, connected.decryptor, input, output),
            counters: Counters::default(),
            client: if has_peer_id { client_name(&connected.peer_id) } else { String::new() },
            supports_fast: connected.supports_fast,
            supports_extensions: connected.supports_extensions,
            we_are_choked: true,
            we_are_interested: false,
            peer_is_choked: true,
            peer_is_interested: false,
            choke_changed_at: 0,
            pieces: Bitfield::new(piece_count(torrent).unwrap_or(0) as usize),
            requests: BTreeMap::new(),
            peer_requests: VecDeque::new(),
            reading: Vec::new(),
            partial_blocks: VecDeque::new(),
            has_sent_handshake: false,
            ids: MessageIds::default(),
            peer_request_limit: DEFAULT_REQUEST_LIMIT,
            metadata_requests: VecDeque::new(),
            known_peers: BTreeSet::new(),
            pex_due: None,
            sent_at: now,
            events: VecDeque::new(),
        };
        if connection.supports_extensions {
            connection.send_handshake(torrent, now);
        }
        connection.send_pieces(torrent, now);
        if let Some(port) = dht_port.filter(|_| connected.supports_dht) {
            connection.send(&Message::DhtPort(port), now);
        }
        connection
    }

    fn send(&mut self, message: &Message, now: Timestamp) {
        let mut bytes = Vec::new();
        message.encode(&mut bytes);
        self.stream.send(&bytes, matches!(message, Message::Piece { .. }));
        self.sent_at = now;
    }

    fn send_extended(&mut self, id: u8, payload: &[u8], now: Timestamp) {
        self.send(&Message::Extended { id, payload }, now);
    }

    fn send_handshake(&mut self, torrent: &impl Torrent, now: Timestamp) {
        if !self.has_sent_handshake {
            self.has_sent_handshake = true;
            let handshake = torrent.own_handshake(self.origin.address);
            self.send_extended(HANDSHAKE_ID, &handshake.encode(), now);
        }
    }

    fn send_pieces(&mut self, torrent: &impl Torrent, now: Timestamp) {
        let mut pieces = torrent.pieces();
        if torrent.block_info().is_none() {
            // Of zero pieces, we would have neither all nor none.
            pieces.set_has_none();
        }
        if self.supports_fast && pieces.has_all() {
            self.send(&Message::HaveAll, now);
        } else if self.supports_fast && pieces.has_none() {
            self.send(&Message::HaveNone, now);
        } else if !pieces.has_none() {
            self.send(&Message::Bitfield(&pieces.to_bytes()), now);
        }
    }

    // --- State

    /// The next thing that has happened, oldest first.
    pub fn next_event(&mut self) -> Option<Event> {
        self.events.pop_front()
    }

    #[must_use]
    pub fn client(&self) -> &str {
        &self.client
    }

    /// The pieces that the peer has.
    #[must_use]
    pub fn pieces(&self) -> &Bitfield {
        &self.pieces
    }

    #[must_use]
    pub fn we_are_choked(&self) -> bool {
        self.we_are_choked
    }

    #[must_use]
    pub fn we_are_interested(&self) -> bool {
        self.we_are_interested
    }

    #[must_use]
    pub fn peer_is_choked(&self) -> bool {
        self.peer_is_choked
    }

    #[must_use]
    pub fn peer_is_interested(&self) -> bool {
        self.peer_is_interested
    }

    /// Whether data may flow in a direction.
    #[must_use]
    pub fn is_active(&self, direction: Direction, torrent: &impl Torrent) -> bool {
        match direction {
            Direction::Up => self.peer_is_interested && !self.peer_is_choked,
            Direction::Down => {
                torrent.block_info().is_none() || (self.we_are_interested && !self.we_are_choked)
            }
        }
    }

    /// The blocks that we have requested.
    pub fn requests(&self) -> impl Iterator<Item = BlockIndex> {
        self.requests.keys().copied()
    }

    #[must_use]
    pub fn request_count(&self) -> usize {
        self.requests.len()
    }

    #[must_use]
    pub fn peer_request_count(&self) -> usize {
        self.peer_requests.len() + self.reading.len()
    }

    #[must_use]
    pub fn supports_holepunch(&self, torrent: &impl Torrent) -> bool {
        torrent.allows_holepunch() && self.ids.holepunch != 0
    }

    fn can_exchange_metadata(&self, torrent: &impl Torrent) -> bool {
        !torrent.is_private() && self.ids.metadata != 0
    }

    // --- Receiving

    /// Handles the next message. Returns how much torrent data it had, or `None` if no complete
    /// message is left.
    ///
    /// The connection has to be closed after an error.
    pub fn receive(
        &mut self,
        torrent: &impl Torrent,
        now: Timestamp,
    ) -> Result<Option<usize>, Error> {
        let Some((message, len)) = messages::decode(self.stream.input(), piece_count(torrent))?
        else {
            return Ok(None);
        };
        // The message cannot borrow from the stream while the state changes.
        let result = match message {
            Message::Bitfield(bits) => {
                let bits = bits.to_vec();
                self.on_bitfield(&bits, torrent);
                Ok(0)
            }
            Message::Piece { piece, offset, data } => {
                let data = data.to_vec();
                Ok(self.on_piece_data(piece, offset, data, torrent, now))
            }
            Message::Extended { id, payload } => {
                let payload = payload.to_vec();
                self.on_extended(id, &payload, torrent, now);
                Ok(0)
            }
            Message::KeepAlive => Ok(0),
            Message::Choke => {
                self.on_choke();
                Ok(0)
            }
            Message::Unchoke => {
                self.we_are_choked = false;
                self.events.push_back(Event::WantsRequests);
                Ok(0)
            }
            Message::Interested => {
                self.peer_is_interested = true;
                Ok(0)
            }
            Message::NotInterested => {
                self.peer_is_interested = false;
                Ok(0)
            }
            Message::Have(piece) => self.on_have(piece, torrent),
            Message::Request(request) => {
                self.on_request(request, torrent, now);
                Ok(0)
            }
            Message::Cancel(request) => {
                self.on_cancel(request, now);
                Ok(0)
            }
            Message::DhtPort(port) => {
                if port != 0 {
                    self.events.push_back(Event::DhtPort(port));
                }
                Ok(0)
            }
            _ if !self.supports_fast => Err(Error::NotFast),
            // These are only hints.
            Message::Suggest(_) | Message::AllowedFast(_) => Ok(0),
            Message::HaveAll => {
                self.replace_pieces(Bitfield::set_has_all);
                Ok(0)
            }
            Message::HaveNone => {
                self.replace_pieces(Bitfield::set_has_none);
                Ok(0)
            }
            Message::Reject(request) => {
                self.on_reject(request, torrent);
                Ok(0)
            }
        };
        self.stream.remove_input(len);
        result.map(Some)
    }

    fn on_choke(&mut self) {
        self.we_are_choked = true;
        // With the fast extension, the peer rejects each request that it does not answer.
        if !self.supports_fast {
            let requests = std::mem::take(&mut self.requests);
            self.events.push_back(Event::RequestsEnded(requests.into_keys().collect()));
        }
    }

    fn on_have(&mut self, piece: PieceIndex, torrent: &impl Torrent) -> Result<usize, Error> {
        match piece_count(torrent) {
            Some(count) if piece >= count => return Err(Error::NoSuchPiece),
            None if piece >= MAX_UNCHECKED_PIECE => return Ok(0),
            _ => {}
        }
        // Some peers send the same message twice.
        if !self.pieces.test(piece as usize) {
            self.pieces.set(piece as usize);
            self.events.extend([Event::GotPiece(piece), Event::WantsRequests]);
        }
        Ok(0)
    }

    fn on_bitfield(&mut self, bits: &[u8], torrent: &impl Torrent) {
        let len = piece_count(torrent).map_or(bits.len() * 8, |count| count as usize);
        let mut pieces = Bitfield::new(len);
        pieces.set_from_bytes(bits);
        self.replace_pieces(|old| *old = pieces);
    }

    fn replace_pieces(&mut self, change: impl FnOnce(&mut Bitfield)) {
        let old = self.pieces.clone();
        change(&mut self.pieces);
        self.events.extend([Event::Pieces(old), Event::WantsRequests]);
    }

    /// Adapts what we know of the peer to the description of the torrent, which has just arrived.
    pub fn on_description(&mut self, torrent: &impl Torrent) {
        let count = piece_count(torrent).unwrap_or(0) as usize;
        let mut pieces = Bitfield::new(count);
        if self.pieces.has_all() && self.pieces.is_empty() {
            pieces.set_has_all();
        } else {
            let mut bytes = self.pieces.to_bytes();
            bytes.resize(count.div_ceil(8), 0);
            pieces.set_from_bytes(&bytes);
        }
        self.pieces = pieces;
    }

    fn on_reject(&mut self, request: BlockRequest, torrent: &impl Torrent) {
        let Some(info) = torrent.block_info() else {
            return;
        };
        let block = info.piece_loc(request.piece, request.offset).block;
        if self.requests.remove(&block).is_some() {
            // Asking for new blocks first makes sure that it will not be this one again.
            self.events.extend([Event::WantsRequests, Event::Rejected(block)]);
        }
    }

    fn on_piece_data(
        &mut self,
        piece: PieceIndex,
        offset: u32,
        data: Vec<u8>,
        torrent: &impl Torrent,
        now: Timestamp,
    ) -> usize {
        let len = data.len();
        let Some(info) = torrent.block_info() else {
            return len;
        };
        let start = info.piece_loc(piece, offset);
        if start.byte >= info.total_size() {
            log::debug!("{}: sent a block past the end of the torrent", self.origin.address);
            return len;
        }
        let block = start.block;
        let block_size = info.block_size(block) as usize;
        let range = start.block_offset as usize..start.block_offset as usize + len;
        if range.end > block_size {
            log::debug!("{}: sent an unaligned block", self.origin.address);
            return len;
        }
        let is_wanted = [info.block_loc(block), info.block_last_loc(block)]
            .iter()
            .any(|location| torrent.wants_piece(location.piece));
        if torrent.has_block(block) || !is_wanted {
            return len;
        }

        self.counters.bytes_to_us.add(now, len);
        self.events.push_back(Event::PieceData(len));
        if let Some(data) = self.complete_block(block, range, data, block_size) {
            self.requests.remove(&block);
            self.counters.blocks_to_us.add(now, 1);
            self.events.push_back(Event::Block { block, data });
        }
        len
    }

    /// Puts the parts of a block together. Returns the block once it is complete.
    fn complete_block(
        &mut self,
        block: BlockIndex,
        range: Range<usize>,
        data: Vec<u8>,
        block_size: usize,
    ) -> Option<Vec<u8>> {
        if data.len() == block_size {
            self.partial_blocks.retain(|partial| partial.block != block);
            return Some(data);
        }
        let index = self.partial_blocks.iter().position(|partial| partial.block == block);
        let index = index.unwrap_or_else(|| {
            if self.partial_blocks.len() >= MAX_PARTIAL_BLOCKS {
                self.partial_blocks.pop_front();
            }
            let received = Bitfield::new(block_size);
            self.partial_blocks.push_back(PartialBlock {
                block,
                data: vec![0; block_size],
                received,
            });
            self.partial_blocks.len() - 1
        });
        let partial = &mut self.partial_blocks[index];
        partial.data[range.clone()].copy_from_slice(&data);
        partial.received.set_range(range);
        if !partial.received.has_all() {
            return None;
        }
        self.partial_blocks.remove(index).map(|partial| partial.data)
    }

    fn on_extended(&mut self, id: u8, payload: &[u8], torrent: &impl Torrent, now: Timestamp) {
        match id {
            HANDSHAKE_ID => {
                if let Some(handshake) = Handshake::parse(payload) {
                    self.on_handshake(handshake, torrent);
                }
                // The peer understands extensions, even if it did not say so before.
                self.send_handshake(torrent, now);
            }
            PEX_ID if torrent.allows_pex() => {
                if let Some(peers) = PeerExchange::parse(payload) {
                    self.events.push_back(Event::NewPeers(peers.added));
                }
            }
            HOLEPUNCH_ID if self.supports_holepunch(torrent) => {
                if let Some(message) = HolepunchMessage::parse(payload) {
                    self.events.push_back(Event::Holepunch(message));
                }
            }
            METADATA_ID => {
                if let Some(message) = MetadataMessage::parse(payload) {
                    self.on_metadata(message, torrent, now);
                }
            }
            _ => {}
        }
    }

    fn on_handshake(&mut self, handshake: Handshake, torrent: &impl Torrent) {
        self.ids = handshake.ids;
        if torrent.is_private() {
            self.ids.pex = 0;
            self.ids.metadata = 0;
        }
        if let Some(client) = &handshake.client {
            self.client.clone_from(client);
        }
        if let Some(limit) = handshake.request_limit {
            self.peer_request_limit = limit;
        }
        if handshake.metadata_size.is_some_and(|size| !metadata::is_valid_size(size)) {
            self.ids.metadata = 0;
        }
        if self.ids.pex != 0 && torrent.allows_pex() && self.pex_due.is_none() {
            self.pex_due = Some(0);
        }
        self.events.push_back(Event::Handshake(Box::new(handshake)));
    }

    fn on_metadata(&mut self, message: MetadataMessage, torrent: &impl Torrent, now: Timestamp) {
        match message {
            MetadataMessage::Request { piece } => {
                let can_answer = piece >= 0
                    && torrent.block_info().is_some()
                    && self.can_exchange_metadata(torrent)
                    && self.metadata_requests.len() < MAX_METADATA_REQUESTS;
                if can_answer {
                    self.metadata_requests.push_back(piece);
                } else if self.ids.metadata != 0 {
                    self.send_metadata(MetadataMessage::Reject { piece }, now);
                }
            }
            MetadataMessage::Data { piece, data, .. } if !torrent.is_private() => {
                self.events.push_back(Event::MetadataPiece { piece, data: data.to_vec() });
            }
            MetadataMessage::Data { .. } | MetadataMessage::Reject { .. } => {}
        }
    }

    // --- Downloading

    /// How many more blocks to request now, given the current download speed and its limit.
    #[must_use]
    pub fn wanted_request_count(&self, torrent: &impl Torrent, speed: Speed) -> usize {
        let can_request = torrent.block_info().is_some()
            && !torrent.is_done()
            && torrent.can_download()
            && self.we_are_interested
            && !self.we_are_choked;
        if !can_request {
            return 0;
        }
        let blocks = speed.base_quantity() * REQUEST_BUFFER_SECONDS / u64::from(BLOCK_SIZE);
        let blocks = usize::try_from(blocks).unwrap_or(usize::MAX);
        let total = self.peer_request_limit.min(blocks.max(MIN_REQUESTS));
        total.saturating_sub(self.requests.len())
    }

    pub fn request(&mut self, blocks: Range<BlockIndex>, info: &BlockInfo, now: Timestamp) {
        for block in blocks {
            for request in requests_for(info, block) {
                self.send(&Message::Request(request), now);
            }
            self.requests.insert(block, now + REQUEST_TIMEOUT);
        }
    }

    /// Cancels a request, if there is one.
    pub fn cancel(&mut self, block: BlockIndex, info: &BlockInfo, now: Timestamp) -> bool {
        let was_requested = self.requests.remove(&block).is_some();
        if was_requested {
            self.counters.cancels_to_peer.add(now, 1);
            for request in requests_for(info, block) {
                self.send(&Message::Cancel(request), now);
            }
        }
        was_requested
    }

    pub fn set_interested(&mut self, is_interested: bool, now: Timestamp) {
        if self.we_are_interested != is_interested {
            self.we_are_interested = is_interested;
            let message = if is_interested { Message::Interested } else { Message::NotInterested };
            self.send(&message, now);
            self.events.push_back(Event::WantsRequests);
        }
    }

    // --- Uploading

    /// Starts or stops sending torrent data to the peer.
    pub fn set_peer_choked(&mut self, is_choked: bool, now: Timestamp) {
        let is_too_soon = now - self.choke_changed_at < MIN_CHOKE_INTERVAL;
        if self.peer_is_choked == is_choked || is_too_soon {
            return;
        }
        self.peer_is_choked = is_choked;
        self.choke_changed_at = now;
        // The peer must learn first that it is choked. Otherwise it would repeat its requests
        // (BEP 6).
        self.send(if is_choked { &Message::Choke } else { &Message::Unchoke }, now);
        if is_choked {
            let reading = std::mem::take(&mut self.reading);
            for request in reading.into_iter().chain(std::mem::take(&mut self.peer_requests)) {
                self.reject(request, now);
            }
        }
    }

    fn reject(&mut self, request: BlockRequest, now: Timestamp) {
        if self.supports_fast {
            self.send(&Message::Reject(request), now);
        }
    }

    fn on_request(&mut self, request: BlockRequest, torrent: &impl Torrent, now: Timestamp) {
        let can_answer = !self.peer_is_choked
            && self.peer_request_count() < torrent.request_limit()
            && torrent.block_info().is_some_and(|info| is_valid(info, &request))
            && torrent.has_piece(request.piece);
        if can_answer {
            self.peer_requests.push_back(request);
        } else {
            self.reject(request, now);
        }
    }

    fn on_cancel(&mut self, request: BlockRequest, now: Timestamp) {
        self.counters.cancels_to_us.add(now, 1);
        let position = self.peer_requests.iter().position(|other| *other == request);
        let was_waiting = position.and_then(|index| self.peer_requests.remove(index)).is_some();
        if was_waiting || self.stop_reading(request) {
            // Every request gets an answer (BEP 6).
            self.reject(request, now);
        }
    }

    /// Forgets that a request is being read. Returns whether it was.
    fn stop_reading(&mut self, request: BlockRequest) -> bool {
        let position = self.reading.iter().position(|other| *other == request);
        position.map(|index| self.reading.swap_remove(index)).is_some()
    }

    /// The next request of the peer, unless enough data waits to be sent already. Each one needs
    /// a call of [`Self::answer`], which may come later.
    pub fn next_peer_request(&mut self, upload_speed: Speed) -> Option<BlockRequest> {
        let wanted = upload_speed.base_quantity() * OUTPUT_BUFFER_SECONDS;
        let wanted = usize::try_from(wanted).unwrap_or(usize::MAX).max(MIN_OUTPUT_BUFFER);
        let reading: usize = self.reading.iter().map(|request| request.length as usize).sum();
        if self.stream.output().len() + reading >= wanted {
            return None;
        }
        let request = self.peer_requests.pop_front()?;
        self.reading.push(request);
        Some(request)
    }

    /// Answers a request. `data` is `None` if the block cannot be read. Nothing is sent if the
    /// request has ended meanwhile, because the peer knows that already.
    pub fn answer(&mut self, request: BlockRequest, data: Option<&[u8]>, now: Timestamp) {
        if !self.stop_reading(request) {
            return;
        }
        if let Some(data) = data {
            self.counters.blocks_to_peer.add(now, 1);
            let (piece, offset) = (request.piece, request.offset);
            self.send(&Message::Piece { piece, offset, data }, now);
        } else {
            self.reject(request, now);
        }
    }

    pub fn send_have(&mut self, piece: PieceIndex, now: Timestamp) {
        self.send(&Message::Have(piece), now);
    }

    // --- Extensions

    fn send_metadata(&mut self, message: MetadataMessage, now: Timestamp) {
        self.send_extended(self.ids.metadata, &message.encode(), now);
    }

    /// Requests a part of the torrent's description. `next` chooses one.
    pub fn request_metadata(
        &mut self,
        torrent: &impl Torrent,
        now: Timestamp,
        next: impl FnOnce() -> Option<i64>,
    ) {
        if self.can_exchange_metadata(torrent)
            && let Some(piece) = next()
        {
            self.send_metadata(MetadataMessage::Request { piece }, now);
        }
    }

    /// Sends the parts of the torrent's description that the peer has asked for.
    pub fn answer_metadata_requests(&mut self, info_dict: &[u8], now: Timestamp) {
        for piece in std::mem::take(&mut self.metadata_requests) {
            let total_size = i64::try_from(info_dict.len()).unwrap_or(i64::MAX);
            let message = match metadata::piece_of(info_dict, piece) {
                Some(data) => MetadataMessage::Data { piece, total_size, data },
                None => MetadataMessage::Reject { piece },
            };
            self.send_metadata(message, now);
        }
    }

    #[must_use]
    pub fn has_metadata_requests(&self) -> bool {
        !self.metadata_requests.is_empty()
    }

    pub fn send_holepunch(
        &mut self,
        message: HolepunchMessage,
        torrent: &impl Torrent,
        now: Timestamp,
    ) {
        if self.supports_holepunch(torrent) {
            self.send_extended(self.ids.holepunch, &message.encode(), now);
        }
    }

    /// Whether to call [`Self::send_peers`].
    #[must_use]
    pub fn wants_peers(&self, torrent: &impl Torrent, now: Timestamp) -> bool {
        torrent.allows_pex() && self.ids.pex != 0 && self.pex_due.is_some_and(|due| due <= now)
    }

    /// Tells the peer who else is connected. Only changes since the last time are sent.
    pub fn send_peers(&mut self, connected: BTreeSet<Pex>, now: Timestamp) {
        self.pex_due = Some(now + PEX_INTERVAL);
        let changes = PeerExchange {
            added: connected.difference(&self.known_peers).copied().collect(),
            dropped: self.known_peers.difference(&connected).copied().collect(),
        };
        if changes != PeerExchange::default() {
            self.known_peers = connected;
            self.send_extended(self.ids.pex, &changes.encode(), now);
        }
    }

    // --- Time

    /// Call this regularly, before new requests are made.
    pub fn check_time(&mut self, torrent: &impl Torrent, now: Timestamp) {
        if let Some(info) = torrent.block_info() {
            let late = self.requests.iter().filter(|(_, due)| **due <= now);
            let late: Vec<BlockIndex> = late.map(|(block, _)| *block).collect();
            for block in late {
                self.cancel(block, info, now);
                self.events.push_back(Event::TimedOut(block));
            }
        }
        if now - self.sent_at >= KEEP_ALIVE_INTERVAL {
            self.send(&Message::KeepAlive, now);
        }
    }
}

fn piece_count(torrent: &impl Torrent) -> Option<PieceIndex> {
    torrent.block_info().map(BlockInfo::piece_count)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handshake::Decryptor;
    use tr_base::values::Scale;
    use tr_crypto::mse::Cipher;

    const NOW: Timestamp = 1000;

    /// Each piece has one and a half blocks, so every third block belongs to two pieces.
    const PIECE_SIZE: u32 = BLOCK_SIZE / 2 * 3;
    const PIECE_COUNT: PieceIndex = 4;

    struct Fake {
        info: Option<BlockInfo>,
        pieces: Bitfield,
        blocks: Vec<BlockIndex>,
        unwanted: Vec<PieceIndex>,
        is_private: bool,
        request_limit: usize,
    }

    impl Fake {
        fn new(has_all: bool) -> Self {
            let total_size = u64::from(PIECE_SIZE * PIECE_COUNT);
            let mut pieces = Bitfield::new(PIECE_COUNT as usize);
            if has_all {
                pieces.set_has_all();
            }
            Self {
                info: Some(BlockInfo::new(total_size, PIECE_SIZE)),
                pieces,
                blocks: Vec::new(),
                unwanted: Vec::new(),
                is_private: false,
                request_limit: 100,
            }
        }
    }

    impl Torrent for Fake {
        fn block_info(&self) -> Option<&BlockInfo> {
            self.info.as_ref()
        }
        fn has_block(&self, block: BlockIndex) -> bool {
            self.pieces.has_all() || self.blocks.contains(&block)
        }
        fn has_piece(&self, piece: PieceIndex) -> bool {
            self.pieces.test(piece as usize)
        }
        fn wants_piece(&self, piece: PieceIndex) -> bool {
            !self.unwanted.contains(&piece)
        }
        fn pieces(&self) -> Bitfield {
            self.pieces.clone()
        }
        fn is_done(&self) -> bool {
            self.pieces.has_all()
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
            self.request_limit
        }
        fn own_handshake(&self, _peer: SocketAddress) -> Handshake {
            Handshake {
                ids: MessageIds { pex: PEX_ID, holepunch: HOLEPUNCH_ID, metadata: METADATA_ID },
                client: Some("Fake 1.0".to_owned()),
                request_limit: Some(self.request_limit),
                ..Handshake::default()
            }
        }
    }

    fn origin() -> Origin {
        let address = SocketAddress::parse("10.0.0.1:1000").expect("valid");
        Origin { address, is_incoming: false, is_utp: false }
    }

    fn connect(torrent: &Fake, supports_fast: bool, supports_extensions: bool) -> Connection {
        let connected = Connected {
            info_hash: [0; 20],
            peer_id: *b"-TR4000-abcdefghijkl",
            supports_dht: true,
            supports_extensions,
            supports_fast,
            is_encrypted: false,
            encryptor: Cipher::default(),
            decryptor: Decryptor::default(),
        };
        Connection::new(origin(), connected, b"", b"", torrent, None, NOW)
    }

    /// Takes everything that is waiting to be sent, as text.
    fn sent(connection: &mut Connection) -> Vec<String> {
        let data = connection.stream.output().to_vec();
        connection.stream.remove_output(data.len());
        let mut rest = &data[..];
        let mut messages = Vec::new();
        while let Some((message, len)) = messages::decode(rest, None).expect("valid") {
            messages.push(match message {
                Message::Piece { piece, offset, data } => {
                    format!("Piece {piece}:{offset}+{}", data.len())
                }
                Message::Request(r) => format!("Request {}:{}+{}", r.piece, r.offset, r.length),
                Message::Cancel(r) => format!("Cancel {}:{}+{}", r.piece, r.offset, r.length),
                Message::Reject(r) => format!("Reject {}:{}+{}", r.piece, r.offset, r.length),
                Message::Extended { id, .. } => format!("Extended {id}"),
                other => format!("{other:?}"),
            });
            rest = &rest[len..];
        }
        assert!(rest.is_empty());
        messages
    }

    fn receive(connection: &mut Connection, torrent: &Fake, message: &Message) -> Vec<Event> {
        let mut bytes = Vec::new();
        message.encode(&mut bytes);
        connection.stream.receive(&bytes);
        assert!(connection.receive(torrent, NOW).expect("a good message").is_some());
        events(connection)
    }

    fn events(connection: &mut Connection) -> Vec<Event> {
        std::iter::from_fn(|| connection.next_event()).collect()
    }

    fn block(piece: PieceIndex, offset: u32, length: u32) -> BlockRequest {
        BlockRequest { piece, offset, length }
    }

    fn downloading(torrent: &Fake, supports_fast: bool) -> Connection {
        let mut connection = connect(torrent, supports_fast, false);
        connection.set_interested(true, NOW);
        receive(&mut connection, torrent, &Message::Unchoke);
        sent(&mut connection);
        connection
    }

    #[test]
    fn the_first_messages_tell_what_we_have() {
        let mut some = Fake::new(false);
        some.pieces.set(1);
        for (torrent, supports_fast, expected) in [
            (Fake::new(true), true, vec!["HaveAll"]),
            (Fake::new(true), false, vec!["Bitfield([240])"]),
            (Fake::new(false), true, vec!["HaveNone"]),
            (Fake::new(false), false, vec![]),
            (some, true, vec!["Bitfield([64])"]),
        ] {
            assert_eq!(sent(&mut connect(&torrent, supports_fast, false)), expected);
        }
        let magnet = Fake { info: None, pieces: Bitfield::new(0), ..Fake::new(false) };
        assert_eq!(sent(&mut connect(&magnet, true, false)), ["HaveNone"]);
        assert_eq!(sent(&mut connect(&magnet, false, false)), [""; 0]);

        let mut connection = connect(&Fake::new(true), true, true);
        assert_eq!(sent(&mut connection), ["Extended 0", "HaveAll"]);
        assert_eq!(connection.client(), "Transmission 4.0.0");
    }

    #[test]
    fn requests_do_not_cross_pieces() {
        let torrent = Fake::new(false);
        let info = torrent.info.expect("known");
        let mut connection = downloading(&torrent, true);
        connection.request(0..2, &info, NOW);
        assert_eq!(
            sent(&mut connection),
            ["Request 0:0+16384", "Request 0:16384+8192", "Request 1:0+8192"]
        );
        assert_eq!(connection.requests().collect::<Vec<_>>(), [0, 1]);

        // Both parts are cancelled as well.
        assert!(connection.cancel(1, &info, NOW));
        assert!(!connection.cancel(1, &info, NOW));
        assert_eq!(sent(&mut connection), ["Cancel 0:16384+8192", "Cancel 1:0+8192"]);
        assert_eq!(connection.counters.cancels_to_peer.count(NOW, 60), 1);
    }

    #[test]
    fn blocks_are_put_together() {
        let torrent = Fake::new(false);
        let info = torrent.info.expect("known");
        let mut connection = downloading(&torrent, true);
        connection.request(1..2, &info, NOW);
        let second = vec![2; 8192];
        let message = Message::Piece { piece: 1, offset: 0, data: &second };
        assert_eq!(receive(&mut connection, &torrent, &message), [Event::PieceData(8192)]);
        assert_eq!(connection.request_count(), 1);

        let first = vec![1; 8192];
        let message = Message::Piece { piece: 0, offset: 16384, data: &first };
        let data = [first.clone(), second].concat();
        assert_eq!(
            receive(&mut connection, &torrent, &message),
            [Event::PieceData(8192), Event::Block { block: 1, data }]
        );
        assert_eq!(connection.request_count(), 0);
    }

    #[test]
    fn few_partial_blocks_are_kept() {
        let mut torrent = Fake::new(false);
        torrent.info = Some(BlockInfo::new(1 << 20, 1 << 20));
        let mut connection = downloading(&torrent, true);
        let half = [0; 8192];
        let mut receive_half = |block: u32, half_index: u32| {
            let offset = block * BLOCK_SIZE + half_index * 8192;
            let message = Message::Piece { piece: 0, offset, data: &half };
            receive(&mut connection, &torrent, &message).len() == 2
        };
        for block in 0..=8 {
            assert!(!receive_half(block, 0));
        }
        // The oldest one was dropped, so its other half does not complete it.
        assert!(!receive_half(0, 1));
        assert!(receive_half(8, 1));
    }

    #[test]
    fn useless_blocks_are_ignored() {
        let mut torrent = Fake::new(false);
        torrent.blocks = vec![0];
        torrent.unwanted = vec![2, 3];
        let mut connection = downloading(&torrent, true);
        let data = [0; BLOCK_SIZE as usize];
        for (piece, offset) in [
            (0, 0),        // We have it.
            (2, 0),        // Unwanted.
            (1, 0),        // Goes over the end of its block.
            (4, 0),        // Past the end.
            (u32::MAX, 0), // Far past the end.
        ] {
            let message = Message::Piece { piece, offset, data: &data };
            assert_eq!(receive(&mut connection, &torrent, &message), [], "{piece}:{offset}");
        }
        torrent.info = None;
        let message = Message::Piece { piece: 0, offset: 0, data: &data };
        assert_eq!(receive(&mut connection, &torrent, &message), []);
    }

    #[test]
    fn new_blocks_are_chosen_before_a_rejected_one_is_free() {
        let torrent = Fake::new(false);
        let info = torrent.info.expect("known");
        let mut connection = downloading(&torrent, true);
        connection.request(0..2, &info, NOW);
        let message = Message::Reject(block(0, 0, BLOCK_SIZE));
        let expected = [Event::WantsRequests, Event::Rejected(0)];
        assert_eq!(receive(&mut connection, &torrent, &message), expected);
        assert_eq!(receive(&mut connection, &torrent, &message), []);
        assert_eq!(connection.requests().collect::<Vec<_>>(), [1]);
    }

    #[test]
    fn a_choke_ends_requests_only_without_the_fast_extension() {
        let torrent = Fake::new(false);
        let info = torrent.info.expect("known");
        for (supports_fast, expected) in
            [(true, vec![]), (false, vec![Event::RequestsEnded(vec![0, 1])])]
        {
            let mut connection = downloading(&torrent, supports_fast);
            connection.request(0..2, &info, NOW);
            assert_eq!(receive(&mut connection, &torrent, &Message::Choke), expected);
            assert!(connection.we_are_choked());
            assert_eq!(connection.wanted_request_count(&torrent, Speed::ZERO), 0);
        }
    }

    #[test]
    fn late_requests_are_cancelled() {
        let torrent = Fake::new(false);
        let info = torrent.info.expect("known");
        let mut connection = downloading(&torrent, true);
        connection.request(0..1, &info, NOW);
        connection.request(2..3, &info, NOW + 10);
        connection.check_time(&torrent, NOW + REQUEST_TIMEOUT - 1);
        assert_eq!(events(&mut connection), []);
        sent(&mut connection);
        connection.check_time(&torrent, NOW + REQUEST_TIMEOUT);
        assert_eq!(events(&mut connection), [Event::TimedOut(0)]);
        assert_eq!(sent(&mut connection), ["Cancel 0:0+16384"]);
    }

    #[test]
    fn the_number_of_requests_follows_the_speed() {
        let torrent = Fake::new(false);
        let mut connection = downloading(&torrent, true);
        let wanted =
            |speed| connection.wanted_request_count(&torrent, Speed::new(speed, Scale::Kilo));
        assert_eq!(wanted(0), 32);
        assert_eq!(wanted(164), 100);
        assert_eq!(wanted(100_000), 500);

        let limit = Handshake { request_limit: Some(5), ..Handshake::default() };
        let message = Message::Extended { id: HANDSHAKE_ID, payload: &limit.encode() };
        receive(&mut connection, &torrent, &message);
        let info = torrent.info.expect("known");
        connection.request(0..2, &info, NOW);
        assert_eq!(connection.wanted_request_count(&torrent, Speed::ZERO), 3);
    }

    #[test]
    fn peers_are_choked_before_their_requests_are_rejected() {
        let torrent = Fake::new(true);
        let mut connection = connect(&torrent, true, false);
        let message = Message::Request(block(0, 0, 100));
        sent(&mut connection);
        receive(&mut connection, &torrent, &message);
        assert_eq!(sent(&mut connection), ["Reject 0:0+100"]);

        connection.set_peer_choked(false, NOW);
        // It is too soon to change it back.
        connection.set_peer_choked(true, NOW + 9);
        receive(&mut connection, &torrent, &message);
        assert_eq!(sent(&mut connection), ["Unchoke"]);
        assert_eq!(connection.peer_request_count(), 1);
        connection.set_peer_choked(true, NOW + 10);
        assert_eq!(sent(&mut connection), ["Choke", "Reject 0:0+100"]);
        assert_eq!(connection.next_peer_request(Speed::ZERO), None);
    }

    #[test]
    fn requests_of_peers_are_checked() {
        let mut torrent = Fake::new(true);
        torrent.request_limit = 2;
        let mut connection = connect(&torrent, true, false);
        connection.set_peer_choked(false, NOW);
        sent(&mut connection);
        for bad in [
            block(PIECE_COUNT, 0, 100),
            block(0, 0, 0),
            block(0, 0, BLOCK_SIZE + 1),
            block(0, PIECE_SIZE - 10, 11),
            block(0, u32::MAX, 11),
        ] {
            receive(&mut connection, &torrent, &Message::Request(bad));
            assert_eq!(sent(&mut connection).len(), 1, "{bad:?}");
        }
        for offset in 0..3 {
            receive(&mut connection, &torrent, &Message::Request(block(0, offset, 1)));
        }
        assert_eq!(sent(&mut connection), ["Reject 0:2+1"]);
        receive(&mut connection, &torrent, &Message::Cancel(block(0, 0, 1)));
        assert_eq!(sent(&mut connection), ["Reject 0:0+1"]);
        let next = connection.next_peer_request(Speed::ZERO).expect("one is left");
        connection.answer(next, Some(b"x"), NOW);
        assert_eq!(sent(&mut connection), ["Piece 0:1+1"]);
    }

    #[test]
    fn requests_can_end_while_they_are_read() {
        let torrent = Fake::new(true);
        let mut connection = connect(&torrent, true, false);
        connection.set_peer_choked(false, NOW);
        for offset in 0..2 {
            receive(&mut connection, &torrent, &Message::Request(block(0, offset, 1)));
        }
        let mut next = || connection.next_peer_request(Speed::ZERO).expect("a request");
        let (first, second) = (next(), next());
        assert_eq!(connection.peer_request_count(), 2);
        sent(&mut connection);

        receive(&mut connection, &torrent, &Message::Cancel(first));
        assert_eq!(sent(&mut connection), ["Reject 0:0+1"]);
        connection.answer(first, Some(b"x"), NOW);
        assert_eq!(sent(&mut connection), Vec::<String>::new());

        connection.set_peer_choked(true, NOW + 10);
        assert_eq!(sent(&mut connection), ["Choke", "Reject 0:1+1"]);
        connection.answer(second, Some(b"x"), NOW + 10);
        assert_eq!(sent(&mut connection), Vec::<String>::new());
        assert_eq!(connection.peer_request_count(), 0);
    }

    #[test]
    fn answers_are_not_buffered_without_limit() {
        let torrent = Fake::new(true);
        let mut connection = connect(&torrent, true, false);
        connection.set_peer_choked(false, NOW);
        for _ in 0..10 {
            receive(&mut connection, &torrent, &Message::Request(block(0, 0, BLOCK_SIZE)));
        }
        let mut answer_all = |speed| {
            let mut count = 0;
            while let Some(request) = connection.next_peer_request(speed) {
                connection.answer(request, Some(&[0; BLOCK_SIZE as usize]), NOW);
                count += 1;
            }
            count
        };
        assert_eq!(answer_all(Speed::ZERO), 4);
        assert_eq!(answer_all(Speed::from_base(5000)), 1);
    }

    #[test]
    fn what_peers_have_is_known_before_the_description() {
        let mut torrent = Fake::new(false);
        let info = torrent.info.take();
        let mut connection = connect(&torrent, true, false);
        receive(&mut connection, &torrent, &Message::Bitfield(&[0b0100_0000]));
        receive(&mut connection, &torrent, &Message::Have(3));
        receive(&mut connection, &torrent, &Message::Have(u32::MAX));
        let mut seed = connect(&torrent, true, false);
        receive(&mut seed, &torrent, &Message::HaveAll);

        torrent.info = info;
        connection.on_description(&torrent);
        assert_eq!(connection.pieces().to_bytes(), [0b0101_0000]);
        seed.on_description(&torrent);
        assert!(seed.pieces().has_all());
    }

    #[test]
    fn broken_rules_end_the_connection() {
        let torrent = Fake::new(false);
        for (message, error) in [
            (Message::Have(PIECE_COUNT), Error::NoSuchPiece),
            (Message::HaveAll, Error::NotFast),
            (Message::Bitfield(&[0, 0]), Error::Message(messages::Error::Malformed)),
        ] {
            let mut connection = connect(&torrent, false, false);
            let mut bytes = Vec::new();
            message.encode(&mut bytes);
            connection.stream.receive(&bytes);
            assert_eq!(connection.receive(&torrent, NOW), Err(error));
        }
    }

    #[test]
    fn extensions_are_used_after_the_handshake() {
        let torrent = Fake::new(true);
        // The peer did not announce extensions, but uses them.
        let mut connection = connect(&torrent, true, false);
        sent(&mut connection);
        assert!(!connection.wants_peers(&torrent, NOW));
        let ids = MessageIds { pex: 7, holepunch: 8, metadata: 9 };
        let handshake = Handshake { ids, client: Some("X 1".to_owned()), ..Handshake::default() };
        let message = Message::Extended { id: HANDSHAKE_ID, payload: &handshake.encode() };
        assert_eq!(
            receive(&mut connection, &torrent, &message),
            [Event::Handshake(Box::new(handshake))]
        );
        assert_eq!(connection.client(), "X 1");
        assert_eq!(sent(&mut connection), ["Extended 0"]);

        assert!(connection.wants_peers(&torrent, NOW));
        let peers = BTreeSet::from([Pex::new(origin().address)]);
        connection.send_peers(peers.clone(), NOW);
        assert_eq!(sent(&mut connection), ["Extended 7"]);
        assert!(!connection.wants_peers(&torrent, NOW + PEX_INTERVAL - 1));
        connection.send_peers(peers, NOW + PEX_INTERVAL);
        assert_eq!(sent(&mut connection), [""; 0]);

        let request = MetadataMessage::Request { piece: 0 }.encode();
        let message = Message::Extended { id: METADATA_ID, payload: &request };
        receive(&mut connection, &torrent, &message);
        connection.answer_metadata_requests(b"info", NOW);
        assert_eq!(sent(&mut connection), ["Extended 9"]);
    }

    #[test]
    fn private_torrents_stay_private() {
        let mut torrent = Fake::new(true);
        torrent.is_private = true;
        let mut connection = connect(&torrent, true, true);
        let handshake = torrent.own_handshake(origin().address);
        let message = Message::Extended { id: HANDSHAKE_ID, payload: &handshake.encode() };
        receive(&mut connection, &torrent, &message);
        sent(&mut connection);
        assert!(!connection.wants_peers(&torrent, NOW));

        let peers = PeerExchange { added: vec![Pex::new(origin().address)], dropped: vec![] };
        let data = MetadataMessage::Data { piece: 0, total_size: 4, data: b"info" };
        let request = MetadataMessage::Request { piece: 0 };
        for (id, payload) in [
            (PEX_ID, peers.encode()),
            (METADATA_ID, data.encode()),
            (METADATA_ID, request.encode()),
        ] {
            let message = Message::Extended { id, payload: &payload };
            assert_eq!(receive(&mut connection, &torrent, &message), []);
        }
        assert_eq!(sent(&mut connection), [""; 0]);
    }

    #[test]
    fn silence_is_broken_after_a_while() {
        let torrent = Fake::new(true);
        let mut connection = connect(&torrent, true, false);
        sent(&mut connection);
        connection.check_time(&torrent, NOW + KEEP_ALIVE_INTERVAL - 1);
        assert_eq!(sent(&mut connection), [""; 0]);
        connection.check_time(&torrent, NOW + KEEP_ALIVE_INTERVAL);
        assert_eq!(sent(&mut connection), ["KeepAlive"]);
    }
}
