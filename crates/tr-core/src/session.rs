//! The session: all torrents and what happens to them.
//!
//! A session lives on one thread. Other threads reach it through a
//! [`SessionHandle`](crate::handle::SessionHandle).

mod add;
mod network;
mod stat;

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io;
use std::path::{Path, PathBuf};

use tokio::sync::mpsc;
use tr_base::error_text::describe;
use tr_base::strings::strip;
use tr_base::types::{
    Completeness, Direction, FileIndex, LimitMode, PieceIndex, Priority, Script, Timestamp,
    TorrentId,
};
use tr_base::values::Speed;
use tr_base::version::VERSION;
use tr_fs::folder_lock::FolderLock;
use tr_fs::open_files::OpenFiles;
use tr_fs::{subprocess, torrent_files};
use tr_metainfo::AnnounceList;
use tr_net::blocklist::Blocklists;
use tr_peer::bandwidth::NodeId;
use tr_peer::manager::PeerManager;
use tr_peer::swarm::{Context, Swarm};
use tr_tracker::Event as TrackerEvent;
use tr_tracker::announcer::{Announcer, TrackerView};
use tr_variant::Map;

pub use self::add::{AddError, AddOptions, Source};
use self::network::Network;
use self::stat::SmoothSpeed;
pub use self::stat::{Eta, FileView, TorrentStat};
use crate::alt_speeds::AltSpeeds;
use crate::groups::{self, Group, Limit};
use crate::queue::{self, Queue};
use crate::resume;
use crate::settings::{self, AltSpeedSettings, RpcSettings, SessionSettings, Settings};
use crate::shared::{Core, Folders, FollowUp, Shared, View, tracker_state, unix_time};
use crate::stats::Stats;
use crate::torrent::{Activity, Problem, Torrent, VerifyState};
use crate::verify::{self, Verifier};

/// Something that clients may want to know at once.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Notification {
    Added(TorrentId),
    Removed(TorrentId),
    /// The description of a magnet link has arrived.
    Described(TorrentId),
    CompletenessChanged {
        torrent: TorrentId,
        completeness: Completeness,
        was_running: bool,
    },
    /// A waiting torrent was started.
    QueueStarted(TorrentId),
    RatioLimitReached(TorrentId),
    IdleLimitReached(TorrentId),
    /// All files of a torrent were checked.
    Verified(TorrentId),
    AltSpeedsChanged {
        is_active: bool,
        by_user: bool,
    },
    PortForwardingChanged,
}

pub struct Session {
    pub(crate) core: Core,
    peers: PeerManager,
    network: Network,
    queue: Queue,
    groups: Vec<(Group, NodeId)>,
    verifier: Verifier,
    verify_count: u64,
    /// The number of the current job of each torrent.
    verify_jobs: HashMap<TorrentId, u64>,
    rpc_settings: RpcSettings,
    speeds: HashMap<TorrentId, SmoothSpeed>,
    last_id: TorrentId,
    removed: Vec<(TorrentId, Timestamp)>,
    loaded_at: Timestamp,
    is_closing: bool,
    subscribers: Vec<mpsc::UnboundedSender<Notification>>,
    /// `None` if another program uses the folder.
    lock: Option<FolderLock>,
}

/// Adds the context that the methods of a swarm need.
macro_rules! with_swarm {
    ($self:ident, $id:expr, $action:expr) => {
        $self.peers.with_swarm($id, &mut $self.core, $action)
    };
}

impl Session {
    /// Creates a session. This must be called within a Tokio runtime.
    ///
    /// `settings` are those of [`settings::load_map`]. No torrents are loaded yet.
    #[must_use]
    pub fn new(config_dir: PathBuf, settings: &Map) -> Self {
        if let Err(error) = std::fs::create_dir_all(&config_dir) {
            log::error!("Couldn't create '{}': {error}", config_dir.display());
        }
        // The lock comes before anything is written.
        let lock = FolderLock::acquire(&config_dir);
        if lock.is_none() {
            log::warn!("Another program may be using '{}'", config_dir.display());
        }
        log::info!("Transmission version {VERSION} starting");

        let mut loaded = Settings::default();
        loaded.load(settings);
        let now = unix_time();
        let folders = Folders::new(config_dir);
        let session = &loaded.session;
        let addresses = network::public_addresses(session);
        let mut shared = Shared {
            peer_settings: network::initial_peer_settings(),
            default_trackers: AnnounceList::parse(&session.default_trackers).unwrap_or_default(),
            alt_speeds: AltSpeeds::default(),
            files: OpenFiles::new(),
            stats: Stats::load(&folders.config, now),
            blocklists: Blocklists::load(&folders.blocklists, session.blocklist_enabled),
            announcer: Announcer::new(session.scrape_paused_torrents_enabled),
            addresses,
            local_port: 0,
            public_port: 0,
            follow_ups: VecDeque::new(),
            settings: loaded.session.clone(),
            folders,
        };
        shared.alt_speeds.set_settings(loaded.alt_speeds.clone(), now);

        let mut peers = PeerManager::new(network::utp_options());
        let saved_groups = groups::load(&shared.folders.config);
        let network = Network::new(&shared);
        let events = network.sender();
        let verifier = Verifier::new(move |torrent, number, event| {
            // Nobody listens any more when the program ends.
            let _ = events.send(network::Internal::Verify { torrent, number, event });
        });
        let root = peers.root();
        let mut session = Self {
            groups: saved_groups
                .into_iter()
                .map(|group| (group, peers.bandwidth.add_group(Some(root))))
                .collect(),
            core: Core {
                shared,
                entries: BTreeMap::new(),
                by_hash: HashMap::new(),
                by_obfuscated_hash: HashMap::new(),
            },
            peers,
            network,
            queue: Queue::default(),
            verifier,
            verify_count: 0,
            verify_jobs: HashMap::new(),
            rpc_settings: loaded.rpc,
            speeds: HashMap::new(),
            last_id: 0,
            removed: Vec::new(),
            loaded_at: 0,
            is_closing: false,
            subscribers: Vec::new(),
            lock,
        };
        for index in 0..session.groups.len() {
            session.apply_group(index);
        }
        session.apply_settings(None);
        session
    }

