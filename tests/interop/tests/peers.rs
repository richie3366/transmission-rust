//! Exchanges torrents with the C++ daemon.

use std::fs;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::ops::Range;
use std::path::Path;
use std::time::{Duration, Instant};

use tokio::net::TcpListener;
use tr_base::bitfield::Bitfield;
use tr_base::block_info::BlockInfo;
use tr_base::net::{AddressFamily, Pex, SocketAddress};
use tr_base::types::{
    BlockIndex, ByteIndex, EncryptionMode, PeerFrom, PieceIndex, PreferredTransport, Priority,
    Sha1Digest, TorrentId,
};
use tr_base::values::{Scale, Speed};
use tr_crypto::encoding::{to_base64, to_hex};
use tr_crypto::hash::sha1;
use tr_interop::daemon::{Daemon, free_port, write_resume_file};
use tr_metainfo::builder::{Builder, Progress};
use tr_metainfo::metainfo::Metainfo;
use tr_net::sockets::{self, PeerSocketOptions};
use tr_net::udp::{self, UdpSockets};
use tr_peer::bandwidth::Direction;
use tr_peer::connection::Torrent as _;
use tr_peer::extensions::{HOLEPUNCH_ID, Handshake, METADATA_ID, MessageIds, PEX_ID};
use tr_peer::handshake;
use tr_peer::manager::{PULSE_MS, PeerManager, Session, Settings};
use tr_peer::messages::BlockRequest;
use tr_peer::swarm::{CheckedPiece, Host, LinkId, Swarm, Traffic};
use tr_peer::webseed::FilePosition;
use tr_variant::{Map, Variant};

use EncryptionMode::{ClearPreferred, EncryptionPreferred, EncryptionRequired};

const PEER_ID: [u8; 20] = *b"-TR4200-interoptests";
/// A lost µTP handshake leads to a new attempt over TCP, and peers are only unchoked every ten
/// seconds. Together this can take almost a minute.
const TIMEOUT: Duration = Duration::from_secs(90);
const SIZE: usize = 3_000_000;

/// A torrent file and what it describes.
#[derive(Clone)]
struct Sample {
    file: Vec<u8>,
    meta: Metainfo,
    contents: Vec<u8>,
}

impl Sample {
    fn new(name: &str, size: usize) -> Self {
        let folder = tempfile::tempdir().expect("a temporary folder");
        let path = folder.path().join(name);
        let mut state = u32::from_be_bytes(sha1(&[name.as_bytes()])[..4].try_into().expect("four"));
        let contents: Vec<u8> = (0..size)
            .map(|_| {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                state.to_be_bytes()[0]
            })
            .collect();
        fs::write(&path, &contents).expect("written");
        let mut builder = Builder::new(&path);
        builder.hash_pieces(&Progress::default()).expect("readable");
        let file = builder.to_bytes();
        let meta = Metainfo::parse(&file).expect("valid");
        Self { file, meta, contents }
    }

    fn name(&self) -> &str {
        self.meta.files.path(0)
    }
}

struct TorrentData {
    sample: Sample,
    /// Missing for a magnet link.
    info: Option<BlockInfo>,
    data: Vec<u8>,
    has_block: Vec<bool>,
    download_limit: Option<Speed>,
    port: u16,
    /// Results that the swarm does not know yet.
    read: Vec<(LinkId, BlockRequest, Vec<u8>)>,
    stored: Vec<CheckedPiece>,
}

impl TorrentData {
    fn range(span: Range<u64>) -> Range<usize> {
        let to_usize = |value| usize::try_from(value).expect("small");
        to_usize(span.start)..to_usize(span.end)
    }
}

/// What the peer code sees of a torrent.
struct View<'a>(&'a mut TorrentData);

