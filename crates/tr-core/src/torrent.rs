//! A torrent: what it contains, what we have of it, and what the user wants with it.
//!
//! This knows nothing of peers and trackers.

use std::io;
use std::path::{Path, PathBuf};

use tr_base::bitfield::Bitfield;
use tr_base::block_info::BlockInfo;
use tr_base::error_text::describe;
use tr_base::file_piece_map::{FilePieceMap, FilePriorities, FilesWanted};
use tr_base::num::ratio;
use tr_base::types::{
    AnnounceKey, BlockIndex, ByteIndex, Completeness, Direction, FileIndex, FilePreallocation,
    LimitMode, PeerId, PieceIndex, Priority, Sha1Digest, Timestamp, TorrentId,
};
use tr_base::values::Speed;
use tr_base::version::PEER_ID_PREFIX;
use tr_crypto::hash::Sha1;
use tr_crypto::random;
use tr_fs::file::{modified_time, read_exact_at, write_all_at};
use tr_fs::open_files::{OpenFiles, OpenRequest};
use tr_fs::torrent_files::{self, FoundFile};
use tr_metainfo::Metainfo;
use tr_metainfo::files::{PARTIAL_FILE_SUFFIX, TorrentFiles};

use crate::completion::Completion;
use crate::groups::Limit;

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

/// How to open the files of a torrent.
#[derive(Clone, Copy, Debug)]
pub struct FileOptions {
    pub preallocation: FilePreallocation,
    /// Whether incomplete files get a suffix.
    pub marks_partial_files: bool,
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
    pub(crate) fn update_file_times(&mut self) {
        for file in 0..self.meta.files.len() {
            self.file_times[file] = self.time_of(file);
        }
    }