    /// Whether we are the only program that uses the configuration folder.
    #[must_use]
    pub fn owns_config_dir(&self) -> bool {
        self.lock.is_some()
    }

    #[must_use]
    pub fn config_dir(&self) -> &Path {
        &self.core.shared.folders.config
    }

    /// What torrents use of the session, such as statistics.
    #[must_use]
    pub fn shared(&self) -> &Shared {
        &self.core.shared
    }

    /// Sends all future notifications to `receiver`.
    pub fn subscribe(&mut self, receiver: mpsc::UnboundedSender<Notification>) {
        self.subscribers.push(receiver);
    }

    fn notify(&mut self, notification: Notification) {
        self.subscribers.retain(|subscriber| subscriber.send(notification).is_ok());
    }

    // --- Settings

    #[must_use]
    pub fn settings(&self) -> Settings {
        Settings {
            session: self.core.shared.settings.clone(),
            alt_speeds: self.core.shared.alt_speeds.settings().clone(),
            rpc: self.rpc_settings.clone(),
        }
    }

    #[must_use]
    pub fn session_settings(&self) -> &SessionSettings {
        &self.core.shared.settings
    }

    /// Changes settings and applies them at once.
    pub fn update_settings(&mut self, change: impl FnOnce(&mut SessionSettings)) {
        let old = self.core.shared.settings.clone();
        change(&mut self.core.shared.settings);
        self.apply_settings(Some(&old));
    }

    pub fn rpc_settings_mut(&mut self) -> &mut RpcSettings {
        &mut self.rpc_settings
    }

    /// Changes the alternative speed limits and their schedule.
    pub fn update_alt_speeds(&mut self, change: impl FnOnce(&mut AltSpeedSettings)) {
        let mut new = self.core.shared.alt_speeds.settings().clone();
        change(&mut new);
        if self.core.shared.alt_speeds.set_settings(new, unix_time()) {
            self.on_alt_speeds_changed(true);
        }
        self.update_session_limits();
    }

    fn on_alt_speeds_changed(&mut self, by_user: bool) {
        self.update_session_limits();
        let is_active = self.core.shared.alt_speeds.is_active();
        self.notify(Notification::AltSpeedsChanged { is_active, by_user });
    }

    fn update_session_limits(&mut self) {
        let root = self.peers.root();
        for &direction in Direction::ALL {
            let limit = self.core.shared.active_speed_limit(direction);
            // A limit of zero is handled by not asking for data at all.
            let limit = limit.filter(|limit| !limit.is_zero());
            self.peers.bandwidth.set_limit(root, direction, limit);
        }
    }

    /// Takes settings from a map with the current key style, for example after the file was
    /// edited.
    pub fn load_settings(&mut self, map: &Map) {
        let mut new = self.settings();
        new.load(map);
        self.rpc_settings = new.rpc;
        self.update_alt_speeds(|alt_speeds| *alt_speeds = new.alt_speeds);
        self.update_settings(|session| *session = new.session);
    }

    /// Saves all settings, with those of the program.
    pub fn save_settings(&self, app_settings: Map) {
        settings::save_file(self.config_dir(), &self.settings(), app_settings);
        groups::save(self.config_dir(), self.groups.iter().map(|(group, _)| group));
    }

    // --- Bandwidth groups

    pub fn groups(&self) -> impl Iterator<Item = &Group> {
        self.groups.iter().map(|(group, _)| group)
    }

    /// Finds a group, or creates it.
    fn group_index(&mut self, name: &str) -> usize {
        if let Some(index) = self.groups.iter().position(|(group, _)| group.name == name) {
            return index;
        }
        let node = self.peers.bandwidth.add_group(Some(self.peers.root()));
        self.groups.push((Group::new(name), node));
        self.groups.len() - 1
    }

    pub fn update_group(&mut self, name: &str, change: impl FnOnce(&mut Group)) {
        let index = self.group_index(name);
        change(&mut self.groups[index].0);
        self.apply_group(index);
    }

    fn apply_group(&mut self, index: usize) {
        let (group, node) = &self.groups[index];
        for &direction in Direction::ALL {
            let bandwidth = &mut self.peers.bandwidth;
            bandwidth.set_limit(*node, direction, group.active_limit(direction));
            bandwidth.set_honors_parent(*node, direction, group.honors_session_limits);
        }
    }

    // --- Finding torrents

    pub fn torrents(&self) -> impl Iterator<Item = &Torrent> {
        self.core.entries.values().map(|entry| &entry.torrent)
    }

    #[must_use]
    pub fn torrent(&self, id: TorrentId) -> Option<&Torrent> {
        self.core.torrent(id)
    }

    #[must_use]
    pub fn find(&self, info_hash: &tr_base::types::Sha1Digest) -> Option<TorrentId> {
        self.core.by_hash.get(info_hash).copied()
    }

    /// The torrents that were removed at `since` or later.
    #[must_use]
    pub fn removed_since(&self, since: Timestamp) -> Vec<TorrentId> {
        self.removed.iter().filter(|(_, at)| *at >= since).map(|(id, _)| *id).collect()
    }

