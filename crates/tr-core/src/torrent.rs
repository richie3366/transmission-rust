//! A torrent: what it contains, what we have of it, and what the user wants with it.
//!
//! This knows nothing of peers and trackers.

use std::cell::OnceCell;
use std::collections::BTreeSet;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use tr_base::bitfield::Bitfield;
use tr_base::block_info::BlockInfo;
use tr_base::file_piece_map::{FilePieceMap, FilePriorities, FilesWanted};
use tr_base::num::ratio;
use tr_base::types::{
    AnnounceKey, BlockIndex, Completeness, Direction, FileIndex, LimitMode, PeerId, PieceIndex,
    Priority, Sha1Digest, Timestamp, TorrentId,
};
use tr_base::values::Speed;
use tr_base::version::PEER_ID_PREFIX;
use tr_crypto::random;
use tr_fs::file::modified_time;
use tr_fs::torrent_files::{self, FoundFile};
use tr_metainfo::Metainfo;
use tr_metainfo::files::TorrentFiles;

use crate::completion::Completion;
use crate::groups::Limit;
use crate::storage::{Renaming, Storage};

/// A number that keeps growing over several runs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counter {
    earlier: u64,
    current: u64,
}

impl Counter {
    #[must_use]
    pub fn restored(earlier: u64) -> Self {
        Self { earlier, current: 0 }
    }

    pub fn add(&mut self, count: u64) {
        self.current += count;
    }

    /// Takes back what was counted by mistake.
    pub fn reduce(&mut self, count: u64) {
        self.current = self.current.saturating_sub(count);
    }

    /// Since the torrent was started.
    #[must_use]
    pub fn current(&self) -> u64 {
        self.current
    }

    #[must_use]
    pub fn total(&self) -> u64 {
        self.earlier.saturating_add(self.current)
    }

    fn begin_run(&mut self) {
        *self = Self::restored(self.total());
    }
}

/// What is wrong with a torrent.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Problem {
    #[default]
    None,
    TrackerWarning {
        announce_url: String,
        text: String,
    },
    TrackerError {
        announce_url: String,
        text: String,
    },
    /// Such as missing files or a full disk. The torrent cannot run.
    Local(String),
}

impl Problem {
    /// The number that clients know it by.
    #[must_use]
    pub fn code(&self) -> u8 {
        match self {
            Self::None => 0,
            Self::TrackerWarning { .. } => 1,
            Self::TrackerError { .. } => 2,
            Self::Local(_) => 3,
        }
    }

    #[must_use]
    pub fn text(&self) -> &str {
        match self {
            Self::None => "",
            Self::TrackerWarning { text, .. } | Self::TrackerError { text, .. } => text,
            Self::Local(text) => text,
        }
    }

    /// The tracker that has reported the problem.
    #[must_use]
    pub fn announce_url(&self) -> Option<&str> {
        match self {
            Self::TrackerWarning { announce_url, .. } | Self::TrackerError { announce_url, .. } => {
                Some(announce_url)
            }
            Self::None | Self::Local(_) => None,
        }
    }

    #[must_use]
    pub fn is_local(&self) -> bool {
        matches!(self, Self::Local(_))
    }
}

/// What a torrent is doing. The numbers are those that clients know.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub enum Activity {
    Stopped = 0,
    CheckWaiting = 1,
    Checking = 2,
    DownloadWaiting = 3,
    Downloading = 4,
    SeedWaiting = 5,
    Seeding = 6,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum VerifyState {
    #[default]
    None,
    Waiting,
    /// With the progress, from zero to one.
    Active(f32),
}

/// Unix times. Zero means never.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Dates {
    /// The last transfer of torrent data.
    pub active: Timestamp,
    pub added: Timestamp,
    /// The last change of anything that clients can see.
    pub changed: Timestamp,
    pub done: Timestamp,
    /// The last change by the user.
    pub edited: Timestamp,
    pub started: Timestamp,
}