impl tr_peer::connection::Torrent for View<'_> {
    fn block_info(&self) -> Option<&BlockInfo> {
        self.0.info.as_ref()
    }
    fn has_block(&self, block: BlockIndex) -> bool {
        self.0.has_block[block as usize]
    }
    fn has_piece(&self, piece: PieceIndex) -> bool {
        let info = &self.0.sample.meta.block_info;
        info.block_span_for_piece(piece).all(|block| self.has_block(block))
    }
    fn wants_piece(&self, _piece: PieceIndex) -> bool {
        true
    }
    fn pieces(&self) -> Bitfield {
        let count = self.0.sample.meta.block_info.piece_count();
        let mut pieces = Bitfield::new(count as usize);
        (0..count).for_each(|piece| pieces.assign(piece as usize, self.has_piece(piece)));
        pieces
    }
    fn is_done(&self) -> bool {
        self.0.info.is_some() && self.0.has_block.iter().all(|has| *has)
    }
    fn is_private(&self) -> bool {
        false
    }
    fn allows_pex(&self) -> bool {
        true
    }
    fn allows_holepunch(&self) -> bool {
        true
    }
    fn can_download(&self) -> bool {
        true
    }
    fn request_limit(&self) -> usize {
        2000
    }
    fn own_handshake(&self, peer: SocketAddress) -> Handshake {
        let info_dict = &self.0.sample.meta.info_dict;
        Handshake {
            ids: MessageIds { pex: PEX_ID, holepunch: HOLEPUNCH_ID, metadata: METADATA_ID },
            client: Some("Interop".to_owned()),
            port: Some(self.0.port),
            your_ip: Some(peer.address),
            request_limit: Some(2000),
            is_upload_only: Some(self.is_done()),
            metadata_size: self.0.info.and(info_dict.len().try_into().ok()),
            ..Handshake::default()
        }
    }
}

impl Host for View<'_> {
    fn info_hash(&self) -> Sha1Digest {
        self.0.sample.meta.info_hash
    }
    fn priority(&self, _piece: PieceIndex) -> Priority {
        Priority::Normal
    }
    fn sequential_from(&self) -> Option<PieceIndex> {
        None
    }
    fn can_upload(&self) -> bool {
        true
    }
    fn download_limit(&self) -> Option<Speed> {
        self.0.download_limit
    }
    fn peer_limit(&self) -> usize {
        50
    }
    fn upload_slots(&self) -> usize {
        8
    }
    fn own_address(&self, _family: AddressFamily) -> Option<IpAddr> {
        None
    }
    fn own_port(&self) -> u16 {
        self.0.port
    }
    fn is_own_address(&self, _address: SocketAddress) -> bool {
        false
    }
    fn is_blocked(&self, _address: IpAddr) -> bool {
        false
    }
    fn webseeds(&self) -> Vec<String> {
        Vec::new()
    }
    fn file_position(&self, _byte: ByteIndex) -> Option<FilePosition> {
        None
    }
    fn info_dict(&self) -> Option<Vec<u8>> {
        self.0.info.map(|_| self.0.sample.file[self.0.sample.meta.info_dict.clone()].to_vec())
    }
    fn receive_info_dict(&mut self, info_dict: &[u8]) -> bool {
        let is_right = sha1(&[info_dict]) == self.info_hash();
        if is_right {
            self.0.info = Some(self.0.sample.meta.block_info);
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
        let info = self.0.sample.meta.block_info;
        let span = info.byte_span_for_request(request.piece, request.offset, request.length);
        let data = self.0.data[TorrentData::range(span)].to_vec();
        self.0.read.push((link, request, data));
    }
    fn store_block(&mut self, block: BlockIndex, data: Vec<u8>) -> bool {
        let info = self.0.sample.meta.block_info;
        self.0.data[TorrentData::range(info.byte_span_for_block(block))].copy_from_slice(&data);
        self.0.has_block[block as usize] = true;
        let piece = info.block_loc(block).piece;
        if !self.has_piece(piece) {
            return true;
        }
        let hash = sha1(&[&self.0.data[TorrentData::range(info.byte_span_for_piece(piece))]]);
        let is_good = hash == self.0.sample.meta.piece_hashes[piece as usize];
        assert!(is_good, "a bad piece");
        self.0.stored.push(CheckedPiece { piece, is_good });
        true
    }
    fn on_traffic(&mut self, _traffic: Traffic) {}
}

struct FakeSession {
    settings: Settings,
    torrents: Vec<(Swarm, TorrentData)>,
}

impl FakeSession {
    fn position(&self, matches: impl Fn(&Sha1Digest) -> bool) -> Option<usize> {
        self.torrents.iter().position(|(_, data)| matches(&data.sample.meta.info_hash))
    }

    fn found(&self, index: usize) -> (TorrentId, handshake::Torrent) {
        let info_hash = self.torrents[index].1.sample.meta.info_hash;
        let id = TorrentId::try_from(index).expect("few");
        (id, handshake::Torrent { info_hash, peer_id: PEER_ID })
    }
}

impl Session for FakeSession {
    type Host<'a> = View<'a>;

