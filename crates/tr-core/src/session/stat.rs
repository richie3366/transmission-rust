//! What clients show about torrents.

use std::collections::BTreeMap;

use tr_base::block_info::BlockInfo;
use tr_base::types::{Direction, FileIndex, PeerFrom, PieceIndex, Priority, Timestamp, TorrentId};
use tr_base::values::Speed;
use tr_peer::swarm::{PeerView, WebseedView};

use super::Session;
use crate::shared::unix_time;
use crate::torrent::{Activity, Dates, Torrent, VerifyState};

/// Older speeds do not say much about the future.
const MAX_SPEED_AGE_MS: u64 = 4000;
const MIN_SPEED_INTERVAL_MS: u64 = 800;

/// A speed that does not jump, for estimates.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct SmoothSpeed {
    updated_at_ms: u64,
    speed: Speed,
}

impl SmoothSpeed {
    fn update(&mut self, now_ms: u64, speed: Speed) -> Speed {
        let age = now_ms.saturating_sub(self.updated_at_ms);
        if self.updated_at_ms == 0 || age >= MAX_SPEED_AGE_MS {
            *self = Self { updated_at_ms: now_ms, speed };
        } else if age >= MIN_SPEED_INTERVAL_MS {
            let average = (self.speed.base_quantity() * 4 + speed.base_quantity()) / 5;
            *self = Self { updated_at_ms: now_ms, speed: Speed::from_base(average) };
        }
        self.speed
    }
}

/// An estimated time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Eta {
    /// There is nothing to wait for, or it cannot happen.
    NotAvailable,
    /// Nothing is transferred at the moment.
    Unknown,
    Seconds(Timestamp),
}

impl Eta {
    /// The number that clients know.
    #[must_use]
    pub fn code(self) -> Timestamp {
        match self {
            Self::NotAvailable => -1,
            Self::Unknown => -2,
            Self::Seconds(seconds) => seconds,
        }
    }

    fn new(bytes: u64, speed: Speed) -> Self {
        match bytes.checked_div(speed.base_quantity()) {
            None => Self::Unknown,
            Some(seconds) => Self::Seconds(seconds.try_into().unwrap_or(Timestamp::MAX)),
        }
    }
}

#[derive(Clone, Debug)]
pub struct TorrentStat {
    pub id: TorrentId,
    pub activity: Activity,
    pub error_code: u8,
    pub error_text: String,
    pub queue_position: usize,
    pub is_stalled: bool,
    /// Stopped because it was seeded enough.
    pub is_finished: bool,
    /// Seconds without any transfer. `None` if it is not running.
    pub idle_seconds: Option<Timestamp>,

    pub peers_connected: usize,
    pub peers_sending_to_us: usize,
    pub peers_getting_from_us: usize,
    pub webseeds_sending_to_us: usize,
    pub peers_from: BTreeMap<PeerFrom, usize>,
    pub known_peers_from: BTreeMap<PeerFrom, usize>,

    pub upload_speed: Speed,
    pub download_speed: Speed,

    // These go from zero to one.
    pub percent_complete: f64,
    pub percent_done: f64,
    pub metadata_percent: f64,
    pub verify_progress: f32,
    pub seed_ratio_percent: f64,

    // In bytes.
    pub left_until_done: u64,
    pub size_when_done: u64,
    /// What we want and connected peers have.
    pub desired_available: u64,
    pub have_valid: u64,
    pub have_unchecked: u64,
    pub corrupt: u64,
    pub downloaded: u64,
    pub uploaded: u64,
    pub upload_ratio: f64,

    pub eta: Eta,
    /// Until it stops because nobody downloads.
    pub eta_idle: Eta,
    pub dates: Dates,
    pub seconds_downloading: Timestamp,
    pub seconds_seeding: Timestamp,
}

#[derive(Clone, Debug)]
pub struct FileView {
    pub name: String,
    pub size: u64,
    pub have: u64,
    pub pieces: std::ops::Range<PieceIndex>,
    pub priority: Priority,
    pub is_wanted: bool,
}

#[expect(clippy::cast_precision_loss, reason = "the result is only shown")]
fn fraction(part: u64, whole: u64) -> f64 {
    if whole == 0 { 0.0 } else { part as f64 / whole as f64 }
}