#[expect(clippy::struct_excessive_bools, reason = "they are independent of each other")]
pub struct Torrent {
    id: TorrentId,
    meta: Metainfo,
    map: FilePieceMap,
    completion: Completion,
    wanted: FilesWanted,
    priorities: FilePriorities,
    /// Pieces that were checked since their files last changed. Others must be checked before
    /// they are sent to anybody.
    checked: Bitfield,
    /// When we last saw or changed each file. Zero for missing files.
    file_times: Vec<Timestamp>,
    completeness: Completeness,

    pub peer_id: PeerId,
    pub announce_key: AnnounceKey,

    /// Where the files are once they are complete.
    download_dir: PathBuf,
    /// Where they are until then, if that is another place.
    incomplete_dir: Option<PathBuf>,
    /// The one of both that is in use.
    current_dir: PathBuf,

    pub dates: Dates,
    pub(crate) seconds_downloading: Timestamp,
    pub(crate) seconds_seeding: Timestamp,
    pub uploaded: Counter,
    pub downloaded: Counter,
    pub corrupt: Counter,

    // Everything here is up to the user.
    pub(crate) labels: Vec<String>,
    /// Empty if the torrent is in no group.
    pub(crate) group: String,
    pub(crate) priority: Priority,
    /// For uploads and downloads.
    pub(crate) limits: [Limit; 2],
    pub(crate) honors_session_limits: bool,
    pub(crate) peer_limit: u16,
    pub(crate) ratio_mode: LimitMode,
    pub(crate) ratio_limit: f64,
    pub(crate) idle_mode: LimitMode,
    pub(crate) idle_limit_minutes: u16,
    pub(crate) is_sequential: bool,
    pub(crate) sequential_from: PieceIndex,

    pub problem: Problem,
    pub verify_state: VerifyState,
    pub is_running: bool,
    pub is_queued: bool,
    /// Start as soon as nothing is in the way, such as a check of the files.
    pub starts_when_stable: bool,
    /// It was stopped because nobody has downloaded for long.
    pub has_finished_idle: bool,
    is_dirty: bool,

    /// Derived from other fields. Empty after they have changed.
    storage: OnceCell<Arc<Storage>>,
    /// Blocks that are being stored. They do not count as complete yet.
    pending_blocks: BTreeSet<BlockIndex>,
    /// Pieces that are being checked because somebody has asked for them.
    pub(crate) pending_checks: BTreeSet<PieceIndex>,
    /// Complete files that are about to get their final names.
    pub(crate) pending_files: usize,
    /// Files are being moved or renamed, so nothing else can use them.
    pub(crate) is_moving: bool,
}

/// An ID that tells others which program we are, and is random otherwise.
#[must_use]
pub fn new_peer_id() -> PeerId {
    const DIGITS: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut id = PeerId::default();
    let (prefix, rest) = id.split_at_mut(PEER_ID_PREFIX.len());
    prefix.copy_from_slice(PEER_ID_PREFIX);
    let mut total = 0;
    if let Some((last, rest)) = rest.split_last_mut() {
        for byte in rest {
            let digit = random::below(DIGITS.len());
            total += digit;
            *byte = DIGITS[digit];
        }
        // The sum of all digits is a multiple of 36. Other programs can recognize us by this.
        *last = DIGITS[(DIGITS.len() - total % DIGITS.len()) % DIGITS.len()];
    }
    id
}