    fn settings(&self) -> &Settings {
        &self.settings
    }
    fn is_blocked(&self, _address: IpAddr) -> bool {
        false
    }
    fn torrent_ids(&self) -> Vec<TorrentId> {
        (0..self.torrents.len()).map(|index| index.try_into().expect("few")).collect()
    }
    fn torrent(&mut self, id: TorrentId) -> Option<(&mut Swarm, View<'_>)> {
        let (swarm, data) = self.torrents.get_mut(usize::try_from(id).ok()?)?;
        Some((swarm, View(data)))
    }
    fn rank(&self, _id: TorrentId) -> (Priority, bool) {
        (Priority::Normal, true)
    }
    fn find(&self, info_hash: &Sha1Digest) -> Option<(TorrentId, handshake::Torrent)> {
        self.position(|hash| hash == info_hash).map(|index| self.found(index))
    }
    fn find_obfuscated(&self, hash: &Sha1Digest) -> Option<(TorrentId, handshake::Torrent)> {
        self.position(|own| handshake::obfuscate(own) == *hash).map(|index| self.found(index))
    }
}

/// The Rust side.
struct Program {
    manager: PeerManager,
    session: FakeSession,
    listener: TcpListener,
    udp: UdpSockets,
}

const LOCALHOST: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

impl Program {
    fn new(port: u16, encryption: EncryptionMode, transport: PreferredTransport) -> Self {
        let settings = Settings {
            encryption,
            allows_tcp: transport == PreferredTransport::Tcp,
            allows_utp: transport == PreferredTransport::Utp,
            transports: vec![PreferredTransport::Utp, PreferredTransport::Tcp],
            peer_limit: 200,
            bind_v4: LOCALHOST,
            bind_v6: Ipv6Addr::LOCALHOST.into(),
            socket: PeerSocketOptions::default(),
            dht_port: None,
        };
        let udp = UdpSockets::bind(&udp::Options {
            port,
            v4: Some(LOCALHOST),
            v6: None,
            is_utp_enabled: true,
            type_of_service: 0,
        });
        Self {
            manager: PeerManager::new(tr_utp::Options::default()),
            session: FakeSession { settings, torrents: Vec::new() },
            listener: sockets::listen(SocketAddress::new(LOCALHOST, port)).expect("listening"),
            udp,
        }
    }

    fn port(&self) -> u16 {
        self.listener.local_addr().expect("bound").port()
    }

    fn add(&mut self, sample: &Sample, is_seed: bool) -> TorrentId {
        let info = sample.meta.block_info;
        let data = TorrentData {
            sample: sample.clone(),
            info: Some(info),
            data: if is_seed { sample.contents.clone() } else { vec![0; sample.contents.len()] },
            has_block: vec![is_seed; info.block_count() as usize],
            download_limit: None,
            port: self.port(),
            read: Vec::new(),
            stored: Vec::new(),
        };
        self.add_data(data)
    }

    fn add_magnet(&mut self, sample: &Sample) -> TorrentId {
        let id = self.add(sample, false);
        self.session.torrents[usize::try_from(id).expect("valid")].1.info = None;
        id
    }

    fn add_data(&mut self, data: TorrentData) -> TorrentId {
        let root = self.manager.root();
        let swarm = Swarm::new(self.manager.bandwidth.add_torrent(root));
        self.session.torrents.push((swarm, data));
        let id = TorrentId::try_from(self.session.torrents.len() - 1).expect("few");
        self.manager.with_swarm(id, &mut self.session, |swarm, cx| swarm.start(cx));
        id
    }

    fn add_peer(&mut self, torrent: TorrentId, port: u16) {
        let peers = [Pex::new(SocketAddress::new(LOCALHOST, port))];
        let count = self.manager.with_swarm(torrent, &mut self.session, |swarm, cx| {
            swarm.add_peers(&peers, PeerFrom::Resume, cx)
        });
        assert_eq!(count, Some(1));
    }

    fn is_complete(&mut self, id: TorrentId) -> bool {
        let index = usize::try_from(id).expect("valid");
        let (_, data) = &mut self.session.torrents[index];
        View(&mut *data).is_done() && data.data == data.sample.contents
    }

