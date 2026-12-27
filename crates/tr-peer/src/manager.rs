//! The connections of all torrents: sockets, handshakes, and the distribution of bandwidth.
//!
//! Everything runs on one thread. Small tasks only wait until a socket is ready, and then send a
//! [`NetEvent`]. All reading and writing happens here, so that bandwidth is shared fairly.

use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::{self, ErrorKind};
use std::net::IpAddr;
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::task::AbortHandle;
use tr_base::net::{AddressFamily, SocketAddress};
use tr_base::types::{EncryptionMode, PreferredTransport, Priority, Sha1Digest, TorrentId};
use tr_crypto::random;
use tr_net::sockets::{self, PeerSocketOptions};
use tr_utp::{Datagram, Event as UtpEvent, SocketId};

use crate::bandwidth::{Bandwidth, Direction, NodeId, Transfer};
use crate::connection::{Origin, Torrent as _};
use crate::handshake::{self, Handshake, Progress};
use crate::known_peer::End;
use crate::messages::BlockRequest;
use crate::swarm::{Context, Effect, Host, LinkId, NewConnection, Now, Swarm};

/// How often to call [`PeerManager::pulse`], in milliseconds.
pub const PULSE_MS: u64 = 500;

const RECHOKE_MS: u64 = 10_000;
const WEBSEED_MS: u64 = 2_000;
const PRUNE_MS: u64 = 60_000;

/// Routers may fail if many connections begin at once.
const MAX_ATTEMPTS_PER_PULSE: usize = 9;
/// Finding candidates takes long, so the result is used for several pulses.
const MAX_CANDIDATES: usize = 4 * MAX_ATTEMPTS_PER_PULSE;

/// How much to read from a socket at once.
const READ_LEN: usize = 256 * 1024;
/// Less than this can wait for the next pulse, so that fewer packets are sent.
const MIN_WRITE_LEN: usize = 128;

pub struct Settings {
    pub encryption: EncryptionMode,
    pub allows_tcp: bool,
    pub allows_utp: bool,
    /// The first one that is possible is used.
    pub transports: Vec<PreferredTransport>,
    /// For all torrents together.
    pub peer_limit: usize,
    /// The local addresses of outgoing connections.
    pub bind_v4: IpAddr,
    pub bind_v6: IpAddr,
    pub socket: PeerSocketOptions,
    /// Our port, if we take part in the DHT.
    pub dht_port: Option<u16>,
}

/// The program that the peers belong to.
pub trait Session {
    type Host<'a>: Host
    where
        Self: 'a;

    fn settings(&self) -> &Settings;
    fn is_blocked(&self, address: IpAddr) -> bool;
    /// All torrents, running or not.
    fn torrent_ids(&self) -> Vec<TorrentId>;
    fn torrent(&mut self, id: TorrentId) -> Option<(&mut Swarm, Self::Host<'_>)>;
    /// The torrent's priority, and whether it was started recently.
    fn rank(&self, id: TorrentId) -> (Priority, bool);
    /// Finds a running torrent.
    fn find(&self, info_hash: &Sha1Digest) -> Option<(TorrentId, handshake::Torrent)>;
    /// Like [`Self::find`], by [`handshake::obfuscate`] of the hash.
    fn find_obfuscated(&self, hash: &Sha1Digest) -> Option<(TorrentId, handshake::Torrent)>;
}

struct Lookup<'a, S>(&'a S);

impl<S: Session> handshake::Torrents for Lookup<'_, S> {
    fn find(&self, info_hash: &Sha1Digest) -> Option<handshake::Torrent> {
        self.0.find(info_hash).map(|(_, torrent)| torrent)
    }
    fn find_obfuscated(&self, hash: &Sha1Digest) -> Option<handshake::Torrent> {
        self.0.find_obfuscated(hash).map(|(_, torrent)| torrent)
    }
    fn is_dht_enabled(&self) -> bool {
        self.0.settings().dht_port.is_some()
    }
}

/// News from a socket. Pass it to [`PeerManager::handle`].
#[derive(Debug)]
pub struct NetEvent {
    link: LinkId,
    kind: NetEventKind,
}

#[derive(Debug)]
enum NetEventKind {
    Connected(io::Result<TcpStream>),
    Ready(Direction),
}

/// Announces when a socket is ready.
enum Waiting {
    Task(AbortHandle),
    /// The event is on its way.
    Sent,
}

impl Drop for Waiting {
    fn drop(&mut self) {
        if let Self::Task(task) = self {
            task.abort();
        }
    }
}