impl Torrent {
    #[must_use]
    pub fn new(id: TorrentId, meta: Metainfo, download_dir: PathBuf, now: Timestamp) -> Self {
        let mut torrent = Self {
            id,
            map: FilePieceMap::default(),
            completion: Completion::new(BlockInfo::default()),
            wanted: FilesWanted::default(),
            priorities: FilePriorities::default(),
            checked: Bitfield::new(0),
            file_times: Vec::new(),
            completeness: Completeness::Leech,
            meta: Metainfo::default(),
            peer_id: new_peer_id(),
            announce_key: AnnounceKey::from_ne_bytes(random::bytes()),
            current_dir: download_dir.clone(),
            download_dir,
            incomplete_dir: None,
            dates: Dates { added: now, changed: now, ..Dates::default() },
            seconds_downloading: 0,
            seconds_seeding: 0,
            uploaded: Counter::default(),
            downloaded: Counter::default(),
            corrupt: Counter::default(),
            labels: Vec::new(),
            group: String::new(),
            priority: Priority::Normal,
            limits: [Limit::default(); 2],
            honors_session_limits: true,
            peer_limit: tr_base::types::defaults::PEER_LIMIT_TORRENT,
            ratio_mode: LimitMode::Global,
            ratio_limit: 0.0,
            idle_mode: LimitMode::Global,
            idle_limit_minutes: 0,
            is_sequential: false,
            sequential_from: 0,
            problem: Problem::None,
            verify_state: VerifyState::None,
            is_running: false,
            is_queued: false,
            starts_when_stable: false,
            has_finished_idle: false,
            is_dirty: false,
            storage: OnceCell::new(),
            pending_blocks: BTreeSet::new(),
            pending_checks: BTreeSet::new(),
            pending_files: 0,
            is_moving: false,
        };
        torrent.set_metainfo(meta);
        torrent
    }

    /// Takes the description of the torrent. Whatever depends on it starts from scratch.
    pub fn set_metainfo(&mut self, meta: Metainfo) {
        let info = meta.block_info;
        let sizes: Vec<_> = meta.files.iter().map(|(_, size)| size).collect();
        self.map = FilePieceMap::new(&info, &sizes);
        self.completion = Completion::new(info);
        self.wanted = FilesWanted::new(&self.map);
        self.priorities = FilePriorities::default();
        self.checked = Bitfield::new(info.piece_count() as usize);
        self.file_times = vec![0; meta.files.len()];
        self.meta = meta;
        self.is_dirty = true;
        self.storage.take();
    }

    // --- Contents

    #[must_use]
    pub fn id(&self) -> TorrentId {
        self.id
    }

    #[must_use]
    pub fn meta(&self) -> &Metainfo {
        &self.meta
    }

    /// For changes that do not affect the contents, such as names and trackers.
    pub(crate) fn meta_mut(&mut self) -> &mut Metainfo {
        self.storage.take();
        &mut self.meta
    }

    /// Whether the description is known. It is not for a new magnet link.
    #[must_use]
    pub fn has_metainfo(&self) -> bool {
        self.meta.has_files()
    }

    #[must_use]
    pub fn name(&self) -> &str {
        &self.meta.name
    }

    #[must_use]
    pub fn info_hash(&self) -> Sha1Digest {
        self.meta.info_hash
    }

    #[must_use]
    pub fn is_private(&self) -> bool {
        self.meta.is_private
    }

    #[must_use]
    pub fn block_info(&self) -> &BlockInfo {
        &self.meta.block_info
    }

    #[must_use]
    pub fn completion(&self) -> &Completion {
        &self.completion
    }

    #[must_use]
    pub fn map(&self) -> &FilePieceMap {
        &self.map
    }

    #[must_use]
    pub fn checked_pieces(&self) -> &Bitfield {
        &self.checked
    }

    #[must_use]
    pub fn file_times(&self) -> &[Timestamp] {
        &self.file_times
    }

    // --- Progress

    #[must_use]
    pub fn size_when_done(&self) -> u64 {
        self.completion.size_when_done(|piece| self.wants_piece(piece))
    }

    #[must_use]
    pub fn left_until_done(&self) -> u64 {
        self.size_when_done().saturating_sub(self.completion.size_now())
    }

    #[must_use]
    pub fn percent_done(&self) -> f64 {
        self.completion.percent_done(|piece| self.wants_piece(piece))
    }

    /// As it was when it was last updated.
    #[must_use]
    pub fn completeness(&self) -> Completeness {
        self.completeness
    }

