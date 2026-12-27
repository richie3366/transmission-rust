//! What torrents and peers need from the session.
//!
//! The code for peers does not know files, settings or trackers. It sees one torrent through a
//! [`View`].

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::net::IpAddr;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use tr_base::bitfield::Bitfield;
use tr_base::block_info::BlockInfo;
use tr_base::net::{AddressExt, AddressFamily, SocketAddress};
use tr_base::strings::strip;
use tr_base::types::{
    BlockIndex, ByteIndex, Direction, EncryptionMode, LimitMode, PieceIndex, Priority, Sha1Digest,
    Timestamp, TorrentId,
};
use tr_base::values::Speed;
use tr_base::version::VERSION;
use tr_metainfo::raw::RawTorrent;
use tr_metainfo::{AnnounceList, Metainfo};
use tr_net::blocklist::Blocklists;
use tr_net::public_address::PublicAddresses;
use tr_net::sockets::PeerSocketOptions;
use tr_peer::connection;
use tr_peer::extensions::{HOLEPUNCH_ID, Handshake, METADATA_ID, MessageIds, PEX_ID};
use tr_peer::handshake;
use tr_peer::manager;
use tr_peer::messages::BlockRequest;
use tr_peer::swarm::{Host, LinkId, Swarm, Traffic};
use tr_peer::webseed::FilePosition;
use tr_tracker::announcer::{self, Announcer};

use crate::alt_speeds::AltSpeeds;
use crate::disk::Disk;
use crate::resume;
use crate::session::files::Stored;
use crate::settings::SessionSettings;
use crate::stats::Stats;
use crate::storage::FileOptions;
use crate::torrent::{Torrent, VerifyState};

/// A torrent counts as new for this many seconds after its start.
const RECENT_START: Timestamp = 120;

/// The current Unix time.
#[must_use]
pub fn unix_time() -> Timestamp {
    let time = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    time.as_secs().try_into().unwrap_or(Timestamp::MAX)
}

/// Where the session keeps its files.
#[derive(Clone, Debug)]
pub struct Folders {
    pub config: PathBuf,
    pub resume: PathBuf,
    pub torrents: PathBuf,
    pub blocklists: PathBuf,
}

impl Folders {
    /// Names the folders and creates them.
    #[must_use]
    pub fn new(config: PathBuf) -> Self {
        // Linux is the only system where the case of these names matters.
        let is_lowercase = !cfg!(any(target_os = "macos", windows));
        let folder = |name: &str| {
            let folder =
                config.join(if is_lowercase { name.to_lowercase() } else { name.to_owned() });
            if let Err(error) = std::fs::create_dir_all(&folder) {
                log::error!("Couldn't create '{}': {error}", folder.display());
            }
            folder
        };
        Self {
            resume: folder("Resume"),
            torrents: folder("Torrents"),
            blocklists: folder("blocklists"),
            config,
        }
    }
}

/// The parts of a session that torrents use.
pub struct Shared {
    pub folders: Folders,
    pub settings: SessionSettings,
    /// Derived from the settings.
    pub(crate) peer_settings: manager::Settings,
    pub(crate) default_trackers: AnnounceList,
    pub alt_speeds: AltSpeeds,
    pub(crate) disk: Disk,
    pub stats: Stats,
    pub(crate) blocklists: Blocklists,
    pub(crate) addresses: PublicAddresses,
    pub(crate) announcer: Announcer,
    /// The port that we listen on.
    pub(crate) local_port: u16,
    /// The port that others can connect to. A router may use another one than we do.
    pub(crate) public_port: u16,
    /// Magnet links whose description has just arrived. They are handled after the current work
    /// with their peers.
    pub(crate) described: VecDeque<TorrentId>,
}

impl Shared {
    #[must_use]
    pub fn file_options(&self) -> FileOptions {
        FileOptions {
            preallocation: self.settings.preallocation,
            marks_partial_files: self.settings.rename_partial_files,
        }
    }