enum Transport {
    Connecting(#[expect(dead_code, reason = "dropping it ends the attempt")] Waiting),
    Tcp(Arc<TcpStream>),
    Utp(SocketId),
}

struct Handshaking {
    handshake: Handshake,
    /// Only known for outgoing connections.
    torrent: Option<TorrentId>,
    input: Vec<u8>,
    output: Vec<u8>,
    ends_at_ms: u64,
}

enum Stage {
    Handshake(Box<Handshaking>),
    Connected(TorrentId),
}

struct Link {
    origin: Origin,
    transport: Transport,
    node: NodeId,
    stage: Stage,
    /// For sending and receiving. Nothing is transferred without it, except in a pulse.
    is_enabled: [bool; 2],
    waiting: [Option<Waiting>; 2],
}

pub struct PeerManager {
    /// Add groups and torrents here, below [`Self::root`].
    pub bandwidth: Bandwidth,
    root: NodeId,
    started_at: Instant,
    utp: tr_utp::Context,
    links: BTreeMap<LinkId, Link>,
    by_node: HashMap<NodeId, LinkId>,
    by_utp: HashMap<SocketId, LinkId>,
    last_link: u64,
    /// The best one comes last.
    candidates: Vec<(TorrentId, SocketAddress)>,
    effects: VecDeque<(TorrentId, Effect)>,
    sender: mpsc::UnboundedSender<NetEvent>,
    receiver: mpsc::UnboundedReceiver<NetEvent>,
    buffer: Vec<u8>,
    rechoke_at_ms: u64,
    webseeds_at_ms: u64,
    prune_at_ms: u64,
}

impl PeerManager {
    #[must_use]
    pub fn new(utp: tr_utp::Options) -> Self {
        let mut bandwidth = Bandwidth::new();
        let root = bandwidth.add_group(None);
        let (sender, receiver) = mpsc::unbounded_channel();
        let started_at = Instant::now();
        Self {
            bandwidth,
            root,
            started_at,
            utp: tr_utp::Context::new(utp, started_at),
            links: BTreeMap::new(),
            by_node: HashMap::new(),
            by_utp: HashMap::new(),
            last_link: 0,
            candidates: Vec::new(),
            effects: VecDeque::new(),
            sender,
            receiver,
            buffer: vec![0; READ_LEN],
            rechoke_at_ms: 0,
            webseeds_at_ms: 0,
            prune_at_ms: PRUNE_MS,
        }
    }

    /// The place of the whole program in the bandwidth tree.
    #[must_use]
    pub fn root(&self) -> NodeId {
        self.root
    }

    #[must_use]
    pub fn now(&self) -> Now {
        let seconds = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
        // The bandwidth meters treat zero as "never".
        let ms = self.started_at.elapsed().as_millis() + 1;
        Now {
            seconds: seconds.try_into().unwrap_or(i64::MAX),
            ms: u64::try_from(ms).unwrap_or(u64::MAX),
        }
    }

    /// The number of connections after their handshake.
    #[must_use]
    pub fn peer_count(&self) -> usize {
        let is_connected = |link: &&Link| matches!(link.stage, Stage::Connected(_));
        self.links.values().filter(is_connected).count()
    }

    /// Decides soon to whom to upload, for example because a torrent was started.
    pub fn rechoke_soon(&mut self) {
        self.rechoke_at_ms = 0;
    }