    /// Works until `is_done`. Returns whether that was in time.
    async fn run_until(&mut self, mut is_done: impl FnMut(&mut Self) -> bool) -> bool {
        let deadline = Instant::now() + TIMEOUT;
        let mut pulse = tokio::time::interval(Duration::from_millis(PULSE_MS));
        let mut utp_check = tokio::time::interval(Duration::from_millis(50));
        // Checking takes long enough to slow transfers down.
        let mut check = tokio::time::interval(Duration::from_millis(100));
        let mut buffer = vec![0; 8192];
        while Instant::now() < deadline {
            let Self { manager, session, listener, udp } = self;
            tokio::select! {
                stream = listener.accept() => {
                    if let Ok((stream, _)) = stream {
                        manager.add_incoming(stream, session);
                    }
                }
                event = manager.next_event() => manager.handle(event, session),
                () = udp.readable() => {
                    while let Some((len, from)) = udp.try_receive(&mut buffer) {
                        manager.receive_utp(&buffer[..len], from, session);
                    }
                    manager.send_utp_acks();
                }
                _ = check.tick() => {
                    if is_done(self) {
                        return true;
                    }
                    continue;
                }
                _ = pulse.tick() => manager.pulse(session),
                _ = utp_check.tick() => manager.check_utp_timeouts(session),
            }
            for (index, id) in session.torrent_ids().into_iter().enumerate() {
                let data = &mut session.torrents[index].1;
                let (read, stored) =
                    (std::mem::take(&mut data.read), std::mem::take(&mut data.stored));
                manager.with_swarm(id, session, |swarm, cx| swarm.on_block_stored(&stored, cx));
                for (link, request, data) in read {
                    manager.on_block_read(id, link, request, Some(&data), session);
                }
            }
            while let Some(datagram) = manager.next_utp_datagram() {
                udp.send(&datagram.data, datagram.to);
            }
        }
        false
    }
}

/// Makes the daemon connect to us for this torrent.
fn introduce_us(folder: &Path, sample: &Sample, port: u16) {
    write_resume_file(&folder.join("config"), &to_hex(&sample.meta.info_hash), port);
}

fn add_to_daemon(daemon: &Daemon, sample: &Sample) {
    let mut arguments = Map::new();
    arguments.insert("metainfo", to_base64(&sample.file).as_str());
    let _ = daemon.rpc("torrent-add", arguments);
}

const MODES: [EncryptionMode; 3] = [ClearPreferred, EncryptionPreferred, EncryptionRequired];

/// Both sides upload one torrent and download another, for each of our encryption modes.
async fn exchange(daemon_mode: EncryptionMode, transport: PreferredTransport) {
    struct Setup {
        mode: EncryptionMode,
        port: u16,
        /// We download this one.
        down: Sample,
        up: Sample,
        we_begin: [bool; 2],
    }

    // Someone who prefers plain connections does not try another kind if that is refused.
    let can_begin = |from, to| (from, to) != (ClearPreferred, EncryptionRequired);
    let setups: Vec<_> = MODES
        .into_iter()
        .map(|mode| Setup {
            mode,
            port: free_port(),
            down: Sample::new(&format!("down {mode:?}"), SIZE),
            up: Sample::new(&format!("up {mode:?}"), SIZE),
            we_begin: [can_begin(mode, daemon_mode), !can_begin(daemon_mode, mode)],
        })
        .collect();

    let daemon = Daemon::start(|settings, folder| {
        settings.insert("encryption", Variant::Int(daemon_mode as i64));
        settings.insert("tcp-enabled", transport == PreferredTransport::Tcp);
        settings.insert("utp-enabled", transport == PreferredTransport::Utp);
        for setup in &setups {
            let path = folder.path().join("downloads").join(setup.down.name());
            fs::write(path, &setup.down.contents).expect("written");
            for (sample, we_begin) in [&setup.down, &setup.up].into_iter().zip(setup.we_begin) {
                if !we_begin {
                    introduce_us(folder.path(), sample, setup.port);
                }
            }
        }
    });

    let run = async |setup: &Setup| {
        let mut program = Program::new(setup.port, setup.mode, transport);
        let ids = [program.add(&setup.down, false), program.add(&setup.up, true)];
        add_to_daemon(&daemon, &setup.down);
        add_to_daemon(&daemon, &setup.up);
        if setup.we_begin[0] {
            program.add_peer(ids[0], daemon.peer_port);
        }
        if setup.we_begin[1] {
            // The daemon refuses a uTP connection while another one from the same address, which
            // includes the port, is in its handshake.
            program.run_until(|program| program.manager.peer_count() > 0).await;
            program.add_peer(ids[1], daemon.peer_port);
        }
        let path = daemon.downloads().join(setup.up.name());
        let is_done = |program: &mut Program| {
            program.is_complete(ids[0])
                && fs::read(&path).is_ok_and(|contents| contents == setup.up.contents)
        };
        let is_done = program.run_until(is_done).await;
        assert!(
            is_done,
            "{:?}: downloaded: {}, uploaded: {}\n{}",
            setup.mode,
            program.is_complete(ids[0]),
            fs::read(&path).is_ok_and(|contents| contents == setup.up.contents),
            daemon.log(),
        );
    };
    tokio::join!(run(&setups[0]), run(&setups[1]), run(&setups[2]));
}