    /// The speed limit for all torrents together.
    #[must_use]
    pub fn active_speed_limit(&self, direction: Direction) -> Option<Speed> {
        if self.alt_speeds.is_active() {
            return Some(self.alt_speeds.settings().speed_limit(direction));
        }
        let is_limited = self.settings.is_speed_limited(direction);
        is_limited.then(|| self.settings.speed_limit(direction))
    }

    /// Whether a torrent may transfer data. A limit of zero stops all transfers.
    fn is_transfer_allowed(&self, torrent: &Torrent, direction: Direction) -> bool {
        let own = torrent.active_limit(direction);
        let session =
            self.active_speed_limit(direction).filter(|_| torrent.honors_session_limits());
        torrent.is_running && own.into_iter().chain(session).all(|limit| !limit.is_zero())
    }

    /// Updates what is derived from the settings.
    pub(crate) fn update_peer_settings(&mut self) {
        let settings = &self.settings;
        let algorithm = strip(&settings.peer_congestion_algorithm);
        self.peer_settings = manager::Settings {
            encryption: settings.encryption,
            allows_tcp: settings.tcp_enabled,
            allows_utp: settings.utp_enabled,
            transports: settings.preferred_transports.clone(),
            peer_limit: settings.peer_limit_global,
            bind_v4: self.addresses.bind_address(AddressFamily::V4),
            bind_v6: self.addresses.bind_address(AddressFamily::V6),
            socket: PeerSocketOptions {
                type_of_service: settings.peer_socket_diffserv.0.into(),
                congestion_algorithm: (!algorithm.is_empty()).then(|| algorithm.to_owned()),
            },
            dht_port: settings.dht_enabled.then_some(self.local_port),
        };
    }

    /// The ratio at which a torrent stops seeding.
    #[must_use]
    pub fn ratio_limit(&self, torrent: &Torrent) -> Option<f64> {
        match torrent.ratio_limit() {
            (LimitMode::Single, limit) => Some(limit),
            (LimitMode::Global, _) => {
                self.settings.seed_ratio_limited.then_some(self.settings.seed_ratio_limit)
            }
            (LimitMode::Unlimited, _) => None,
        }
    }

    /// The minutes without uploads after which a torrent stops seeding.
    #[must_use]
    pub fn idle_limit(&self, torrent: &Torrent) -> Option<u16> {
        match torrent.idle_limit() {
            (LimitMode::Single, minutes) => Some(minutes),
            (LimitMode::Global, _) => {
                let settings = &self.settings;
                settings.idle_seeding_limit_enabled.then_some(settings.idle_seeding_limit.0)
            }
            (LimitMode::Unlimited, _) => None,
        }
    }
}

/// A torrent with its peers.
pub struct Entry {
    pub swarm: Swarm,
    pub torrent: Torrent,
}

/// Everything that peers can reach.
pub struct Core {
    pub shared: Shared,
    pub(crate) entries: BTreeMap<TorrentId, Entry>,
    pub(crate) by_hash: HashMap<Sha1Digest, TorrentId>,
    /// By [`handshake::obfuscate`] of the hash.
    pub(crate) by_obfuscated_hash: HashMap<Sha1Digest, TorrentId>,
}

impl Core {
    #[must_use]
    pub fn torrent(&self, id: TorrentId) -> Option<&Torrent> {
        self.entries.get(&id).map(|entry| &entry.torrent)
    }

    fn identity(&self, id: TorrentId) -> Option<(TorrentId, handshake::Torrent)> {
        let torrent = self.torrent(id).filter(|torrent| torrent.is_running)?;
        let (info_hash, peer_id) = (torrent.info_hash(), torrent.peer_id);
        Some((id, handshake::Torrent { info_hash, peer_id }))
    }
}

impl manager::Session for Core {
    type Host<'a> = View<'a>;

    fn settings(&self) -> &manager::Settings {
        &self.shared.peer_settings
    }

    fn is_blocked(&self, address: IpAddr) -> bool {
        self.shared.blocklists.contains(address)
    }

    fn torrent_ids(&self) -> Vec<TorrentId> {
        self.entries.keys().copied().collect()
    }