    /// Finds out how complete the torrent is now. Returns whether this has changed.
    pub(crate) fn update_completeness(&mut self) -> bool {
        let new = self.current_completeness();
        std::mem::replace(&mut self.completeness, new) != new
    }

    pub(crate) fn current_completeness(&self) -> Completeness {
        self.completion.completeness(|piece| self.wants_piece(piece))
    }

    /// Whether we have everything that we want.
    #[must_use]
    pub fn is_done(&self) -> bool {
        self.completeness != Completeness::Leech
    }

    #[must_use]
    pub fn is_seed(&self) -> bool {
        self.completeness == Completeness::Seed
    }

    /// The transfer that a torrent needs to go on: uploads for a complete one.
    #[must_use]
    pub fn queue_direction(&self) -> Direction {
        if self.is_done() { Direction::Up } else { Direction::Down }
    }

    #[must_use]
    pub fn has_file(&self, file: FileIndex) -> bool {
        self.completion.bytes_in_span(self.map.byte_span_for_file(file))
            == self.meta.files.size(file)
    }

    /// How much of a file we have.
    #[must_use]
    pub fn file_progress(&self, file: FileIndex) -> u64 {
        self.completion.bytes_in_span(self.map.byte_span_for_file(file))
    }

    pub(crate) fn completion_mut(&mut self) -> &mut Completion {
        self.is_dirty = true;
        &mut self.completion
    }

    /// Stores the result of checking a piece on disk.
    pub(crate) fn on_piece_verified(&mut self, piece: PieceIndex, is_good: bool) {
        if !is_good || !self.completion.has_piece(piece) {
            self.completion_mut().set_has_piece(piece, is_good);
        }
        self.checked.set(piece as usize);
    }

    /// Notes the state of all files before they are checked. A file that changes meanwhile is
    /// checked again after the next start.
    pub(crate) fn set_file_times(&mut self, times: Vec<Timestamp>) {
        self.file_times = times;
        self.is_dirty = true;
    }

    /// Notes when files that are complete now were changed last.
    pub(crate) fn on_files_completed(&mut self, times: &[(FileIndex, Timestamp)]) {
        for (file, time) in times {
            if let Some(known) = self.file_times.get_mut(*file) {
                *known = *time;
            }
        }
        self.is_dirty = true;
    }

    pub(crate) fn restore_checked_pieces(&mut self, checked: Bitfield, file_times: &[Timestamp]) {
        self.checked = checked;
        for file in 0..self.meta.files.len() {
            let time = self.time_of(file);
            self.file_times[file] = time;
            // Somebody else may have changed the file.
            if time == 0 || file_times.get(file) != Some(&time) {
                let pieces = self.map.piece_span_for_file(file);
                self.checked.unset_range(pieces.start as usize..pieces.end as usize);
            }
        }
    }

    // --- Wishes

    #[must_use]
    pub fn wants_piece(&self, piece: PieceIndex) -> bool {
        self.wanted.piece_wanted(&self.map, piece)
    }

    #[must_use]
    pub fn wants_file(&self, file: FileIndex) -> bool {
        self.wanted.file_wanted(file)
    }

    pub(crate) fn set_files_wanted(&mut self, files: &[FileIndex], is_wanted: bool) {
        self.wanted.set_many(files, is_wanted);
        self.storage.take();
        self.completion.on_wanted_changed();
        self.is_dirty = true;
    }

    #[must_use]
    pub fn file_priority(&self, file: FileIndex) -> Priority {
        self.priorities.file_priority(file)
    }

    #[must_use]
    pub fn piece_priority(&self, piece: PieceIndex) -> Priority {
        self.priorities.piece_priority(&self.map, piece)
    }

    /// Returns whether anything has changed.
    pub(crate) fn set_file_priorities(&mut self, files: &[FileIndex], priority: Priority) -> bool {
        let has_changed = self.priorities.set_many(&self.map, files, priority);
        self.is_dirty |= has_changed;
        has_changed
    }

    #[must_use]
    pub fn labels(&self) -> &[String] {
        &self.labels
    }