impl Session {
    pub fn stat(&mut self, id: TorrentId) -> Option<TorrentStat> {
        let peers_now = self.peers.now();
        let (counts, desired_available, metadata_percent, speeds) =
            self.with_peers(id, |swarm, cx| {
                let torrent = &*cx.host.torrent;
                let is_downloading =
                    torrent.is_running && !torrent.is_done() && torrent.has_metainfo();
                let available = is_downloading.then(|| {
                    let pieces = swarm.available_pieces(torrent.block_info().piece_count());
                    desired_available(torrent, &pieces)
                });
                let node = swarm.node();
                let speed = |direction| cx.bandwidth.piece_speed(node, direction, peers_now.ms);
                (
                    swarm.counts(cx),
                    available.unwrap_or(0),
                    if torrent.has_metainfo() { 1.0 } else { swarm.metadata_progress() },
                    [speed(Direction::Up), speed(Direction::Down)],
                )
            })?;
        let [upload_speed, download_speed] = speeds;
        let torrent = self.torrent(id)?;
        let now = unix_time();
        let activity = self.activity(torrent);

        let relevant = if torrent.is_done() { upload_speed } else { download_speed };
        let mut smooth = self.speeds.get(&id).copied().unwrap_or_default();
        let speed = smooth.update(peers_now.ms, relevant);

        let left_until_done = torrent.left_until_done();
        let ratio = self.ratio_progress(torrent);
        let seed_bytes_left = ratio.filter(|_| torrent.is_done()).map(|(left, _)| left);
        let have_valid = torrent.completion().size_valid();
        let has_webseeds = !torrent.meta().webseeds.is_empty();
        let eta = match activity {
            Activity::Downloading if speed.is_zero() => Eta::Unknown,
            Activity::Downloading if left_until_done <= desired_available || has_webseeds => {
                Eta::new(left_until_done, speed)
            }
            Activity::Seeding => {
                seed_bytes_left.map_or(Eta::NotAvailable, |left| Eta::new(left, speed))
            }
            _ => Eta::NotAvailable,
        };
        let idle_left = self.idle_seconds_left(torrent, now);
        let eta_idle = idle_left
            .filter(|_| activity == Activity::Seeding && speed.is_zero())
            .map_or(Eta::NotAvailable, Eta::Seconds);
        // A torrent without any wanted files is not finished, although its ratio may look so.
        let is_finished =
            torrent.has_finished_idle || (seed_bytes_left == Some(0) && have_valid != 0);
        let seed_ratio_percent = match ratio {
            Some((left, goal)) if torrent.is_done() && !is_finished => fraction(goal - left, goal),
            _ => 1.0,
        };
        let stat = TorrentStat {
            id,
            activity,
            error_code: torrent.problem.code(),
            error_text: torrent.problem.text().to_owned(),
            queue_position: self.queue_position(id),
            is_stalled: self.is_stalled(torrent, now),
            is_finished,
            idle_seconds: torrent.idle_seconds(now),
            peers_connected: counts.connected.values().sum(),
            peers_sending_to_us: counts.downloading_from,
            peers_getting_from_us: counts.uploading_to,
            webseeds_sending_to_us: if torrent.is_running && !torrent.is_done() {
                counts.active_webseeds
            } else {
                0
            },
            peers_from: counts.connected,
            known_peers_from: counts.known,
            upload_speed,
            download_speed,
            percent_complete: torrent.completion().percent_complete(),
            percent_done: torrent.percent_done(),
            metadata_percent,
            verify_progress: match torrent.verify_state {
                VerifyState::Active(progress) => progress,
                VerifyState::None | VerifyState::Waiting => 0.0,
            },
            seed_ratio_percent,
            left_until_done,
            size_when_done: torrent.size_when_done(),
            desired_available,
            have_valid,
            have_unchecked: torrent.completion().size_now().saturating_sub(have_valid),
            corrupt: torrent.corrupt.total(),
            downloaded: torrent.downloaded.total(),
            uploaded: torrent.uploaded.total(),
            upload_ratio: torrent.upload_ratio(),
            eta,
            eta_idle,
            dates: torrent.dates,
            seconds_downloading: torrent.seconds_downloading(now),
            seconds_seeding: torrent.seconds_seeding(now),
        };
        self.speeds.insert(id, smooth);
        Some(stat)
    }

    #[must_use]
    pub fn file_view(&self, torrent: &Torrent, file: FileIndex) -> FileView {
        let files = &torrent.meta().files;
        let size = files.size(file);
        FileView {
            name: files.path(file).to_owned(),
            size,
            have: if torrent.is_seed() { size } else { torrent.file_progress(file) },
            pieces: torrent.map().piece_span_for_file(file),
            priority: torrent.file_priority(file),
            is_wanted: torrent.wants_file(file),
        }
    }

    pub fn peer_views(&mut self, id: TorrentId) -> Vec<PeerView> {
        self.with_peers(id, |swarm, cx| swarm.peer_views(cx)).unwrap_or_default()
    }

    pub fn webseed_views(&mut self, id: TorrentId) -> Vec<WebseedView> {
        let views = self.with_peers(id, |swarm, cx| {
            let views = swarm.webseed_views(cx.bandwidth, cx.now);
            if swarm.is_running() {
                return views;
            }
            // They are only in use while the torrent runs, but belong to it all the time.
            let urls = cx.host.torrent.meta().webseeds.iter().cloned();
            urls.map(|url| WebseedView { url, is_downloading: false, speed: Speed::ZERO }).collect()
        });
        views.unwrap_or_default()
    }

    /// How many peers have parts of the torrent, for a drawing with `count` bars. `None` stands
    /// for pieces that we have.
    pub fn availability(&mut self, id: TorrentId, count: usize) -> Vec<Option<usize>> {
        let views = self.with_peers(id, |swarm, cx| {
            let torrent = &*cx.host.torrent;
            let piece_count = torrent.block_info().piece_count() as usize;
            let bar = |index: usize| {
                let piece = PieceIndex::try_from(index * piece_count / count.max(1)).ok()?;
                let has_piece = torrent.completion().has_piece(piece);
                (!has_piece).then(|| swarm.availability(piece))
            };
            (0..count).map(bar).collect()
        });
        views.unwrap_or_default()
    }
}

/// How many of the bytes that we want at least one connected peer has.
fn desired_available(torrent: &Torrent, pieces: &tr_base::bitfield::Bitfield) -> u64 {
    if pieces.has_all() {
        return torrent.left_until_done();
    }
    let info: &BlockInfo = torrent.block_info();
    (0..info.piece_count())
        .filter(|piece| pieces.test(*piece as usize) && torrent.wants_piece(*piece))
        .map(|piece| torrent.completion().missing_bytes_in_piece(piece))
        .sum()
}