    fn torrent(&mut self, id: TorrentId) -> Option<(&mut Swarm, View<'_>)> {
        let Entry { swarm, torrent } = self.entries.get_mut(&id)?;
        Some((swarm, View { torrent, shared: &mut self.shared }))
    }

    fn rank(&self, id: TorrentId) -> (Priority, bool) {
        self.torrent(id).map_or((Priority::Normal, false), |torrent| {
            let is_recent = unix_time() - torrent.dates.started <= RECENT_START;
            (torrent.priority(), is_recent)
        })
    }

    fn find(&self, info_hash: &Sha1Digest) -> Option<(TorrentId, handshake::Torrent)> {
        self.identity(*self.by_hash.get(info_hash)?)
    }

    fn find_obfuscated(&self, hash: &Sha1Digest) -> Option<(TorrentId, handshake::Torrent)> {
        self.identity(*self.by_obfuscated_hash.get(hash)?)
    }
}

/// What trackers are told about a torrent.
pub(crate) fn tracker_state(torrent: &Torrent) -> announcer::TorrentState {
    announcer::TorrentState {
        is_running: torrent.is_running,
        is_done: torrent.is_done(),
        is_partial_seed: torrent.is_done() && !torrent.is_seed(),
        left: torrent.has_metainfo().then(|| torrent.left_until_done()),
        peer_id: torrent.peer_id,
        key: torrent.announce_key,
    }
}

/// Provides torrents to the announcer, which is a part of [`Shared`] itself.
pub(crate) struct TrackerSource<'a> {
    pub entries: &'a BTreeMap<TorrentId, Entry>,
    pub port: u16,
}

impl announcer::Torrents for TrackerSource<'_> {
    fn state(&self, id: TorrentId) -> Option<announcer::TorrentState> {
        self.entries.get(&id).map(|entry| tracker_state(&entry.torrent))
    }

    fn peer_port(&self) -> u16 {
        self.port
    }
}

/// One torrent, as the code for peers sees it.
pub struct View<'a> {
    pub torrent: &'a mut Torrent,
    pub shared: &'a mut Shared,
}

impl View<'_> {
    /// Creates a torrent file from a description that peers have sent.
    fn describe(&self, info_dict: &[u8]) -> Result<Metainfo, String> {
        let meta = self.torrent.meta();
        let mut file = RawTorrent::default();
        file.set_trackers(&meta.trackers);
        if !meta.webseeds.is_empty() {
            file.set("url-list", &meta.webseeds.clone().into());
        }
        file.set_encoded("info", info_dict);
        let contents = file.to_bytes();
        let described = Metainfo::parse(&contents).map_err(|error| error.to_string())?;
        // The hash was right, but the data may have more than one value.
        if contents.get(described.info_dict.clone()) != Some(info_dict) {
            return Err("it is not a single value".to_owned());
        }
        let folder = &self.shared.folders.torrents;
        tr_fs::file::save(&resume::files::path(folder, &described, "torrent"), &contents)
            .map_err(|error| error.to_string())?;
        resume::files::remove(folder, meta, "magnet");
        Ok(described)
    }
}