    /// Runs an action on a swarm and carries out its effects. `None` if there is no such torrent.
    pub fn with_swarm<S: Session, R>(
        &mut self,
        id: TorrentId,
        session: &mut S,
        action: impl FnOnce(&mut Swarm, &mut Context<S::Host<'_>>) -> R,
    ) -> Option<R> {
        let now = self.now();
        let mut effects = Vec::new();
        let result = {
            let (swarm, mut host) = session.torrent(id)?;
            let mut cx = Context { host: &mut host, bandwidth: &mut self.bandwidth, now };
            let result = action(swarm, &mut cx);
            effects.extend(std::iter::from_fn(|| swarm.next_effect()));
            result
        };
        for effect in effects {
            match effect {
                // The swarm has removed the node.
                Effect::Close(link) => drop(self.take_link(link)),
                Effect::Connect(address) => {
                    self.connect(id, address, &[PreferredTransport::Utp], session)
                }
                other => self.effects.push_back((id, other)),
            }
        }
        Some(result)
    }

    /// Something that the owner has to do: [`Effect::DhtNode`] or [`Effect::Fetch`].
    pub fn next_effect(&mut self) -> Option<(TorrentId, Effect)> {
        self.effects.pop_front()
    }

    // --- Opening and closing

    fn add_link(&mut self, origin: Origin, transport: Transport, stage: Stage) -> LinkId {
        self.last_link += 1;
        let id = LinkId(self.last_link);
        let node = self.bandwidth.add_peer(self.root);
        self.by_node.insert(node, id);
        if let Transport::Utp(socket) = &transport {
            self.by_utp.insert(*socket, id);
        }
        let is_enabled = [true; 2];
        let waiting = [None, None];
        self.links.insert(id, Link { origin, transport, node, stage, is_enabled, waiting });
        id
    }

    /// Closes the socket. The node stays in the bandwidth tree.
    fn take_link(&mut self, id: LinkId) -> Option<Link> {
        let link = self.links.remove(&id)?;
        self.by_node.remove(&link.node);
        if let Transport::Utp(socket) = link.transport {
            self.by_utp.remove(&socket);
            self.utp.close(socket, Instant::now());
        }
        Some(link)
    }

    /// Accepts a TCP connection.
    pub fn add_incoming(&mut self, stream: TcpStream, session: &mut impl Session) {
        let Ok(from) = stream.peer_addr() else {
            return;
        };
        sockets::configure_peer_socket(&stream, &session.settings().socket);
        self.add_incoming_link(Transport::Tcp(Arc::new(stream)), from.into(), session);
        self.handle_utp(session);
    }

    fn add_incoming_link(
        &mut self,
        transport: Transport,
        address: SocketAddress,
        session: &mut impl Session,
    ) {
        let settings = session.settings();
        let is_full = self.links.len() >= settings.peer_limit;
        if is_full || session.is_blocked(address.address) {
            log::trace!("Refused a connection from {address}");
            if let Transport::Utp(socket) = transport {
                self.utp.close(socket, Instant::now());
            }
            return;
        }
        let is_utp = matches!(transport, Transport::Utp(_));
        let stage = Stage::Handshake(Box::new(Handshaking {
            handshake: Handshake::incoming(settings.encryption),
            torrent: None,
            input: Vec::new(),
            output: Vec::new(),
            ends_at_ms: self.handshake_deadline(),
        }));
        let link = self.add_link(Origin { address, is_incoming: true, is_utp }, transport, stage);
        self.wait_for(link, Direction::Down);
    }

    fn handshake_deadline(&self) -> u64 {
        self.now().ms + u64::try_from(handshake::TIMEOUT.as_millis()).unwrap_or(u64::MAX)
    }

    fn connect(
        &mut self,
        torrent: TorrentId,
        address: SocketAddress,
        transports: &[PreferredTransport],
        session: &mut impl Session,
    ) {
        let settings = session.settings();
        let is_possible = |transport: &&PreferredTransport| match transport {
            PreferredTransport::Utp => settings.allows_utp,
            PreferredTransport::Tcp => settings.allows_tcp,
        };
        let mode = settings.encryption;
        let ends_at_ms = self.handshake_deadline();
        match transports.iter().find(is_possible) {
            Some(transport) => {
                self.connect_with(torrent, address, *transport, mode, ends_at_ms, session);
            }
            None => self.on_connecting_failed(torrent, address, false, session),
        }
    }

    fn connect_with<S: Session>(
        &mut self,
        torrent: TorrentId,
        address: SocketAddress,
        transport: PreferredTransport,
        mode: EncryptionMode,
        ends_at_ms: u64,
        session: &mut S,
    ) {
        let info_hash =
            session.torrent(torrent).map(|(_, host)| (host.info_hash(), host.is_done()));
        let mut output = Vec::new();
        let begun = info_hash.and_then(|(info_hash, is_done)| {
            Some((Handshake::outgoing(mode, info_hash, &Lookup(session), &mut output)?, is_done))
        });
        let Some((handshake, is_done)) = begun else {
            // The torrent was stopped.
            return;
        };
        let is_utp = transport == PreferredTransport::Utp;
        let stage = Stage::Handshake(Box::new(Handshaking {
            handshake,
            torrent: Some(torrent),
            input: Vec::new(),
            output,
            ends_at_ms,
        }));
        let origin = Origin { address, is_incoming: false, is_utp };
        if is_utp {
            let socket = self.utp.connect(address, Instant::now());
            let link = self.add_link(origin, Transport::Utp(socket), stage);
            self.wait_for(link, Direction::Down);
            return;
        }
        let link = self.add_link(origin, Transport::Connecting(Waiting::Sent), stage);
        let settings = session.settings();
        let options = settings.socket.clone();
        let from = match address.family() {
            AddressFamily::V4 => settings.bind_v4,
            AddressFamily::V6 => settings.bind_v6,
        };
        let sender = self.sender.clone();
        let task = tokio::spawn(async move {
            let result = sockets::connect(address, from, is_done, &options).await;
            // Nobody listens if the program is about to end.
            let _ = sender.send(NetEvent { link, kind: NetEventKind::Connected(result) });
        });
        if let Some(link) = self.links.get_mut(&link) {
            link.transport = Transport::Connecting(Waiting::Task(task.abort_handle()));
        }
    }

    fn on_connecting_failed(
        &mut self,
        torrent: TorrentId,
        address: SocketAddress,
        has_received: bool,
        session: &mut impl Session,
    ) {
        self.with_swarm(torrent, session, |swarm, cx| {
            swarm.on_connecting_failed(address, has_received, cx);
        });
    }

    /// Ends a connection. `error` is the state of the socket, or `None` if the peer broke a rule.
    fn fail(&mut self, id: LinkId, error: Option<ErrorKind>, session: &mut impl Session) {
        let Some(link) = self.links.get(&id) else {
            return;
        };
        if let Stage::Connected(torrent) = link.stage {
            self.with_swarm(torrent, session, |swarm, cx| {
                swarm.remove_peer(id, End::Dropped, cx);
            });
            return;
        }
        let Some(link) = self.take_link(id) else {
            return;
        };
        self.bandwidth.remove(link.node);
        let Stage::Handshake(handshaking) = link.stage else {
            return;
        };
        let (address, is_utp) = (link.origin.address, link.origin.is_utp);
        let Some(torrent) = handshaking.torrent else {
            return;
        };
        // The peer may lack something that it did not have to know.
        let retry = error.and_then(|_| handshaking.handshake.mode_for_retry(is_utp));
        if let Some(mode) = retry.filter(|_| session.settings().allows_tcp) {
            if is_utp && matches!(error, Some(ErrorKind::TimedOut | ErrorKind::ConnectionRefused)) {
                self.with_swarm(torrent, session, |swarm, _| swarm.on_utp_failed(address));
            }
            let (transport, ends_at_ms) = (PreferredTransport::Tcp, handshaking.ends_at_ms);
            self.connect_with(torrent, address, transport, mode, ends_at_ms, session);
            return;
        }
        let has_received = handshaking.handshake.has_received();
        self.on_connecting_failed(torrent, address, has_received, session);
    }

    // --- Waiting

    /// Sends an event once the socket can transfer data.
    fn wait_for(&mut self, id: LinkId, direction: Direction) {
        let Some(link) = self.links.get_mut(&id) else {
            return;
        };
        let waiting = &mut link.waiting[direction as usize];
        if waiting.is_some() || !link.is_enabled[direction as usize] {
            return;
        }
        let event = NetEvent { link: id, kind: NetEventKind::Ready(direction) };
        match &link.transport {
            Transport::Connecting(_) => {}
            Transport::Tcp(stream) => {
                let (stream, sender) = (Arc::clone(stream), self.sender.clone());
                let task = tokio::spawn(async move {
                    // An error shows again when the socket is used.
                    let _ = match direction {
                        Direction::Up => stream.writable().await,
                        Direction::Down => stream.readable().await,
                    };
                    let _ = sender.send(event);
                });
                *waiting = Some(Waiting::Task(task.abort_handle()));
            }
            // For new data, there is an event of its own.
            Transport::Utp(socket) => {
                if direction == Direction::Down && self.utp.readable(*socket) > 0 {
                    *waiting = Some(Waiting::Sent);
                    let _ = self.sender.send(event);
                }
            }
        }
    }

    fn set_enabled(&mut self, id: LinkId, direction: Direction, is_enabled: bool) {
        let Some(link) = self.links.get_mut(&id) else {
            return;
        };
        link.is_enabled[direction as usize] = is_enabled;
        if !is_enabled {
            link.waiting[direction as usize] = None;
        } else if direction == Direction::Down {
            self.wait_for(id, direction);
        }
    }

    /// Waits for news from the sockets. It is safe to cancel this.
    pub async fn next_event(&mut self) -> NetEvent {
        match self.receiver.recv().await {
            Some(event) => event,
            // This cannot happen, as there is always a sender.
            None => std::future::pending().await,
        }
    }

    pub fn handle(&mut self, event: NetEvent, session: &mut impl Session) {
        let NetEvent { link: id, kind } = event;
        let Some(link) = self.links.get_mut(&id) else {
            return;
        };
        match kind {
            NetEventKind::Connected(Ok(stream)) => {
                link.transport = Transport::Tcp(Arc::new(stream));
                self.wait_for(id, Direction::Down);
                self.write(id, usize::MAX, session);
            }
            NetEventKind::Connected(Err(error)) => {
                log::trace!("Couldn't connect to {}: {error}", link.origin.address);
                self.fail(id, Some(error.kind()), session);
            }
            // Without this entry, the event was called off.
            NetEventKind::Ready(direction) => {
                if link.waiting[direction as usize].take().is_some() {
                    self.transfer(id, direction, usize::MAX, session);
                }
            }
        }
        self.handle_utp(session);
    }

    fn transfer(
        &mut self,
        id: LinkId,
        direction: Direction,
        limit: usize,
        session: &mut impl Session,
    ) -> usize {
        match direction {
            Direction::Up => self.write(id, limit, session),
            Direction::Down => self.read(id, limit, session),
        }
    }

    // --- Receiving

    fn read(&mut self, id: LinkId, limit: usize, session: &mut impl Session) -> usize {
        const DOWN: Direction = Direction::Down;
        let Some(link) = self.links.get(&id) else {
            return 0;
        };
        // Data that is not read keeps the peer from sending more. Peers of complete torrents only
        // send requests.
        let can_store = match link.stage {
            Stage::Handshake(_) => true,
            Stage::Connected(torrent) => session
                .torrent(torrent)
                .is_none_or(|(_, host)| host.is_done() || host.accepts_data()),
        };
        let max = self.bandwidth.clamp(link.node, DOWN, limit.min(READ_LEN));
        if max == 0 || !can_store {
            self.set_enabled(id, DOWN, false);
            return 0;
        }
        let mut buffer = std::mem::take(&mut self.buffer);
        let result = match &link.transport {
            Transport::Connecting(_) => Ok(0),
            Transport::Tcp(stream) => match stream.try_read(&mut buffer[..max]) {
                Ok(0) => Err(ErrorKind::NotConnected),
                Ok(len) => Ok(len),
                Err(error) if is_temporary(&error) => Ok(0),
                Err(error) => Err(error.kind()),
            },
            Transport::Utp(socket) => {
                Ok(self.utp.read(*socket, &mut buffer[..max], Instant::now()))
            }
        };
        let len = match result {
            Ok(len) => {
                if len > 0 {
                    self.bandwidth.consume(link.node, DOWN, len, self.now().ms);
                    self.deliver(id, &buffer[..len], session);
                }
                self.set_enabled(id, DOWN, true);
                len
            }
            Err(error) => {
                self.fail(id, Some(error), session);
                0
            }
        };
        self.buffer = buffer;
        len
    }

    fn deliver(&mut self, id: LinkId, data: &[u8], session: &mut impl Session) {
        let Some(link) = self.links.get_mut(&id) else {
            return;
        };
        match &mut link.stage {
            Stage::Connected(torrent) => {
                let torrent = *torrent;
                self.with_swarm(torrent, session, |swarm, cx| {
                    if let Some(connection) = swarm.connection_mut(id) {
                        connection.stream.receive(data);
                        swarm.on_received(id, cx);
                    }
                });
            }
            Stage::Handshake(handshaking) => {
                let Handshaking { handshake, input, output, .. } = &mut **handshaking;
                input.extend_from_slice(data);
                match handshake.receive(input, &Lookup(session), output) {
                    Progress::Pending => {}
                    Progress::Connected(connected) => {
                        let (input, output) = (std::mem::take(input), std::mem::take(output));
                        self.on_handshake_done(id, *connected, input, output, session);
                    }
                    Progress::Failed(reason) => {
                        log::trace!("Handshake with {} failed: {reason}", link.origin.address);
                        self.fail(id, None, session);
                    }
                }
            }
        }
        if self.output_len(id, session, |len, is_handshake| is_handshake || len >= MIN_WRITE_LEN) {
            self.write(id, usize::MAX, session);
        }
    }

    fn on_handshake_done(
        &mut self,
        id: LinkId,
        connected: handshake::Connected,
        input: Vec<u8>,
        output: Vec<u8>,
        session: &mut impl Session,
    ) {
        let torrent = session.find(&connected.info_hash).map(|(torrent, _)| torrent);
        let dht_port = session.settings().dht_port;
        let is_welcome = torrent.is_some_and(|torrent| {
            let Some(link) = self.links.get_mut(&id) else {
                return false;
            };
            let (node, origin) = (link.node, link.origin);
            let new = NewConnection { link: id, node, origin, connected, input, output, dht_port };
            link.stage = Stage::Connected(torrent);
            self.with_swarm(torrent, session, |swarm, cx| swarm.add_connection(new, cx))
                == Some(true)
        });
        if is_welcome {
            // The peer may have sent more than the handshake already.
            if let Some(torrent) = torrent {
                self.with_swarm(torrent, session, |swarm, cx| swarm.on_received(id, cx));
            }
        } else if let Some(link) = self.take_link(id) {
            self.bandwidth.remove(link.node);
        }
    }

    // --- Results from the disk

    /// Sends a block that was read. `data` is `None` if that has failed.
    pub fn on_block_read(
        &mut self,
        torrent: TorrentId,
        id: LinkId,
        request: BlockRequest,
        data: Option<&[u8]>,
        session: &mut impl Session,
    ) {
        self.with_swarm(torrent, session, |swarm, cx| {
            swarm.on_block_read(id, request, data, cx);
        });
        if self.output_len(id, session, |len, _| len >= MIN_WRITE_LEN) {
            self.write(id, usize::MAX, session);
            self.handle_utp(session);
        }
    }

    // --- Sending

    /// Checks how much waits to be sent. The second argument tells whether it is a handshake.
    fn output_len<S: Session>(
        &self,
        id: LinkId,
        session: &mut S,
        check: impl FnOnce(usize, bool) -> bool,
    ) -> bool {
        match self.links.get(&id).map(|link| &link.stage) {
            None => false,
            Some(Stage::Handshake(handshaking)) => check(handshaking.output.len(), true),
            Some(Stage::Connected(torrent)) => {
                let connection =
                    session.torrent(*torrent).and_then(|(swarm, _)| swarm.connection(id));
                check(connection.map_or(0, |connection| connection.stream.output().len()), false)
            }
        }
    }

    fn write<S: Session>(&mut self, id: LinkId, limit: usize, session: &mut S) -> usize {
        const UP: Direction = Direction::Up;
        let now_ms = self.now().ms;
        let Some(link) = self.links.get_mut(&id) else {
            return 0;
        };
        let node = link.node;
        let output = match &link.stage {
            Stage::Handshake(handshaking) => &handshaking.output[..],
            Stage::Connected(torrent) => {
                let connection =
                    session.torrent(*torrent).and_then(|(swarm, _)| swarm.connection(id));
                connection.map_or(&[][..], |connection| connection.stream.output())
            }
        };
        let wanted = limit.min(output.len());
        if wanted == 0 {
            return 0;
        }
        let max = self.bandwidth.clamp(node, UP, wanted);
        if max == 0 {
            self.set_enabled(id, UP, false);
            return 0;
        }
        let result = match &link.transport {
            Transport::Connecting(_) => Ok(0),
            Transport::Tcp(stream) => match stream.try_write(&output[..max]) {
                Ok(len) => Ok(len),
                Err(error) if is_temporary(&error) => Ok(0),
                Err(error) => Err(error.kind()),
            },
            Transport::Utp(socket) => Ok(self.utp.write(*socket, &output[..max], Instant::now())),
        };
        let has_more = result.is_ok_and(|len| len < output.len());
        let len = match result {
            Ok(len) => len,
            Err(error) => {
                self.fail(id, Some(error), session);
                return 0;
            }
        };
        if len > 0 {
            self.bandwidth.consume(node, UP, len, now_ms);
            match &mut link.stage {
                Stage::Handshake(handshaking) => drop(handshaking.output.drain(..len)),
                Stage::Connected(torrent) => {
                    let torrent = *torrent;
                    self.with_swarm(torrent, session, |swarm, cx| {
                        if let Some(connection) = swarm.connection_mut(id) {
                            let sent = connection.stream.remove_output(len);
                            swarm.on_sent(id, sent, cx);
                        }
                    });
                }
            }
        }
        if has_more {
            self.set_enabled(id, UP, true);
            self.wait_for(id, UP);
        }
        len
    }

    // --- uTP

    /// Handles a datagram. Returns whether it belongs to uTP.
    pub fn receive_utp(
        &mut self,
        data: &[u8],
        from: SocketAddress,
        session: &mut impl Session,
    ) -> bool {
        let is_utp = self.utp.receive(data, from, Instant::now());
        self.handle_utp(session);
        is_utp
    }

    /// Call this when no datagrams are left to receive.
    pub fn send_utp_acks(&mut self) {
        self.utp.send_pending_acks(Instant::now());
    }

    /// Resends lost packets. Call this about every 50 ms.
    pub fn check_utp_timeouts(&mut self, session: &mut impl Session) {
        self.utp.check_timeouts(Instant::now());
        self.handle_utp(session);
    }

    /// The next datagram to send. Ask after every call of another method.
    pub fn next_utp_datagram(&mut self) -> Option<Datagram> {
        self.utp.next_datagram()
    }

    fn handle_utp(&mut self, session: &mut impl Session) {
        while let Some(event) = self.utp.next_event() {
            if let UtpEvent::Accepted { id, from } = event {
                if session.settings().allows_utp {
                    self.add_incoming_link(Transport::Utp(id), from, session);
                } else {
                    self.utp.close(id, Instant::now());
                }
                continue;
            }
            let Some(&link) = self.by_utp.get(&event.id()) else {
                continue;
            };
            let is_enabled = |this: &Self, direction| {
                this.links.get(&link).is_some_and(|link| link.is_enabled[direction as usize])
            };
            match event {
                UtpEvent::Accepted { .. } => {}
                UtpEvent::Connected(_) => drop(self.write(link, usize::MAX, session)),
                UtpEvent::Readable(_) => {
                    if is_enabled(self, Direction::Down) {
                        self.read(link, usize::MAX, session);
                    }
                }
                UtpEvent::Writable(_) => {
                    if is_enabled(self, Direction::Up) {
                        self.write(link, usize::MAX, session);
                    }
                }
                UtpEvent::Eof(_) => {
                    self.read(link, usize::MAX, session);
                    self.fail(link, Some(ErrorKind::NotConnected), session);
                }
                UtpEvent::Failed(_, failure) => self.fail(link, Some(failure.into()), session),
            }
        }
    }

    // --- Regular work

    /// Does everything that has to happen from time to time. Call this every [`PULSE_MS`].
    pub fn pulse(&mut self, session: &mut impl Session) {
        let now_ms = self.now().ms;
        let torrents = session.torrent_ids();

        // Nobody should always be the first to choose blocks.
        let mut connected: Vec<(TorrentId, LinkId)> = self
            .links
            .iter()
            .filter_map(|(id, link)| match link.stage {
                Stage::Connected(torrent) => Some((torrent, *id)),
                Stage::Handshake(_) => None,
            })
            .collect();
        for index in (1..connected.len()).rev() {
            connected.swap(index, random::below(index + 1));
        }
        for (torrent, link) in connected {
            self.with_swarm(torrent, session, |swarm, cx| swarm.pulse(link, cx));
        }

        let is_due = |at_ms: &mut u64, interval| {
            let is_due = now_ms >= *at_ms;
            if is_due {
                *at_ms = now_ms + interval;
            }
            is_due
        };
        let rechokes = is_due(&mut self.rechoke_at_ms, RECHOKE_MS);
        let fetches = is_due(&mut self.webseeds_at_ms, WEBSEED_MS);
        let prunes = is_due(&mut self.prune_at_ms, PRUNE_MS);
        for &torrent in &torrents {
            self.with_swarm(torrent, session, |swarm, cx| {
                if swarm.is_running() {
                    if rechokes {
                        swarm.rechoke(cx);
                    }
                    if fetches {
                        swarm.pulse_webseeds(cx);
                    }
                }
                if prunes {
                    swarm.prune(cx);
                }
            });
        }

        self.allocate_bandwidth(session);

        for &torrent in &torrents {
            self.with_swarm(torrent, session, |swarm, cx| swarm.close_useless(cx));
        }
        self.end_slow_handshakes(session);
        self.enforce_peer_limit(session);
        self.connect_to_candidates(&torrents, session);
        self.handle_utp(session);
    }

    fn allocate_bandwidth(&mut self, session: &mut impl Session) {
        let mut bandwidth = std::mem::take(&mut self.bandwidth);
        let root = self.root;
        bandwidth.allocate(root, PULSE_MS, &mut Pulse { manager: self, session });
        self.bandwidth = bandwidth;
    }

    fn end_slow_handshakes(&mut self, session: &mut impl Session) {
        let now_ms = self.now().ms;
        let is_late = |link: &Link| match &link.stage {
            Stage::Handshake(handshaking) => handshaking.ends_at_ms <= now_ms,
            Stage::Connected(_) => false,
        };
        let late = self.links.iter().filter(|(_, link)| is_late(link)).map(|(id, _)| *id);
        for link in late.collect::<Vec<_>>() {
            self.fail(link, None, session);
        }
    }

    fn enforce_peer_limit(&mut self, session: &mut impl Session) {
        let limit = session.settings().peer_limit;
        let mut peers = Vec::new();
        for (id, link) in &self.links {
            if let Stage::Connected(torrent) = link.stage
                && let Some((swarm, host)) = session.torrent(torrent)
            {
                peers.push((Reverse(swarm.active_at(*id)), host.is_done(), torrent, *id));
            }
        }
        if peers.len() > limit {
            peers.sort_unstable();
            for (_, _, torrent, link) in peers.drain(limit..) {
                self.with_swarm(torrent, session, |swarm, cx| {
                    swarm.remove_peer(link, End::Other, cx);
                });
            }
        }
    }

    fn connect_to_candidates(&mut self, torrents: &[TorrentId], session: &mut impl Session) {
        if self.candidates.is_empty() {
            self.find_candidates(torrents, session);
        }
        let limit = session.settings().peer_limit;
        let keep = self.candidates.len().saturating_sub(MAX_ATTEMPTS_PER_PULSE);
        for (torrent, address) in self.candidates.split_off(keep).into_iter().rev() {
            let is_full = self.links.len() >= limit;
            let may_use_utp = self.with_swarm(torrent, session, |swarm, cx| {
                // Only downloads may use the last places.
                let may_connect = !is_full || !cx.host.is_done();
                may_connect.then(|| swarm.begin_connecting(address, cx)).flatten()
            });
            if let Some(may_use_utp) = may_use_utp.flatten() {
                let transports = session.settings().transports.iter().copied();
                let transports: Vec<_> = transports
                    .filter(|transport| may_use_utp || *transport != PreferredTransport::Utp)
                    .collect();
                self.connect(torrent, address, &transports, session);
            }
        }
    }

    fn find_candidates(&mut self, torrents: &[TorrentId], session: &mut impl Session) {
        // Some places are kept for those who want to connect to us.
        if self.peer_count() >= session.settings().peer_limit * 95 / 100 {
            return;
        }
        let mut candidates = Vec::new();
        for &torrent in torrents {
            let (priority, has_started_recently) = session.rank(torrent);
            let found = self.with_swarm(torrent, session, |swarm, cx| {
                swarm.candidates(priority, has_started_recently, cx)
            });
            candidates.extend(found.into_iter().flatten().map(|candidate| (torrent, candidate)));
        }
        candidates.sort_unstable_by_key(|(_, candidate)| candidate.score);
        candidates.truncate(MAX_CANDIDATES);
        self.candidates =
            candidates.iter().rev().map(|(id, candidate)| (*id, candidate.address)).collect();
    }
}

fn is_temporary(error: &io::Error) -> bool {
    matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted)
}

/// Transfers data while the bandwidth is being distributed.
struct Pulse<'a, S> {
    manager: &'a mut PeerManager,
    session: &'a mut S,
}