    /// Leaves out empty and repeated labels.
    pub(crate) fn set_labels(&mut self, labels: impl IntoIterator<Item = String>) {
        self.labels.clear();
        for label in labels {
            if !label.is_empty() && !self.labels.contains(&label) {
                self.labels.push(label);
            }
        }
        self.is_dirty = true;
    }

    #[must_use]
    pub fn group(&self) -> &str {
        &self.group
    }

    #[must_use]
    pub fn priority(&self) -> Priority {
        self.priority
    }

    /// The speed limit of this torrent alone.
    #[must_use]
    pub fn limit(&self, direction: Direction) -> Limit {
        self.limits[direction as usize]
    }

    #[must_use]
    pub fn active_limit(&self, direction: Direction) -> Option<Speed> {
        let limit = self.limit(direction);
        limit.is_enabled.then_some(limit.speed)
    }

    #[must_use]
    pub fn honors_session_limits(&self) -> bool {
        self.honors_session_limits
    }

    #[must_use]
    pub fn peer_limit(&self) -> u16 {
        self.peer_limit
    }

    #[must_use]
    pub fn ratio_limit(&self) -> (LimitMode, f64) {
        (self.ratio_mode, self.ratio_limit)
    }

    #[must_use]
    pub fn idle_limit(&self) -> (LimitMode, u16) {
        (self.idle_mode, self.idle_limit_minutes)
    }

    #[must_use]
    pub fn is_sequential(&self) -> bool {
        self.is_sequential
    }

    #[must_use]
    pub fn sequential_from(&self) -> PieceIndex {
        self.sequential_from
    }

    // --- Saving

    #[must_use]
    pub fn is_dirty(&self) -> bool {
        self.is_dirty
    }

    pub fn set_dirty(&mut self, is_dirty: bool) {
        self.is_dirty = is_dirty;
    }

    /// Lets clients know that something is different.
    pub fn mark_changed(&mut self, now: Timestamp) {
        self.dates.changed = self.dates.changed.max(now);
    }

    /// Like [`Self::mark_changed`], for changes by the user.
    pub fn mark_edited(&mut self, now: Timestamp) {
        self.dates.edited = self.dates.edited.max(now);
        self.mark_changed(now);
        self.is_dirty = true;
    }

    // --- Running

    pub(crate) fn on_started(&mut self, now: Timestamp) {
        self.is_running = true;
        self.is_queued = false;
        self.has_finished_idle = false;
        self.problem = Problem::None;
        self.dates.started = now;
        self.uploaded.begin_run();
        self.downloaded.begin_run();
        self.corrupt.begin_run();
        self.mark_changed(now);
        self.is_dirty = true;
    }

    pub(crate) fn on_stopped(&mut self, now: Timestamp) {
        self.seconds_downloading = self.seconds_downloading(now);
        self.seconds_seeding = self.seconds_seeding(now);
        self.is_running = false;
        self.is_queued = false;
        self.mark_changed(now);
        self.is_dirty = true;
    }

    #[must_use]
    pub fn seconds_downloading(&self, now: Timestamp) -> Timestamp {
        let Dates { done, started, .. } = self.dates;
        let current = match self.is_running {
            true if done > started => done - started,
            true if done == 0 => now - started,
            _ => 0,
        };
        self.seconds_downloading + current
    }

    #[must_use]
    pub fn seconds_seeding(&self, now: Timestamp) -> Timestamp {
        let Dates { done, started, .. } = self.dates;
        let current = match self.is_running {
            true if done > started => now - done,
            true if done != 0 => now - started,
            _ => 0,
        };
        self.seconds_seeding + current
    }

    /// Seconds without any transfer. `None` if the torrent is not running.
    #[must_use]
    pub fn idle_seconds(&self, now: Timestamp) -> Option<Timestamp> {
        let latest = self.dates.started.max(self.dates.active);
        let is_active = self.is_running && self.verify_state == VerifyState::None;
        (is_active && latest != 0).then(|| (now - latest).max(0))
    }