impl connection::Torrent for View<'_> {
    fn block_info(&self) -> Option<&BlockInfo> {
        self.torrent.has_metainfo().then(|| self.torrent.block_info())
    }

    fn has_block(&self, block: BlockIndex) -> bool {
        self.torrent.completion().has_block(block) || self.torrent.is_block_pending(block)
    }

    fn has_piece(&self, piece: PieceIndex) -> bool {
        self.torrent.completion().has_piece(piece)
    }

    fn wants_piece(&self, piece: PieceIndex) -> bool {
        self.torrent.wants_piece(piece)
    }

    fn pieces(&self) -> Bitfield {
        self.torrent.completion().pieces()
    }

    fn is_done(&self) -> bool {
        self.torrent.is_done()
    }

    fn is_private(&self) -> bool {
        self.torrent.is_private()
    }

    fn allows_pex(&self) -> bool {
        !self.is_private() && self.shared.settings.pex_enabled
    }

    fn allows_holepunch(&self) -> bool {
        !self.is_private() && self.shared.settings.utp_enabled
    }

    fn can_download(&self) -> bool {
        // The first look at the files of a torrent may show that it is complete already.
        self.torrent.verify_state == VerifyState::None
            && self.can_use_files()
            && self.shared.is_transfer_allowed(self.torrent, Direction::Down)
    }

    fn request_limit(&self) -> usize {
        self.shared.settings.reqq
    }

    fn own_handshake(&self, peer: SocketAddress) -> Handshake {
        let Shared { settings, addresses, .. } = &*self.shared;
        let own_address = |family| {
            let address = if peer.address.is_global_unicast() {
                addresses.global(family)
            } else {
                Some(addresses.bind_address(family))
            };
            address.filter(|address| !address.is_unspecified())
        };
        let is_public = !self.is_private();
        let id = |is_supported, id| if is_supported { id } else { 0 };
        let info_dict_len = self.torrent.meta().info_dict.len();
        let knows_metadata = is_public && self.torrent.has_metainfo() && info_dict_len > 0;
        Handshake {
            ids: MessageIds {
                pex: id(self.allows_pex(), PEX_ID),
                holepunch: id(self.allows_holepunch(), HOLEPUNCH_ID),
                metadata: id(is_public, METADATA_ID),
            },
            client: Some(format!("Transmission {VERSION}")),
            prefers_encryption: Some(settings.encryption != EncryptionMode::ClearPreferred),
            port: Some(self.shared.public_port),
            ipv4: own_address(AddressFamily::V4).and_then(|address| match address {
                IpAddr::V4(address) => Some(address),
                IpAddr::V6(_) => None,
            }),
            ipv6: own_address(AddressFamily::V6).and_then(|address| match address {
                IpAddr::V6(address) => Some(address),
                IpAddr::V4(_) => None,
            }),
            your_ip: Some(peer.address),
            request_limit: Some(settings.reqq),
            is_upload_only: Some(self.is_done()),
            metadata_size: knows_metadata.then(|| info_dict_len.try_into().ok()).flatten(),
        }
    }
}