impl<S: Session> Pulse<'_, S> {
    /// Runs an action while the manager has its bandwidth tree back.
    fn with_bandwidth<R>(
        &mut self,
        bandwidth: &mut Bandwidth,
        action: impl FnOnce(&mut PeerManager, &mut S) -> R,
    ) -> R {
        std::mem::swap(bandwidth, &mut self.manager.bandwidth);
        let result = action(self.manager, self.session);
        std::mem::swap(bandwidth, &mut self.manager.bandwidth);
        result
    }
}

impl<S: Session> Transfer for Pulse<'_, S> {
    fn flush_messages(&mut self, bandwidth: &mut Bandwidth, peer: NodeId) {
        let Some(&id) = self.manager.by_node.get(&peer) else {
            return;
        };
        let len = match self.manager.links.get(&id).map(|link| &link.stage) {
            Some(Stage::Connected(torrent)) => self
                .session
                .torrent(*torrent)
                .and_then(|(swarm, _)| swarm.connection(id))
                .map_or(0, |connection| connection.stream.leading_messages_len()),
            Some(Stage::Handshake(handshaking)) => handshaking.output.len(),
            None => 0,
        };
        self.with_bandwidth(bandwidth, |manager, session| manager.write(id, len, session));
    }

    fn flush(
        &mut self,
        bandwidth: &mut Bandwidth,
        peer: NodeId,
        direction: Direction,
        limit: usize,
    ) -> usize {
        let Some(&id) = self.manager.by_node.get(&peer) else {
            return 0;
        };
        self.with_bandwidth(bandwidth, |manager, session| {
            manager.transfer(id, direction, limit, session)
        })
    }

    fn set_enabled(&mut self, peer: NodeId, direction: Direction, is_enabled: bool) {
        if let Some(&id) = self.manager.by_node.get(&peer) {
            self.manager.set_enabled(id, direction, is_enabled);
            if is_enabled && direction == Direction::Up {
                let has_output = |len, _| len > 0;
                if self.manager.output_len(id, self.session, has_output) {
                    self.manager.wait_for(id, direction);
                }
            }
        }
    }
}