    /// Call this when all pieces were checked.
    pub(crate) fn on_verified(&mut self, options: FileOptions) {
        for file in 0..self.meta.files.len() {
            self.update_file_name(file, options);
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

    /// Gives a file the suffix for incomplete files, or removes it.
    pub(crate) fn update_file_name(&self, file: FileIndex, options: FileOptions) {
        let Some(found) = self.find_file(file) else {
            return;
        };
        let suffix = if options.marks_partial_files && !self.has_file(file) {
            PARTIAL_FILE_SUFFIX
        } else {
            ""
        };
        let path = found.folder.join(format!("{}{suffix}", self.meta.files.path(file)));
        if found.path == path || torrent_files::is_same_path(&found.path, &path) {
            return;
        }
        if let Err(error) = std::fs::rename(&found.path, &path) {
            log::error!(
                "Couldn't move '{}' to '{}': {}",
                found.path.display(),
                path.display(),
                describe(&error)
            );
        }
    }

    /// Creates the wanted files that have no contents, because no block will do it.
    pub(crate) fn create_empty_files(&self) {
        for (file, (path, size)) in self.meta.files.iter().enumerate() {
            if size != 0 || !self.wants_file(file) || self.find_file(file).is_some() {
                continue;
            }
            let path = self.current_dir.join(path);
            let folder = path.parent().map_or(Ok(()), std::fs::create_dir_all);
            let result = folder.and_then(|()| std::fs::File::create(&path));
            if let Err(error) = result {
                log::error!("Couldn't create '{}': {}", path.display(), describe(&error));
            }
        }
    }

    // --- Reading and writing

    /// Transfers bytes that may be in several files. `action` gets the file, the offset in it,
    /// and the range of bytes.
    fn for_each_part(
        &self,
        start: ByteIndex,
        len: usize,
        mut action: impl FnMut(FileIndex, u64, std::ops::Range<usize>) -> io::Result<()>,
    ) -> io::Result<()> {
        let (mut file, mut offset) =
            self.map.file_offset(start).ok_or(io::ErrorKind::InvalidInput)?;
        let mut done = 0;
        while done < len {
            if file >= self.meta.files.len() {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            let left = self.meta.files.size(file).saturating_sub(offset);
            let part = usize::try_from(left).map_or(len - done, |left| left.min(len - done));
            if part > 0 {
                action(file, offset, done..done + part)?;
            }
            done += part;
            file += 1;
            offset = 0;
        }
        Ok(())
    }

    fn open_file<'a>(
        &self,
        file: FileIndex,
        writable: bool,
        files: &'a mut OpenFiles,
        options: FileOptions,
        on_created: &mut impl FnMut(),
    ) -> io::Result<&'a std::fs::File> {
        // Looking twice is necessary because the first result would block the second attempt.
        if files.get(self.id, file, writable).is_some() {
            return files.get(self.id, file, writable).ok_or(io::ErrorKind::NotFound.into());
        }
        let found = self.find_file(file).map(|found| found.path);
        let is_new = found.is_none();
        let path = match found {
            Some(path) => path,
            None if writable => {
                let suffix = if options.marks_partial_files { PARTIAL_FILE_SUFFIX } else { "" };
                self.current_dir.join(format!("{}{suffix}", self.meta.files.path(file)))
            }
            None => return Err(io::ErrorKind::NotFound.into()),
        };
        let preallocation = if writable && self.wants_file(file) {
            options.preallocation
        } else {
            FilePreallocation::None
        };
        let size = self.meta.files.size(file);
        let request = OpenRequest { path: &path, writable, preallocation, size };
        let opened = files.open(self.id, file, &request)?;
        if is_new {
            on_created();
        }
        Ok(opened)
    }

    fn with_path(&self, file: FileIndex, action: &str, error: &io::Error) -> io::Error {
        let path = self.meta.files.path(file);
        io::Error::new(error.kind(), format!("Couldn't {action} '{path}': {}", describe(error)))
    }

    pub fn read(
        &self,
        start: ByteIndex,
        buffer: &mut [u8],
        files: &mut OpenFiles,
        options: FileOptions,
    ) -> io::Result<()> {
        self.for_each_part(start, buffer.len(), |file, offset, range| {
            self.open_file(file, false, files, options, &mut || {})
                .and_then(|opened| read_exact_at(opened, &mut buffer[range], offset))
                .map_err(|error| self.with_path(file, "read", &error))
        })
    }

    /// Writes a block. `on_created` is called for each new file.
    pub fn write(
        &self,
        start: ByteIndex,
        data: &[u8],
        files: &mut OpenFiles,
        options: FileOptions,
        mut on_created: impl FnMut(),
    ) -> io::Result<()> {
        self.for_each_part(start, data.len(), |file, offset, range| {
            self.open_file(file, true, files, options, &mut on_created)
                .and_then(|opened| write_all_at(opened, &data[range], offset))
                .map_err(|error| self.with_path(file, "save", &error))
        })
    }

    /// Whether a piece on disk has the right contents.
    #[must_use]
    pub fn check_piece(
        &self,
        piece: PieceIndex,
        files: &mut OpenFiles,
        options: FileOptions,
    ) -> bool {
        const PART_LEN: usize = 256 * 1024;
        let Some(expected) = self.meta.piece_hashes.get(piece as usize) else {
            return false;
        };
        let mut hash = Sha1::new();
        let mut span = self.block_info().byte_span_for_piece(piece);
        let mut buffer = vec![0; PART_LEN.min(self.block_info().piece_size(piece) as usize)];
        while !span.is_empty() {
            let left = usize::try_from(span.end - span.start).unwrap_or(usize::MAX);
            let len = left.min(buffer.len());
            let part = &mut buffer[..len];
            if let Err(error) = self.read(span.start, part, files, options) {
                log::debug!("{}: {error}", self.name());
                return false;
            }
            hash.update(part);
            span.start += part.len() as u64;
        }
        hash.finish() == *expected
    }

    /// Makes sure that a piece is good before it is sent to anybody.
    pub fn ensure_piece_is_checked(
        &mut self,
        piece: PieceIndex,
        files: &mut OpenFiles,
        options: FileOptions,
    ) -> bool {
        if self.checked.test(piece as usize) {
            return true;
        }
        let is_good = self.check_piece(piece, files, options);
        self.checked.assign(piece as usize, is_good);
        self.is_dirty = true;
        is_good
    }

    /// Records a block that was written. Returns the pieces that are complete now, and whether
    /// their contents are right.
    pub(crate) fn add_block(
        &mut self,
        block: BlockIndex,
        files: &mut OpenFiles,
        options: FileOptions,
    ) -> Vec<(PieceIndex, bool)> {
        self.completion_mut().add_block(block);
        let info = *self.block_info();
        let mut results = Vec::new();
        for piece in info.block_loc(block).piece..=info.block_last_loc(block).piece {
            if !self.completion.has_piece(piece) {
                continue;
            }
            let is_good = self.check_piece(piece, files, options);
            results.push((piece, is_good));
            if is_good {
                self.checked.set(piece as usize);
                self.on_piece_completed(piece, files, options);
            } else {
                log::debug!("{}: piece {piece} failed its check", self.name());
                let size = u64::from(info.piece_size(piece));
                self.corrupt.add(size);
                self.downloaded.reduce(size);
                self.completion.set_has_piece(piece, false);
            }
        }
        results
    }

    fn on_piece_completed(
        &mut self,
        piece: PieceIndex,
        files: &mut OpenFiles,
        options: FileOptions,
    ) {
        for file in self.map.file_span_for_piece(piece) {
            if self.has_file(file) {
                // It is only read from now on, and gets its final name.
                files.close_file(self.id, file);
                self.update_file_name(file, options);
                self.file_times[file] = self.time_of(file);
            }
        }
    }

    /// Whether the files of a new torrent look complete already. This only checks the first piece.
    pub(crate) fn looks_complete(&mut self, files: &mut OpenFiles, options: FileOptions) -> bool {
        let is_complete = |file| {
            self.find_file(file).is_some_and(|found| {
                !found.path.to_string_lossy().ends_with(PARTIAL_FILE_SUFFIX)
                    && found.metadata.len() == self.meta.files.size(file)
                    // A file that was changed since may be a download of another program.
                    && modified_time(&found.metadata) < self.dates.added
            })
        };
        self.has_metainfo()
            && (0..self.meta.files.len()).all(is_complete)
            && self.ensure_piece_is_checked(0, files, options)
    }

    // --- Renaming

    /// Renames a file or folder of the torrent. `path` is relative to the torrent's location.
    pub fn rename_path(&mut self, path: &str, new_name: &str) -> io::Result<()> {
        // Clients show this text.
        let invalid = || Err(io::Error::new(io::ErrorKind::InvalidInput, "Invalid argument"));
        if path.is_empty() || matches!(new_name, "" | "." | "..") || new_name.contains('/') {
            return invalid();
        }
        let parent = path.rsplit_once('/').map(|(parent, _)| parent);
        let new_path =
            parent.map_or_else(|| new_name.to_owned(), |parent| format!("{parent}/{new_name}"));
        let is_at_or_below = |file: &str, path: &str| {
            file.strip_prefix(path).is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
        };
        let is_taken = |(file, _): (&str, u64)| is_at_or_below(file, &new_path);
        if new_path != path && self.meta.files.iter().any(is_taken) {
            return invalid();
        }
        let affected: Vec<FileIndex> = (0..self.meta.files.len())
            .filter(|file| is_at_or_below(self.meta.files.path(*file), path))
            .collect();
        if affected.is_empty() {
            return invalid();
        }

        self.rename_on_disk(path, &new_path)?;
        for file in &affected {
            let rest = self.meta.files.path(*file)[path.len()..].to_owned();
            self.meta.files.set_path(*file, format!("{new_path}{rest}"));
        }
        if affected.len() == self.meta.files.len() && parent.is_none() {
            new_name.clone_into(&mut self.meta.name);
        }
        self.is_dirty = true;
        Ok(())
    }

    fn rename_on_disk(&self, path: &str, new_path: &str) -> io::Result<()> {
        let folder = match &self.incomplete_dir {
            Some(incomplete) if !self.is_done() => incomplete,
            _ => &self.download_dir,
        };
        for suffix in ["", PARTIAL_FILE_SUFFIX] {
            let old = folder.join(format!("{path}{suffix}"));
            if old.exists() {
                let new = folder.join(format!("{new_path}{suffix}"));
                // Another file with this name stays as it is.
                return if new.exists() { Ok(()) } else { std::fs::rename(old, new) };
            }
        }
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests;