    /// Uploaded data in relation to the size.
    #[must_use]
    pub fn upload_ratio(&self) -> f64 {
        ratio(self.uploaded.total(), self.size_when_done())
    }

    // --- Folders

    #[must_use]
    pub fn download_dir(&self) -> &Path {
        &self.download_dir
    }

    #[must_use]
    pub fn incomplete_dir(&self) -> Option<&Path> {
        self.incomplete_dir.as_deref()
    }

    #[must_use]
    pub fn current_dir(&self) -> &Path {
        &self.current_dir
    }

    fn folders(&self) -> Vec<&Path> {
        std::iter::once(self.download_dir.as_path()).chain(self.incomplete_dir.as_deref()).collect()
    }

    pub(crate) fn owned_folders(&self) -> Vec<PathBuf> {
        self.folders().into_iter().map(Path::to_owned).collect()
    }

    pub(crate) fn set_folders(&mut self, download_dir: PathBuf, incomplete_dir: Option<PathBuf>) {
        self.download_dir = download_dir;
        self.incomplete_dir = incomplete_dir.filter(|folder| !folder.as_os_str().is_empty());
        self.is_dirty = true;
        self.update_current_dir();
    }

    /// Finds out in which folder the files are.
    pub(crate) fn update_current_dir(&mut self) {
        self.storage.take();
        self.current_dir = match &self.incomplete_dir {
            None => self.download_dir.clone(),
            Some(incomplete) if !self.has_metainfo() => incomplete.clone(),
            Some(incomplete) => {
                self.find_file(0).map_or_else(|| incomplete.clone(), |found| found.folder)
            }
        };
    }

    #[must_use]
    pub fn find_file(&self, file: FileIndex) -> Option<FoundFile> {
        torrent_files::find(&self.meta.files, file, &self.folders())
    }

    /// When a file was last changed. Zero if it does not exist.
    fn time_of(&self, file: FileIndex) -> Timestamp {
        self.find_file(file).map_or(0, |found| modified_time(&found.metadata))
    }

    /// What other threads need to use the files.
    #[must_use]
    pub fn storage(&self) -> Arc<Storage> {
        let create = || {
            Arc::new(Storage {
                torrent: self.id,
                block_info: self.meta.block_info,
                piece_hashes: self.meta.piece_hashes.clone(),
                files: self.meta.files.clone(),
                map: self.map.clone(),
                wanted: self.wanted.clone(),
                folders: self.owned_folders(),
                current_dir: self.current_dir.clone(),
            })
        };
        Arc::clone(self.storage.get_or_init(create))
    }

    #[must_use]
    pub fn has_any_local_data(&self) -> bool {
        torrent_files::has_any_local_data(&self.meta.files, &self.folders())
    }

    /// Whether files have the names of others, so that parts of the torrent would overwrite each
    /// other. This comes from a damaged saved state.
    #[must_use]
    pub fn has_mixed_up_names(&self) -> bool {
        !self.meta.files.is_consistent()
    }

    /// Counts the files that would be complete if they had the names in `files`, judging by their
    /// size.
    pub(crate) fn count_files_with_right_size(&self, files: &TorrentFiles) -> usize {
        let folders = self.folders();
        let is_right = |file: &FileIndex| {
            files.size(*file) > 0
                && torrent_files::find(files, *file, &folders)
                    .is_some_and(|found| found.metadata.len() == files.size(*file))
        };
        (0..files.len()).filter(is_right).count()
    }

    /// Whether we should have some of the files but have none, for example because a disk is not
    /// connected.
    #[must_use]
    pub fn have_files_disappeared(&self) -> bool {
        self.completion.size_now() > 0 && !self.has_any_local_data()
    }

    // --- Downloading and checking

    /// Whether a block is being stored.
    #[must_use]
    pub fn is_block_pending(&self, block: BlockIndex) -> bool {
        self.pending_blocks.contains(&block)
    }