    fn torrent_mut(&mut self, id: TorrentId) -> Option<&mut Torrent> {
        self.core.entries.get_mut(&id).map(|entry| &mut entry.torrent)
    }

    /// A torrent together with what it needs from the session.
    fn view(&mut self, id: TorrentId) -> Option<View<'_>> {
        let torrent = &mut self.core.entries.get_mut(&id)?.torrent;
        Some(View { torrent, shared: &mut self.core.shared })
    }

    #[must_use]
    pub fn activity(&self, torrent: &Torrent) -> Activity {
        let direction = torrent.queue_direction();
        let has_queue = self.core.shared.settings.queue_size(direction).is_some();
        match (torrent.verify_state, direction) {
            (VerifyState::Active(_), _) => Activity::Checking,
            (VerifyState::Waiting, _) => Activity::CheckWaiting,
            (_, Direction::Up) if torrent.is_running => Activity::Seeding,
            (_, Direction::Down) if torrent.is_running => Activity::Downloading,
            (_, Direction::Up) if torrent.is_queued && has_queue => Activity::SeedWaiting,
            (_, Direction::Down) if torrent.is_queued && has_queue => Activity::DownloadWaiting,
            _ => Activity::Stopped,
        }
    }

    // --- Starting and stopping

    /// Starts a torrent, or lets it wait if too many are running.
    pub fn start(&mut self, id: TorrentId) {
        self.start_as_user(id, false);
    }

    /// Starts a torrent, no matter how many are running.
    pub fn start_now(&mut self, id: TorrentId) {
        self.start_as_user(id, true);
    }

    fn start_as_user(&mut self, id: TorrentId, skips_queue: bool) {
        if let Some(torrent) = self.torrent_mut(id) {
            torrent.starts_when_stable = true;
            torrent.set_dirty(true);
            self.try_start(id, skips_queue);
        }
    }

    fn try_start(&mut self, id: TorrentId, skips_queue: bool) {
        let Some(torrent) = self.torrent(id) else {
            return;
        };
        match self.activity(torrent) {
            // After the check, it is started if the user still wants that.
            Activity::Seeding
            | Activity::Downloading
            | Activity::Checking
            | Activity::CheckWaiting => return,
            Activity::SeedWaiting | Activity::DownloadWaiting if !skips_queue => return,
            _ => {}
        }
        if !skips_queue && self.free_slots(torrent.queue_direction()) == Some(0) {
            if let Some(torrent) = self.torrent_mut(id) {
                torrent.is_queued = true;
                torrent.set_dirty(true);
                torrent.mark_changed(unix_time());
            }
            return;
        }
        if self.report_mixed_up_names(id) || self.report_missing_files(id) {
            return;
        }
        let is_ratio_reached =
            self.torrent(id).is_some_and(|torrent| self.ratio_bytes_left(torrent) == Some(0));
        if let Some(torrent) = self.torrent_mut(id).filter(|_| is_ratio_reached) {
            log::info!("{}: Restarted manually -- disabling its seed ratio", torrent.name());
            torrent.ratio_mode = LimitMode::Unlimited;
        }
        self.begin(id);
    }

    /// Whether starting or checking the torrent could overwrite good files.
    fn report_mixed_up_names(&mut self, id: TorrentId) -> bool {
        let Some(torrent) = self.torrent_mut(id).filter(|torrent| torrent.has_mixed_up_names())
        else {
            return false;
        };
        torrent.problem = Problem::Local(
            "The names of its files are mixed up, so it was not started. Otherwise, it could \
             overwrite good files. To download it again, remove it and add it in another folder."
                .to_owned(),
        );
        torrent.mark_changed(unix_time());
        true
    }

    /// Whether all files are gone. This is a problem that the user has to solve.
    fn report_missing_files(&mut self, id: TorrentId) -> bool {
        let Some(torrent) = self.torrent_mut(id).filter(|torrent| torrent.have_files_disappeared())
        else {
            return false;
        };
        torrent.problem = Problem::Local(
            "No data found! Ensure your drives are connected or use \"Set Location\". To \
             re-download, use \"Verify Local Data\" and start the torrent afterwards."
                .to_owned(),
        );
        true
    }

    fn begin(&mut self, id: TorrentId) {
        let now = unix_time();
        let Some(torrent) = self.torrent_mut(id) else {
            return;
        };
        torrent.create_empty_files();
        self.check_completeness(id);
        if let Some(torrent) = self.torrent_mut(id) {
            torrent.on_started(now);
        }
        self.core.shared.announcer.announce(id, TrackerEvent::Started, now);
        self.network.announce_locally(id);
        with_swarm!(self, id, |swarm, cx| swarm.start(cx));
        self.peers.rechoke_soon();
    }

    /// Stops a torrent.
    pub fn stop(&mut self, id: TorrentId) {
        if let Some(torrent) = self.torrent_mut(id) {
            torrent.starts_when_stable = false;
            torrent.set_dirty(true);
            log::info!("{}: Pausing torrent", torrent.name());
            self.stop_now(id);
        }
    }

    /// Stops a torrent, which may be started again by itself.
    fn stop_now(&mut self, id: TorrentId) {
        let now = unix_time();
        self.cancel_verify(id);
        let Some(torrent) = self.torrent_mut(id) else {
            return;
        };
        torrent.on_stopped(now);
        with_swarm!(self, id, |swarm, cx| swarm.stop(cx));
        self.core.shared.announcer.announce(id, TrackerEvent::Stopped, now);
        self.core.shared.files.close_torrent(id);
        self.save_resume_file(id);
    }

    // --- Queue

    #[must_use]
    pub fn queue_position(&self, id: TorrentId) -> usize {
        self.queue.position(id)
    }

    /// Changes the queue with one of the methods of [`Queue`].
    pub fn change_queue(&mut self, change: impl FnOnce(&mut Queue) -> Vec<TorrentId>) {
        let now = unix_time();
        for id in change(&mut self.queue) {
            if let Some(torrent) = self.torrent_mut(id) {
                torrent.mark_changed(now);
            }
        }
    }

    fn is_stalled(&self, torrent: &Torrent, now: Timestamp) -> bool {
        let settings = &self.core.shared.settings;
        let limit = Timestamp::try_from(settings.queue_stalled_minutes.saturating_mul(60));
        let limit = limit.unwrap_or(Timestamp::MAX);
        settings.queue_stalled_enabled
            && torrent.idle_seconds(now).is_some_and(|idle| idle >= limit)
    }

    /// How many more torrents may run. `None` means that there is no limit.
    fn free_slots(&self, direction: Direction) -> Option<usize> {
        let limit = self.core.shared.settings.queue_size(direction)?;
        let now = unix_time();
        let is_active = |torrent: &&Torrent| {
            torrent.is_running
                && torrent.verify_state == VerifyState::None
                && torrent.queue_direction() == direction
                && !self.is_stalled(torrent, now)
        };
        Some(limit.saturating_sub(self.torrents().filter(is_active).count()))
    }

    /// Starts waiting torrents if others have finished.
    fn start_queued(&mut self) {
        for &direction in Direction::ALL {
            let Some(count) = self.free_slots(direction).filter(|count| *count > 0) else {
                continue;
            };
            let mut waiting: Vec<_> = self
                .torrents()
                .filter(|torrent| torrent.is_queued && torrent.queue_direction() == direction)
                .map(Torrent::id)
                .collect();
            waiting.sort_unstable_by_key(|id| self.queue.position(*id));
            for id in waiting.into_iter().take(count) {
                self.start_now(id);
                self.notify(Notification::QueueStarted(id));
            }
        }
    }

    // --- Limits for seeding

    /// Bytes to upload until the ratio is reached. `None` if there is no limit.
    fn ratio_bytes_left(&self, torrent: &Torrent) -> Option<u64> {
        let (left, _) = self.ratio_progress(torrent)?;
        torrent.is_done().then_some(left)
    }

    /// The bytes that are left to upload, and all that have to be.
    #[expect(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "the user does not expect more precision"
    )]
    fn ratio_progress(&self, torrent: &Torrent) -> Option<(u64, u64)> {
        let ratio = self.core.shared.ratio_limit(torrent)?;
        let goal = (torrent.size_when_done() as f64 * ratio) as u64;
        Some((goal.saturating_sub(torrent.uploaded.total()), goal))
    }

    /// Seconds until a torrent has been idle for too long.
    fn idle_seconds_left(&self, torrent: &Torrent, now: Timestamp) -> Option<Timestamp> {
        let limit = Timestamp::from(self.core.shared.idle_limit(torrent)?) * 60;
        torrent.idle_seconds(now).map(|idle| (limit - idle).max(0))
    }

    /// Stops torrents that were seeded enough.
    fn check_seed_limits(&mut self) {
        let now = unix_time();
        let seeding = self.torrents().filter(|torrent| torrent.is_running && torrent.is_done());
        let finished: Vec<_> = seeding
            .filter_map(|torrent| {
                if self.ratio_bytes_left(torrent) == Some(0) {
                    log::info!("{}: Seed ratio reached; pausing torrent", torrent.name());
                    Some((torrent.id(), false))
                } else if self.idle_seconds_left(torrent, now) == Some(0) {
                    log::info!("{}: Seeding idle limit reached; pausing torrent", torrent.name());
                    Some((torrent.id(), true))
                } else {
                    None
                }
            })
            .collect();
        for (id, is_idle) in finished {
            self.stop(id);
            if let Some(torrent) = self.torrent_mut(id) {
                torrent.has_finished_idle = is_idle;
            }
            self.notify(if is_idle {
                Notification::IdleLimitReached(id)
            } else {
                Notification::RatioLimitReached(id)
            });
            self.run_script(id, Script::OnTorrentDoneSeeding);
        }
    }

    // --- Completeness

    fn check_completeness(&mut self, id: TorrentId) {
        let verifies = self.core.shared.settings.torrent_complete_verify_enabled;
        let Some(torrent) = self.torrent_mut(id) else {
            return;
        };
        let completeness = torrent.current_completeness();
        if completeness == torrent.completeness() {
            return;
        }
        let was_running = torrent.is_running;
        if completeness != Completeness::Leech && was_running && verifies {
            // This function is called again afterwards, when the torrent is not running.
            self.verify(id);
            return;
        }
        torrent.update_completeness();
        let is_done = torrent.is_done();
        let was_downloaded = torrent.downloaded.current() != 0;
        if is_done {
            self.on_done(id, was_downloaded);
        }
        with_swarm!(self, id, |swarm, cx| swarm.on_wanted_changed(cx));
        self.notify(Notification::CompletenessChanged { torrent: id, completeness, was_running });
        if let Some(torrent) = self.torrent_mut(id) {
            torrent.set_dirty(true);
            torrent.mark_changed(unix_time());
        }
        if is_done {
            self.save_resume_file(id);
            self.run_script(id, Script::OnTorrentDone);
        }
    }

    fn on_done(&mut self, id: TorrentId, was_downloaded: bool) {
        let now = unix_time();
        self.core.shared.files.close_torrent(id);
        if was_downloaded {
            // Trackers count this. They are not told if the files were here already (BEP 3).
            self.core.shared.announcer.announce(id, TrackerEvent::Completed, now);
        }
        let Some(torrent) = self.torrent_mut(id) else {
            return;
        };
        torrent.dates.done = now;
        if torrent.incomplete_dir() == Some(torrent.current_dir()) {
            let folder = torrent.download_dir().to_owned();
            // The torrent remembers the problem.
            let _ = self.set_location(id, &folder, true);
        }
    }

    /// Does what had to wait until the work with peers was done.
    fn process_follow_ups(&mut self) {
        while let Some((id, action)) = self.core.shared.follow_ups.pop_front() {
            match action {
                FollowUp::CheckCompleteness => self.check_completeness(id),
                FollowUp::Stop => self.stop(id),
                FollowUp::Described => self.on_described(id),
            }
        }
    }

    // --- Verifying

    /// Checks all files of a torrent.
    pub fn verify(&mut self, id: TorrentId) {
        if self.report_mixed_up_names(id) {
            return;
        }
        let Some(torrent) = self.torrent(id).filter(|torrent| torrent.has_metainfo()) else {
            return;
        };
        if torrent.is_running {
            self.stop_now(id);
        } else {
            self.cancel_verify(id);
        }
        self.verify_count += 1;
        let number = self.verify_count;
        let Some(torrent) = self.torrent_mut(id) else {
            return;
        };
        if torrent.have_files_disappeared() {
            torrent.problem = Problem::Local(
                "Paused torrent as no data was found! Ensure your drives are connected or use \
                 \"Set Location\", then use \"Verify Local Data\" again. To re-download, start \
                 the torrent."
                    .to_owned(),
            );
            torrent.starts_when_stable = false;
        }
        torrent.update_file_times();
        torrent.verify_state = VerifyState::Waiting;
        torrent.mark_changed(unix_time());
        let job = verify::Job {
            torrent: id,
            number,
            priority: torrent.priority(),
            block_info: *torrent.block_info(),
            piece_hashes: torrent.meta().piece_hashes.clone(),
            files: torrent.meta().files.clone(),
            folders: torrent.owned_folders(),
        };
        // Files that are still open could keep changes from being seen.
        self.core.shared.files.close_torrent(id);
        self.verify_jobs.insert(id, number);
        self.verifier.add(job);
    }

    /// Afterwards, the files are not in use any more.
    fn cancel_verify(&mut self, id: TorrentId) {
        if self.verify_jobs.remove(&id).is_some() {
            self.verifier.remove(id);
            if let Some(torrent) = self.torrent_mut(id) {
                torrent.verify_state = VerifyState::None;
            }
        }
    }

    fn on_verify_event(&mut self, id: TorrentId, number: u64, event: verify::Event) {
        if self.verify_jobs.get(&id) != Some(&number) {
            return;
        }
        let options = self.core.shared.file_options();
        let Some(torrent) = self.torrent_mut(id) else {
            return;
        };
        torrent.mark_changed(unix_time());
        match event {
            verify::Event::Started => torrent.verify_state = VerifyState::Active(0.0),
            verify::Event::Piece { piece, is_good } => {
                torrent.on_piece_verified(piece, is_good);
                let count = torrent.block_info().piece_count();
                #[expect(clippy::cast_precision_loss, reason = "this is only shown")]
                let progress = (piece + 1) as f32 / count as f32;
                torrent.verify_state = VerifyState::Active(progress);
            }
            verify::Event::Done => {
                torrent.verify_state = VerifyState::None;
                torrent.on_verified(options);
                let starts = torrent.starts_when_stable;
                self.verify_jobs.remove(&id);
                self.check_completeness(id);
                self.notify(Notification::Verified(id));
                if starts {
                    self.try_start(id, false);
                }
            }
        }
    }

    // --- Changes by the user

    /// Changes a torrent and lets clients know. Returns `None` if there is no such torrent.
    fn edit<R>(&mut self, id: TorrentId, change: impl FnOnce(&mut Torrent) -> R) -> Option<R> {
        let torrent = self.torrent_mut(id)?;
        let result = change(torrent);
        torrent.mark_edited(unix_time());
        Some(result)
    }

    pub fn set_files_wanted(&mut self, id: TorrentId, files: &[FileIndex], is_wanted: bool) {
        self.edit(id, |torrent| torrent.set_files_wanted(files, is_wanted));
        self.check_completeness(id);
        with_swarm!(self, id, |swarm, cx| swarm.on_wanted_changed(cx));
    }

    pub fn set_file_priorities(&mut self, id: TorrentId, files: &[FileIndex], priority: Priority) {
        if self.edit(id, |torrent| torrent.set_file_priorities(files, priority)) == Some(true) {
            with_swarm!(self, id, |swarm, cx| swarm.on_priority_changed(cx));
        }
    }

    pub fn set_labels(&mut self, id: TorrentId, labels: impl IntoIterator<Item = String>) {
        self.edit(id, |torrent| torrent.set_labels(labels));
    }

    pub fn set_peer_limit(&mut self, id: TorrentId, limit: u16) {
        self.edit(id, |torrent| torrent.peer_limit = limit);
    }

    pub fn set_ratio_limit(&mut self, id: TorrentId, mode: LimitMode, limit: f64) {
        self.edit(id, |torrent| (torrent.ratio_mode, torrent.ratio_limit) = (mode, limit));
    }

    pub fn set_idle_limit(&mut self, id: TorrentId, mode: LimitMode, minutes: u16) {
        self.edit(id, |torrent| {
            torrent.idle_mode = mode;
            if minutes > 0 {
                torrent.idle_limit_minutes = minutes;
            }
        });
    }

    pub fn set_sequential(&mut self, id: TorrentId, is_sequential: bool, from: PieceIndex) {
        self.edit(id, |torrent| {
            torrent.is_sequential = is_sequential;
            if from < torrent.block_info().piece_count() {
                torrent.sequential_from = from;
            }
        });
        with_swarm!(self, id, |swarm, cx| swarm.on_sequential_changed(cx));
    }

    pub fn set_priority(&mut self, id: TorrentId, priority: Priority) {
        self.edit(id, |torrent| torrent.priority = priority);
        self.apply_limits(id);
    }

    /// Sets the speed limit of a torrent alone. It is kept while it is off.
    pub fn set_speed_limit(&mut self, id: TorrentId, direction: Direction, limit: Limit) {
        self.edit(id, |torrent| torrent.limits[direction as usize] = limit);
        self.apply_limits(id);
    }

    pub fn set_honors_session_limits(&mut self, id: TorrentId, honors: bool) {
        self.edit(id, |torrent| torrent.honors_session_limits = honors);
        self.apply_limits(id);
    }

    /// Puts a torrent in a group, or in none if `name` is empty.
    pub fn set_group(&mut self, id: TorrentId, name: &str) {
        let name = strip(name).to_owned();
        self.edit(id, |torrent| torrent.group = name);
        self.apply_limits(id);
    }

    /// Transfers the limits of a torrent to the bandwidth tree.
    fn apply_limits(&mut self, id: TorrentId) {
        let Some(group) = self.torrent(id).map(|torrent| torrent.group().to_owned()) else {
            return;
        };
        let parent = if group.is_empty() {
            self.peers.root()
        } else {
            let index = self.group_index(&group);
            self.groups[index].1
        };
        let Some(entry) = self.core.entries.get(&id) else {
            return;
        };
        let (node, torrent, bandwidth) =
            (entry.swarm.node(), &entry.torrent, &mut self.peers.bandwidth);
        bandwidth.set_parent(node, Some(parent));
        bandwidth.set_priority(node, torrent.priority());
        for &direction in Direction::ALL {
            let limit = torrent.active_limit(direction);
            bandwidth.set_limit(node, direction, limit.filter(|limit| !limit.is_zero()));
            bandwidth.set_honors_parent(node, direction, torrent.honors_session_limits());
        }
    }

    // --- Trackers

    #[must_use]
    pub fn trackers(&self, torrent: &Torrent) -> Vec<TrackerView> {
        self.core.shared.announcer.trackers(torrent.id(), torrent.is_running, unix_time())
    }

    /// Trackers that a torrent uses in addition to its own.
    fn extra_trackers(&self, torrent: &Torrent) -> AnnounceList {
        if torrent.is_private() {
            AnnounceList::new()
        } else {
            self.core.shared.default_trackers.clone()
        }
    }

    pub fn set_trackers(&mut self, id: TorrentId, trackers: AnnounceList) -> io::Result<()> {
        self.edit(id, |torrent| {
            torrent.meta_mut().trackers = trackers;
            let is_gone = torrent.problem.announce_url().is_some_and(|url| {
                torrent.meta().trackers.iter().all(|tracker| tracker.announce != url)
            });
            if is_gone {
                torrent.problem = Problem::None;
            }
        });
        self.update_trackers(id);
        let result = self.save_trackers(id);
        if let (Err(error), Some(torrent)) = (&result, self.torrent_mut(id)) {
            torrent.problem = Problem::Local(error.to_string());
        }
        result
    }

    fn update_trackers(&mut self, id: TorrentId) {
        let Some(torrent) = self.torrent(id) else {
            return;
        };
        let (trackers, is_running) = (torrent.meta().trackers.clone(), torrent.is_running);
        let extra = self.extra_trackers(torrent);
        let now = unix_time();
        self.core.shared.announcer.set_trackers(id, &trackers, &extra, is_running, now);
    }

    /// Writes the trackers to the torrent file, or the magnet link.
    fn save_trackers(&self, id: TorrentId) -> io::Result<()> {
        let Some(torrent) = self.torrent(id) else {
            return Ok(());
        };
        let path = self.store_path(torrent);
        let save = || {
            if !torrent.has_metainfo() {
                return tr_fs::file::save(&path, torrent.meta().link().as_bytes());
            }
            let contents = std::fs::read(&path)?;
            let mut file = tr_metainfo::raw::RawTorrent::parse(&contents)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error.to_string()))?;
            file.set_trackers(&torrent.meta().trackers);
            tr_fs::file::save(&path, &file.to_bytes())
        };
        save().map_err(|error| {
            let text = format!("Couldn't save '{}': {}", path.display(), describe(&error));
            io::Error::new(error.kind(), text)
        })
    }

    /// When the user may ask for more peers. `None` if no tracker is in contact with us.
    #[must_use]
    pub fn next_manual_announce(&self, id: TorrentId) -> Option<Timestamp> {
        self.core.shared.announcer.next_manual_announce(id)
    }

    /// Whether the user may ask for more peers now.
    #[must_use]
    pub fn can_reannounce(&self, id: TorrentId) -> bool {
        self.torrent(id).is_some_and(|torrent| torrent.is_running)
            && self.core.shared.announcer.can_announce_manually(id, unix_time())
    }

    /// Asks the trackers for more peers.
    pub fn reannounce(&mut self, id: TorrentId) {
        if self.torrent(id).is_some_and(|torrent| torrent.is_running) {
            self.core.shared.announcer.announce(id, TrackerEvent::None, unix_time());
        }
    }

    // --- Files

    /// The file that identifies a torrent in the configuration folder.
    fn store_path(&self, torrent: &Torrent) -> PathBuf {
        let extension = if torrent.has_metainfo() { "torrent" } else { "magnet" };
        resume::files::path(&self.core.shared.folders.torrents, torrent.meta(), extension)
    }

    /// The torrent file, which does not exist for a new magnet link.
    #[must_use]
    pub fn torrent_file(&self, torrent: &Torrent) -> PathBuf {
        resume::files::path(&self.core.shared.folders.torrents, torrent.meta(), "torrent")
    }

    /// Changes where the files of a torrent are. `moves` tells whether to move them there.
    pub fn set_location(&mut self, id: TorrentId, folder: &Path, moves: bool) -> io::Result<()> {
        if moves {
            self.core.shared.files.close_torrent(id);
            self.cancel_verify(id);
        }
        let Some(torrent) = self.torrent_mut(id) else {
            return Err(io::ErrorKind::NotFound.into());
        };
        if moves {
            let old = torrent.current_dir().to_owned();
            let result =
                torrent_files::move_files(&torrent.meta().files, torrent.name(), &old, folder);
            if let Err(error) = result {
                let text = format!(
                    "Couldn't move '{}' to '{}': {}",
                    old.display(),
                    folder.display(),
                    describe(&error)
                );
                torrent.problem = Problem::Local(text.clone());
                self.stop(id);
                return Err(io::Error::new(error.kind(), text));
            }
        }
        let incomplete = torrent.incomplete_dir().filter(|_| !moves).map(Path::to_owned);
        torrent.set_folders(folder.to_owned(), incomplete);
        torrent.mark_edited(unix_time());
        if torrent.problem.is_local() && !torrent.have_files_disappeared() {
            torrent.problem = Problem::None;
        }
        Ok(())
    }

    /// Renames a file or folder of a torrent.
    pub fn rename_path(&mut self, id: TorrentId, path: &str, name: &str) -> io::Result<()> {
        // Windows does not rename files that are open.
        self.core.shared.files.close_torrent(id);
        let result = self.edit(id, |torrent| torrent.rename_path(path, name));
        if let Some(name) = self.torrent(id).map(|torrent| torrent.name().to_owned()) {
            self.core.shared.announcer.rename_torrent(id, &name);
        }
        result.unwrap_or_else(|| Err(io::ErrorKind::NotFound.into()))
    }

    /// Removes a torrent.
    pub fn remove(&mut self, id: TorrentId) {
        self.remove_with(id, None::<fn(&Path) -> io::Result<()>>);
    }

    /// Removes a torrent and its files. `delete` deletes one file or folder, or moves it to the
    /// trash.
    pub fn remove_with_files(
        &mut self,
        id: TorrentId,
        delete: impl FnMut(&Path) -> io::Result<()>,
    ) {
        self.remove_with(id, Some(delete));
    }

    fn remove_with(&mut self, id: TorrentId, delete: Option<impl FnMut(&Path) -> io::Result<()>>) {
        let Some(torrent) = self.torrent(id) else {
            return;
        };
        log::info!("{}: Removing torrent", torrent.name());
        self.stop_now(id);
        if let (Some(delete), Some(torrent)) = (delete, self.torrent(id)) {
            let (files, folder) = (&torrent.meta().files, torrent.current_dir());
            if !files.is_empty()
                && let Err(error) =
                    torrent_files::remove_files(files, torrent.name(), folder, delete)
            {
                log::warn!("{}: Couldn't remove all torrent files: {error}", torrent.name());
            }
        }
        if let Some(torrent) = self.torrent(id) {
            let Folders { torrents, resume, .. } = &self.core.shared.folders;
            for (folder, extension) in
                [(torrents, "torrent"), (torrents, "magnet"), (resume, "resume")]
            {
                resume::files::remove(folder, torrent.meta(), extension);
            }
        }
        self.forget(id);
        self.removed.push((id, unix_time()));
        self.notify(Notification::Removed(id));
    }

    /// Drops a torrent that is stopped. Its trackers are told.
    fn forget(&mut self, id: TorrentId) {
        let Some(entry) = self.core.entries.remove(&id) else {
            return;
        };
        let info_hash = entry.torrent.info_hash();
        self.core.by_hash.remove(&info_hash);
        self.core.by_obfuscated_hash.remove(&tr_peer::handshake::obfuscate(&info_hash));
        let port = self.core.shared.public_port;
        self.core.shared.announcer.remove_torrent(id, &tracker_state(&entry.torrent), port);
        self.peers.bandwidth.remove(entry.swarm.node());
        self.speeds.remove(&id);
        if !self.is_closing {
            self.queue.remove(id);
        }
    }

    // --- Scripts

    fn run_script(&self, id: TorrentId, script: Script) {
        let Some(path) = self.core.shared.settings.script(script) else {
            return;
        };
        let Some(torrent) = self.torrent(id) else {
            return;
        };
        let trackers: Vec<_> =
            self.trackers(torrent).into_iter().map(|tracker| tracker.host_and_port).collect();
        let time = jiff::Zoned::now().strftime("%a %b %d %T %Y%n").to_string();
        let folder = torrent.current_dir().to_string_lossy();
        let folder = if cfg!(windows) { folder.replace('/', "\\") } else { folder.into_owned() };
        let environment = [
            ("TR_APP_VERSION", VERSION.to_owned()),
            ("TR_TIME_LOCALTIME", time),
            ("TR_TORRENT_BYTES_DOWNLOADED", torrent.downloaded.total().to_string()),
            ("TR_TORRENT_DIR", folder),
            ("TR_TORRENT_HASH", torrent.meta().info_hash_string()),
            ("TR_TORRENT_ID", id.to_string()),
            ("TR_TORRENT_LABELS", torrent.labels().join(",")),
            ("TR_TORRENT_NAME", torrent.name().to_owned()),
            ("TR_TORRENT_PRIORITY", (torrent.priority() as i8).to_string()),
            ("TR_TORRENT_TRACKERS", trackers.join(",")),
        ];
        log::info!("{}: Calling script '{path}'", torrent.name());
        let root = Path::new(if cfg!(windows) { "\\" } else { "/" });
        if let Err(error) = subprocess::spawn(&[path], &environment, Some(root)) {
            let error = describe(&error);
            log::warn!("{}: Couldn't call script '{path}': {error}", torrent.name());
        }
    }

    // --- Saving

    fn save_resume_file(&mut self, id: TorrentId) {
        let Some(entry) = self.core.entries.get_mut(&id) else {
            return;
        };
        let torrent = &mut entry.torrent;
        if !torrent.is_dirty() {
            return;
        }
        torrent.set_dirty(false);
        let is_done = torrent.is_done();
        let peers: Vec<_> = tr_base::net::AddressFamily::ALL
            .into_iter()
            .flat_map(|family| entry.swarm.useful_peers(family, resume::MAX_PEERS, is_done))
            .collect();
        let folder = &self.core.shared.folders.resume;
        if let Err(error) = resume::save(torrent, folder, &peers, unix_time()) {
            torrent.problem =
                Problem::Local(format!("Unable to save resume file: {}", describe(&error)));
        }
    }

    /// Saves everything that has changed. This happens every few minutes, so that not much is
    /// lost in a crash.
    pub fn save(&mut self) {
        for id in self.core.entries.keys().copied().collect::<Vec<_>>() {
            self.save_resume_file(id);
        }
        self.core.shared.stats.save_if_changed(unix_time());
        self.save_queue();
    }

    fn save_queue(&mut self) {
        let Self { queue, core, .. } = self;
        queue.save_if_changed(&core.shared.folders.config, |id| {
            let torrent = core.torrent(id)?;
            let extension = if torrent.has_metainfo() { "torrent" } else { "magnet" };
            Some(format!("{}.{extension}", torrent.meta().info_hash_string()))
        });
    }

    pub fn clear_stats(&mut self) {
        self.core.shared.stats.clear(unix_time());
    }

    // --- Blocklists

    /// Replaces the downloaded blocklist. Returns its number of rules, or `None` if the text is
    /// unusable.
    pub fn update_blocklist(&mut self, text: &[u8]) -> Option<usize> {
        let count = self.core.shared.blocklists.update(text);
        self.on_blocklists_changed();
        count
    }

    /// Reads the blocklists again, for example after somebody has changed the files.
    pub fn reload_blocklists(&mut self) {
        let is_enabled = self.session_settings().blocklist_enabled;
        self.core.shared.blocklists =
            Blocklists::load(&self.core.shared.folders.blocklists, is_enabled);
        self.on_blocklists_changed();
    }

    #[must_use]
    pub fn blocklist_rule_count(&self) -> usize {
        self.core.shared.blocklists.rule_count()
    }

    fn on_blocklists_changed(&mut self) {
        for id in self.core.entries.keys().copied().collect::<Vec<_>>() {
            with_swarm!(self, id, |swarm, cx| swarm.on_blocklists_changed(cx));
        }
    }

    // --- Loading

    /// Loads all torrents of the configuration folder. Returns how many there are.
    pub fn load_torrents(&mut self, options: &AddOptions) -> usize {
        let folder = self.core.shared.folders.torrents.clone();
        let order = queue::load(self.config_dir());
        let mut others: Vec<String> = std::fs::read_dir(&folder)
            .into_iter()
            .flatten()
            .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
            .filter(|name| !order.contains(name))
            .collect();
        // If both files exist for a torrent, the magnet link is outdated.
        others.sort_by_key(|name| (!name.ends_with(".torrent"), name.clone()));
        let mut count = 0;
        for name in order.iter().chain(&others) {
            let path = folder.join(name);
            let source = if name.ends_with(".torrent") {
                Source::from_file(&path)
            } else if name.ends_with(".magnet") {
                std::fs::read_to_string(&path)
                    .map_err(|error| AddError::Invalid(error.to_string()))
                    .and_then(|link| Source::from_magnet(link.trim()))
            } else {
                continue;
            };
            match source.and_then(|source| self.add(source, options)) {
                Ok(_) => count += 1,
                Err(error) => log::warn!("Couldn't load '{}': {error}", path.display()),
            }
        }
        if count > 0 {
            log::info!("Loaded {count} torrents");
        }
        self.loaded_at = unix_time();
        count
    }

    /// When [`Self::load_torrents`] was done.
    #[must_use]
    pub fn loaded_at(&self) -> Timestamp {
        self.loaded_at
    }

    /// The current speed of everything, including protocol messages.
    #[must_use]
    pub fn raw_speed(&self, direction: Direction) -> Speed {
        let now = self.peers.now().ms;
        self.peers.bandwidth.raw_speed(self.peers.root(), direction, now)
    }

    /// The current speed of torrent data.
    #[must_use]
    pub fn piece_speed(&self, direction: Direction) -> Speed {
        let now = self.peers.now().ms;
        self.peers.bandwidth.piece_speed(self.peers.root(), direction, now)
    }

    /// Looks at the peers of a torrent.
    fn with_peers<R>(
        &mut self,
        id: TorrentId,
        action: impl FnOnce(&mut Swarm, &mut Context<View<'_>>) -> R,
    ) -> Option<R> {
        with_swarm!(self, id, action)
    }
}