macro_rules! exchange_tests {
    ($($name:ident: $mode:ident over $transport:ident;)*) => {
        $(
            #[tokio::test]
            #[ignore = "needs the C++ build"]
            async fn $name() {
                exchange($mode, PreferredTransport::$transport).await;
            }
        )*
    };
}

exchange_tests! {
    clear_over_tcp: ClearPreferred over Tcp;
    clear_over_utp: ClearPreferred over Utp;
    preferred_over_tcp: EncryptionPreferred over Tcp;
    preferred_over_utp: EncryptionPreferred over Utp;
    required_over_tcp: EncryptionRequired over Tcp;
    required_over_utp: EncryptionRequired over Utp;
}

/// Our download starts as a magnet link, and so does that of the daemon.
#[tokio::test]
#[ignore = "needs the C++ build"]
async fn descriptions_are_exchanged() {
    let (down, up) = (Sample::new("magnet down", SIZE), Sample::new("magnet up", SIZE));
    let port = free_port();
    let daemon = Daemon::start(|_, folder| {
        let path = folder.path().join("downloads").join(down.name());
        fs::write(path, &down.contents).expect("written");
        introduce_us(folder.path(), &up, port);
    });
    let mut program = Program::new(port, EncryptionPreferred, PreferredTransport::Tcp);
    program.session.settings.allows_utp = true;
    let id = program.add_magnet(&down);
    program.add_peer(id, daemon.peer_port);
    program.add(&up, true);
    add_to_daemon(&daemon, &down);
    let mut arguments = Map::new();
    let hash = to_hex(&up.meta.info_hash);
    arguments.insert("filename", format!("magnet:?xt=urn:btih:{hash}").as_str());
    let _ = daemon.rpc("torrent-add", arguments);

    let path = daemon.downloads().join(up.name());
    let is_done = |program: &mut Program| {
        program.is_complete(id) && fs::read(&path).is_ok_and(|contents| contents == up.contents)
    };
    assert!(program.run_until(is_done).await, "{}", daemon.log());
}

/// Downloads or uploads with a limit, and returns the average speed in bytes per second.
#[expect(clippy::cast_precision_loss, reason = "only the magnitude matters")]
async fn measure(direction: Direction, transport: PreferredTransport, limit: u64) -> f64 {
    const LIMITED_SIZE: usize = 3_000_000;
    let sample = Sample::new("limited", LIMITED_SIZE);
    let is_upload = direction == Direction::Up;
    let daemon = Daemon::start(|_, folder| {
        if !is_upload {
            let path = folder.path().join("downloads").join(sample.name());
            fs::write(path, &sample.contents).expect("written");
        }
    });
    let mut program = Program::new(free_port(), EncryptionPreferred, transport);
    let root = program.manager.root();
    let limit = Speed::new(limit, Scale::Kilo);
    program.manager.bandwidth.set_limit(root, direction, Some(limit));
    let id = program.add(&sample, is_upload);
    program.session.torrents[0].1.download_limit = (!is_upload).then_some(limit);
    program.add_peer(id, daemon.peer_port);
    add_to_daemon(&daemon, &sample);

    let path = daemon.downloads().join(sample.name());
    let mut started_at = None;
    let is_done = |program: &mut Program| {
        let now = program.manager.now().ms;
        let speed = program.manager.bandwidth.piece_speed(root, direction, now);
        if started_at.is_none() && !speed.is_zero() {
            started_at = Some(Instant::now());
        }
        if is_upload {
            fs::read(&path).is_ok_and(|contents| contents == sample.contents)
        } else {
            program.is_complete(id)
        }
    };
    assert!(program.run_until(is_done).await, "{}", daemon.log());
    LIMITED_SIZE as f64 / started_at.expect("started").elapsed().as_secs_f64()
}

#[tokio::test]
#[ignore = "needs the C++ build"]
async fn speed_limits_are_kept() {
    let speeds = tokio::join!(
        measure(Direction::Down, PreferredTransport::Tcp, 500),
        measure(Direction::Up, PreferredTransport::Tcp, 500),
        measure(Direction::Down, PreferredTransport::Utp, 500),
        measure(Direction::Up, PreferredTransport::Utp, 500),
    );
    for speed in [speeds.0, speeds.1, speeds.2, speeds.3] {
        assert!((400_000.0..=600_000.0).contains(&speed), "{speeds:?}");
    }
}