impl Host for View<'_> {
    fn info_hash(&self) -> Sha1Digest {
        self.torrent.info_hash()
    }

    fn priority(&self, piece: PieceIndex) -> Priority {
        self.torrent.piece_priority(piece)
    }

    fn sequential_from(&self) -> Option<PieceIndex> {
        self.torrent.is_sequential().then(|| self.torrent.sequential_from())
    }

    fn can_upload(&self) -> bool {
        self.shared.is_transfer_allowed(self.torrent, Direction::Up)
    }

    fn download_limit(&self) -> Option<Speed> {
        let own = self.torrent.active_limit(Direction::Down);
        let session = self.shared.active_speed_limit(Direction::Down);
        let session = session.filter(|_| self.torrent.honors_session_limits());
        own.into_iter().chain(session).min()
    }

    fn peer_limit(&self) -> usize {
        self.torrent.peer_limit().into()
    }

    fn upload_slots(&self) -> usize {
        self.shared.settings.upload_slots_per_torrent
    }

    fn own_address(&self, family: AddressFamily) -> Option<IpAddr> {
        self.shared.addresses.global(family)
    }

    fn own_port(&self) -> u16 {
        self.shared.public_port
    }

    fn is_own_address(&self, address: SocketAddress) -> bool {
        let addresses = &self.shared.addresses;
        let family = address.family();
        let own = [
            addresses.global(family),
            // This one is known earlier.
            addresses.source(family),
            Some(addresses.bind_address(family)).filter(|address| !address.is_unspecified()),
        ];
        address.port == self.shared.public_port && own.contains(&Some(address.address))
    }

    fn is_blocked(&self, address: IpAddr) -> bool {
        self.shared.blocklists.contains(address)
    }

    fn webseeds(&self) -> Vec<String> {
        self.torrent.meta().webseeds.clone()
    }

    fn file_position(&self, byte: ByteIndex) -> Option<FilePosition> {
        let (file, offset) = self.torrent.map().file_offset(byte)?;
        let files = &self.torrent.meta().files;
        let path = files.path(file).to_owned();
        Some(FilePosition { path, offset, file_size: files.size(file) })
    }

    fn info_dict(&self) -> Option<Vec<u8>> {
        let meta = self.torrent.meta();
        let path = resume::files::path(&self.shared.folders.torrents, meta, "torrent");
        let contents = std::fs::read(&path)
            .inspect_err(|error| log::warn!("Couldn't read '{}': {error}", path.display()))
            .ok()?;
        contents.get(meta.info_dict.clone()).map(<[u8]>::to_vec)
    }

    fn receive_info_dict(&mut self, info_dict: &[u8]) -> bool {
        if tr_crypto::hash::sha1(&[info_dict]) != self.torrent.info_hash() {
            return false;
        }
        match self.describe(info_dict) {
            Ok(meta) => {
                self.torrent.set_metainfo(meta);
                self.shared.described.push_back(self.torrent.id());
                true
            }
            Err(error) => {
                log::warn!(
                    "{}: Couldn't parse magnet metainfo: '{error}'. Redownloading metadata",
                    self.torrent.name()
                );
                false
            }
        }
    }

    fn can_use_files(&self) -> bool {
        !self.torrent.is_moving
    }

    fn accepts_data(&self) -> bool {
        !self.shared.disk.is_full()
    }

    fn read_block(&mut self, link: LinkId, request: BlockRequest) {
        let options = self.shared.file_options();
        let (id, info_hash) = (self.torrent.id(), self.torrent.info_hash());
        let piece = request.piece;
        if !self.torrent.checked_pieces().test(piece as usize)
            && self.torrent.pending_checks.insert(piece)
        {
            let storage = self.torrent.storage();
            self.shared.disk.run(
                info_hash,
                move |files| storage.check_piece(piece, files, options),
                move |session, is_good| session.on_piece_checked(id, piece, is_good),
            );
        }
        let info = self.torrent.block_info();
        let span = info.byte_span_for_request(piece, request.offset, request.length);
        let storage = self.torrent.storage();
        self.shared.disk.run(
            info_hash,
            move |files| {
                let mut data = vec![0; request.length as usize];
                storage.read(span.start, &mut data, files, options).map(|()| data)
            },
            move |session, result| session.on_block_read(id, link, request, result),
        );
    }

    fn store_block(&mut self, block: BlockIndex, data: Vec<u8>) -> bool {
        if !self.can_use_files() {
            return false;
        }
        let options = self.shared.file_options();
        let (id, info_hash) = (self.torrent.id(), self.torrent.info_hash());
        let start = self.torrent.block_info().block_loc(block).byte;
        let pieces = self.torrent.begin_storing(block);
        let storage = self.torrent.storage();
        let len = data.len();
        self.shared.disk.waiting_bytes += len;
        self.shared.disk.run(
            info_hash,
            move |files| {
                let created = storage.write(start, &data, files, options)?;
                let check = |piece| (piece, storage.check_piece(piece, files, options));
                Ok(Stored { created, checked: pieces.into_iter().map(check).collect() })
            },
            move |session, result| session.on_block_stored(id, block, len, result),
        );
        true
    }

    fn on_traffic(&mut self, traffic: Traffic) {
        let (torrent, shared) = (&mut *self.torrent, &mut *self.shared);
        let mut announce = |kind, bytes| shared.announcer.add_traffic(torrent.id(), kind, bytes);
        match traffic {
            Traffic::Uploaded(bytes) => {
                let bytes = bytes as u64;
                announce(announcer::Traffic::Uploaded, bytes);
                torrent.uploaded.add(bytes);
                shared.stats.add_uploaded(bytes);
            }
            Traffic::Downloaded(bytes) => {
                let bytes = bytes as u64;
                torrent.downloaded.add(bytes);
                shared.stats.add_downloaded(bytes);
            }
            Traffic::Verified(bytes) => {
                announce(announcer::Traffic::Downloaded, bytes.into());
                return;
            }
            Traffic::Corrupt(bytes) => {
                announce(announcer::Traffic::Corrupt, bytes.into());
                return;
            }
        }
        let now = unix_time();
        torrent.dates.active = now;
        torrent.mark_changed(now);
        torrent.set_dirty(true);
    }
}