    /// Notes that a block is being stored. Returns the pieces that it completes, which have to be
    /// checked afterwards.
    pub(crate) fn begin_storing(&mut self, block: BlockIndex) -> Vec<PieceIndex> {
        self.pending_blocks.insert(block);
        let info = self.block_info();
        let pieces = info.block_loc(block).piece..=info.block_last_loc(block).piece;
        let is_complete = |piece: &PieceIndex| {
            let mut blocks = info.block_span_for_piece(*piece);
            blocks.all(|block| self.completion.has_block(block) || self.is_block_pending(block))
        };
        pieces.filter(is_complete).collect()
    }

    /// Notes that a block could not be stored.
    pub(crate) fn on_storing_failed(&mut self, block: BlockIndex) {
        self.pending_blocks.remove(&block);
    }

    /// Records a block that was stored, and whether the pieces that it has completed are good.
    /// Returns the files that are complete now.
    pub(crate) fn on_block_stored(
        &mut self,
        block: BlockIndex,
        checked: &[(PieceIndex, bool)],
    ) -> Vec<FileIndex> {
        self.pending_blocks.remove(&block);
        self.completion_mut().add_block(block);
        let mut completed = Vec::new();
        for &(piece, is_good) in checked {
            if is_good {
                self.checked.set(piece as usize);
                let files = self.map.file_span_for_piece(piece);
                completed.extend(files.filter(|file| self.has_file(*file)));
            } else {
                log::debug!("{}: piece {piece} failed its check", self.name());
                let size = u64::from(self.block_info().piece_size(piece));
                self.corrupt.add(size);
                self.downloaded.reduce(size);
                self.completion.set_has_piece(piece, false);
            }
        }
        completed
    }

    /// Records the check of a piece that was asked for.
    pub(crate) fn on_piece_checked(&mut self, piece: PieceIndex, is_good: bool) {
        self.pending_checks.remove(&piece);
        self.checked.assign(piece as usize, is_good);
        self.is_dirty = true;
    }

    // --- Renaming

    /// Prepares to rename a file or folder of the torrent. `path` is relative to the torrent's
    /// location.
    pub(crate) fn plan_renaming(&self, path: &str, new_name: &str) -> io::Result<Renaming> {
        // Clients show this text.
        let invalid = || Err(io::Error::new(io::ErrorKind::InvalidInput, "Invalid argument"));
        if path.is_empty() || matches!(new_name, "" | "." | "..") || new_name.contains('/') {
            return invalid();
        }
        let parent = path.rsplit_once('/').map(|(parent, _)| parent);
        let new =
            parent.map_or_else(|| new_name.to_owned(), |parent| format!("{parent}/{new_name}"));
        let is_taken = |(file, _): (&str, u64)| is_at_or_below(file, &new);
        if new != path && self.meta.files.iter().any(is_taken) {
            return invalid();
        }
        if !self.meta.files.iter().any(|(file, _)| is_at_or_below(file, path)) {
            return invalid();
        }
        let folder = match &self.incomplete_dir {
            Some(incomplete) if !self.is_done() => incomplete,
            _ => &self.download_dir,
        };
        Ok(Renaming { folder: folder.clone(), old: path.to_owned(), new })
    }

    /// Takes the new names after the files were renamed.
    pub(crate) fn on_renamed(&mut self, renaming: &Renaming) {
        let Renaming { old, new, .. } = renaming;
        let affected: Vec<FileIndex> = (0..self.meta.files.len())
            .filter(|file| is_at_or_below(self.meta.files.path(*file), old))
            .collect();
        for file in &affected {
            let rest = self.meta.files.path(*file)[old.len()..].to_owned();
            self.meta.files.set_path(*file, format!("{new}{rest}"));
        }
        if affected.len() == self.meta.files.len() && !old.contains('/') {
            new.clone_into(&mut self.meta.name);
        }
        self.is_dirty = true;
        self.storage.take();
    }
}

fn is_at_or_below(file: &str, path: &str) -> bool {
    file.strip_prefix(path).is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

#[cfg(test)]
pub(crate) mod tests;
