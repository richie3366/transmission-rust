//! Decides when to contact which tracker.
//!
//! The trackers of a torrent are grouped into tiers. Each tier is contacted, but only one of its
//! trackers is used at a time. The next one takes over after an error.

use std::cmp::{Ordering, Reverse, max};
use std::collections::{HashMap, VecDeque};
use std::net::IpAddr;

use tr_base::net::SocketAddress;
use tr_base::types::{AnnounceKey, PeerId, Sha1Digest, TorrentId, TrackerId};
use tr_crypto::random;
use tr_metainfo::trackers::{AnnounceList, Tracker as TrackerInfo};
use tr_metainfo::url::tracker_log_name;

use crate::{
    AnnounceRequest, AnnounceResponse, Event, MAX_SCRAPE_TORRENTS, ScrapeRequest, ScrapeResponse,
};

const DEFAULT_SCRAPE_INTERVAL: i64 = 30 * 60;
const DEFAULT_ANNOUNCE_INTERVAL: i64 = 10 * 60;
const DEFAULT_MIN_ANNOUNCE_INTERVAL: i64 = 2 * 60;
/// Scrapes start at multiples of this, so that several torrents can share one.
const SCRAPE_STEP: i64 = 10;

const WANTED_PEERS: u32 = 80;
const MAX_ANNOUNCES_PER_ROUND: usize = 20;
const MAX_SCRAPES_PER_ROUND: usize = 20;
/// How many torrents to leave out when a tracker complains about the size of a scrape.
const SCRAPE_REDUCTION: usize = 5;

/// Traffic that trackers want to know about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Traffic {
    Uploaded,
    Downloaded,
    /// Downloaded, but failed the check.
    Corrupt,
}

/// What the announcer needs to know about a torrent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TorrentState {
    pub is_running: bool,
    pub is_done: bool,
    /// We have all files we want, but not all of the torrent.
    pub is_partial_seed: bool,
    /// Bytes that are missing. `None` if the size is unknown.
    pub left: Option<u64>,
    pub peer_id: PeerId,
    pub key: AnnounceKey,
}

/// Provides the current state of torrents.
pub trait Torrents {
    fn state(&self, id: TorrentId) -> Option<TorrentState>;
    /// The port that peers should use.
    fn peer_port(&self) -> u16;
}

/// Links the response to an announcement to the tier it is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct AnnounceTicket {
    torrent: TorrentId,
    tier: u64,
    event: Event,
    is_running: bool,
}

impl AnnounceTicket {
    #[must_use]
    pub fn torrent(self) -> TorrentId {
        self.torrent
    }
}

/// A request that must be sent now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outgoing {
    /// The response goes to [`Announcer::announce_done`]. Without a ticket, nobody waits for it.
    Announce(Option<AnnounceTicket>, AnnounceRequest),
    /// The response goes to [`Announcer::scrape_done`].
    Scrape(ScrapeRequest),
}

/// Something a tracker told us.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Notice {
    /// The tracker refused the torrent. Only reported if the torrent has no other tracker.
    Error {
        announce_url: String,
        text: String,
    },
    ErrorClear {
        announce_url: String,
    },
    Warning {
        announce_url: String,
        text: String,
    },
    Peers(Vec<SocketAddress>),
    Counts {
        seeders: Option<i64>,
        leechers: Option<i64>,
        downloaders: Option<i64>,
    },
    /// Our address, as the tracker sees it.
    ExternalIp(IpAddr),
}

/// What a tracker is doing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Activity {
    /// Nothing, for example because the torrent is stopped.
    Inactive = 0,
    Waiting = 1,
    /// Due, but others go first.
    Queued = 2,
    Active = 3,
}

/// The last contact with a tracker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Contact {
    pub at: i64,
    pub has_succeeded: bool,
    pub did_time_out: bool,
    /// A message for the user.
    pub result: String,
}

/// The state of a tracker, for users.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrackerView {
    pub id: TrackerId,
    pub tier: usize,
    pub announce_url: String,
    pub scrape_url: String,
    /// `tracker.example.org:80`
    pub host_and_port: String,
    /// `example`
    pub site_name: String,
    /// Another tracker of the same tier is in use.
    pub is_backup: bool,

    pub announce_activity: Activity,
    /// When the last announcement was sent. Zero if there was none.
    pub announce_started_at: i64,
    pub last_announce: Option<Contact>,
    /// How many peers the tracker gave us.
    pub last_peer_count: usize,
    /// Zero unless the activity is [`Activity::Waiting`].
    pub next_announce_at: i64,

    pub scrape_activity: Activity,
    /// When the last scrape was sent. Zero if there was none.
    pub scrape_started_at: i64,
    pub last_scrape: Option<Contact>,
    /// Zero unless the activity is [`Activity::Waiting`].
    pub next_scrape_at: i64,

    pub seeders: Option<i64>,
    pub leechers: Option<i64>,
    pub downloads: Option<i64>,
    pub downloaders: Option<i64>,
}

struct Tracker {
    info: TrackerInfo,
    /// Given to us by the tracker and sent back to it.
    session_id: String,
    failures: u32,
    seeders: Option<i64>,
    leechers: Option<i64>,
    downloads: Option<i64>,
    downloaders: Option<i64>,
}

/// Keeps the old value if the new one is missing. Returns whether there was a new one.
fn update(count: &mut Option<i64>, new: Option<i64>) -> bool {
    let new = new.filter(|new| *new >= 0);
    *count = new.or(*count);
    new.is_some()
}

impl Tracker {
    fn new(info: &TrackerInfo) -> Self {
        Self {
            info: info.clone(),
            session_id: String::new(),
            failures: 0,
            seeders: None,
            leechers: None,
            downloads: None,
            downloaders: None,
        }
    }

    /// Seconds to wait before trying again.
    fn retry_interval(&self) -> i64 {
        // Many programs may have failed at the same moment. They should not all return at once.
        let minutes = |minutes: i64| minutes * 60 + i64::try_from(random::below(60)).unwrap_or(0);
        match self.failures {
            0 => 0,
            1 => 20,
            2 => minutes(5),
            3 => minutes(15),
            4 => minutes(30),
            5 => minutes(60),
            _ => minutes(120),
        }
    }
}

struct Tier {
    /// Unique, so that late responses do not reach a tier that has replaced this one.
    id: u64,
    /// Never empty.
    trackers: Vec<Tracker>,
    current: usize,

    events: VecDeque<Event>,
    announce_at: Option<i64>,
    /// When the user may ask for more peers.
    manual_announce_at: i64,
    is_announcing: bool,
    announce_started_at: i64,
    last_announce: Option<Contact>,
    last_peer_count: usize,
    announce_interval: i64,
    min_announce_interval: i64,
    /// The tracker thinks that we are running.
    is_running: bool,

    scrape_at: Option<i64>,
    is_scraping: bool,
    scrape_started_at: i64,
    last_scrape: Option<Contact>,
    scrape_interval: i64,

    /// Bytes since the tracker last heard that we stopped.
    uploaded: u64,
    downloaded: u64,
    corrupt: u64,
}

impl Tier {
    fn new(id: u64, trackers: &[TrackerInfo]) -> Self {
        Self {
            id,
            trackers: trackers.iter().map(Tracker::new).collect(),
            current: 0,
            events: VecDeque::new(),
            announce_at: None,
            manual_announce_at: 0,
            is_announcing: false,
            announce_started_at: 0,
            last_announce: None,
            last_peer_count: 0,
            announce_interval: DEFAULT_ANNOUNCE_INTERVAL,
            min_announce_interval: DEFAULT_MIN_ANNOUNCE_INTERVAL,
            is_running: false,
            scrape_at: None,
            is_scraping: false,
            scrape_started_at: 0,
            last_scrape: None,
            scrape_interval: DEFAULT_SCRAPE_INTERVAL,
            uploaded: 0,
            downloaded: 0,
            corrupt: 0,
        }
    }

    fn tracker(&self) -> &Tracker {
        &self.trackers[self.current]
    }

    fn tracker_mut(&mut self) -> &mut Tracker {
        &mut self.trackers[self.current]
    }

    fn use_next_tracker(&mut self) {
        self.current = (self.current + 1) % self.trackers.len();
        self.scrape_interval = DEFAULT_SCRAPE_INTERVAL;
        self.announce_interval = DEFAULT_ANNOUNCE_INTERVAL;
        self.min_announce_interval = DEFAULT_MIN_ANNOUNCE_INTERVAL;
        self.is_announcing = false;
        self.is_scraping = false;
        self.announce_started_at = 0;
        self.scrape_started_at = 0;
    }

    fn needs_announce(&self, now: i64) -> bool {
        !self.is_announcing
            && !self.is_scraping
            && !self.events.is_empty()
            && self.announce_at.is_some_and(|at| at <= now)
    }

    fn needs_scrape(&self, now: i64) -> bool {
        !self.is_scraping
            && self.tracker().info.scrape.is_some()
            && self.scrape_at.is_some_and(|at| at <= now)
    }

    fn push_event(&mut self, event: Event, at: i64) {
        if event == Event::Stopped {
            // The tracker only has to know that we finished and that we stopped.
            self.events.retain(|event| *event == Event::Completed);
        }
        while let Some(last) = self.events.back()
            && (*last == Event::None || *last == event)
        {
            self.events.pop_back();
        }
        self.events.push_back(event);
        self.announce_at = Some(at);
    }

    fn schedule_scrape(&mut self, interval: i64, scrapes_paused: bool, now: i64) {
        let at = now.saturating_add(interval);
        let rounded_up = at.saturating_add(SCRAPE_STEP - 1).div_euclid(SCRAPE_STEP) * SCRAPE_STEP;
        self.scrape_at = (self.is_running || scrapes_paused).then_some(rounded_up);
    }

    fn request(
        &self,
        event: Event,
        info_hash: Sha1Digest,
        torrent: &TorrentState,
        port: u16,
    ) -> AnnounceRequest {
        /// Tells the tracker that we need something, although we do not know how much.
        const UNKNOWN_SIZE: u64 = i64::MAX as u64;
        AnnounceRequest {
            announce_url: self.tracker().info.announce.clone(),
            event,
            info_hash,
            peer_id: torrent.peer_id,
            key: torrent.key,
            port,
            uploaded: self.uploaded,
            downloaded: self.downloaded,
            corrupt: self.corrupt,
            left: torrent.left.unwrap_or(UNKNOWN_SIZE),
            wanted_peers: if event == Event::Stopped { 0 } else { WANTED_PEERS },
            is_partial_seed: torrent.is_partial_seed,
            tracker_id: self.tracker().session_id.clone(),
        }
    }
}

struct Torrent {
    info_hash: Sha1Digest,
    name: String,
    /// Without those that are added to all public torrents.
    own_tracker_count: usize,
    tiers: Vec<Tier>,
}

/// The trackers of all torrents.
pub struct Announcer {
    torrents: HashMap<TorrentId, Torrent>,
    by_hash: HashMap<Sha1Digest, TorrentId>,
    /// The number of torrents that each tracker accepts in one scrape.
    scrape_limits: HashMap<String, usize>,
    /// Farewells of removed torrents.
    farewells: Vec<AnnounceRequest>,
    next_tier_id: u64,
    scrapes_paused: bool,
    is_stopping: bool,
}

/// Trackers that no longer know a torrent will not do so later either.
fn is_unregistered(error: &str) -> bool {
    let error = error.to_lowercase();
    ["unregistered torrent", "torrent not registered"].iter().any(|text| error.contains(text))
}

fn is_scrape_too_long(error: &str) -> bool {
    ["Bad Request", "GET string too long", "Request-URI Too Long"]
        .iter()
        .any(|text| error.contains(text))
}

/// The message for a failure, or `None` if there was none.
fn failure(did_connect: bool, did_time_out: bool, error: &str) -> Option<&str> {
    if !did_connect {
        Some("Could not connect to tracker")
    } else if did_time_out {
        Some("Tracker did not respond")
    } else {
        Some(error).filter(|error| !error.is_empty())
    }
}

impl Announcer {
    /// `scrapes_paused` also collects statistics for torrents that are not running.
    #[must_use]
    pub fn new(scrapes_paused: bool) -> Self {
        Self {
            torrents: HashMap::new(),
            by_hash: HashMap::new(),
            scrape_limits: HashMap::new(),
            farewells: Vec::new(),
            next_tier_id: 0,
            scrapes_paused,
            is_stopping: false,
        }
    }

    /// Affects scrapes that are scheduled from now on.
    pub fn set_scrapes_paused(&mut self, scrapes_paused: bool) {
        self.scrapes_paused = scrapes_paused;
    }

    fn new_tiers(&mut self, trackers: &AnnounceList, now: i64) -> Vec<Tier> {
        trackers
            .tiers()
            .map(|trackers| {
                self.next_tier_id += 1;
                let mut tier = Tier::new(self.next_tier_id, trackers);
                tier.schedule_scrape(0, self.scrapes_paused, now);
                tier
            })
            .collect()
    }

    /// Adds a torrent. It is not announced before [`Self::announce`].
    ///
    /// `extra_trackers` are used in addition, but errors from them do not concern the user.
    pub fn add_torrent(
        &mut self,
        id: TorrentId,
        info_hash: Sha1Digest,
        name: &str,
        trackers: &AnnounceList,
        extra_trackers: &AnnounceList,
        now: i64,
    ) {
        let mut all = trackers.clone();
        all.extend(extra_trackers);
        let tiers = self.new_tiers(&all, now);
        let name = name.to_owned();
        let own_tracker_count = trackers.len();
        self.torrents.insert(id, Torrent { info_hash, name, own_tracker_count, tiers });
        self.by_hash.insert(info_hash, id);
    }

    /// Replaces the trackers of a torrent. Those that stay keep their state.
    pub fn set_trackers(
        &mut self,
        id: TorrentId,
        trackers: &AnnounceList,
        extra_trackers: &AnnounceList,
        is_running: bool,
        now: i64,
    ) {
        let mut all = trackers.clone();
        all.extend(extra_trackers);
        let new_tiers = self.new_tiers(&all, now);
        let Some(torrent) = self.torrents.get_mut(&id) else {
            return;
        };
        let mut old_tiers = std::mem::take(&mut torrent.tiers);
        for mut tier in new_tiers {
            for tracker in &mut tier.trackers {
                let mut old = old_tiers.iter().flat_map(|tier| &tier.trackers);
                if let Some(old) = old.find(|old| old.info.announce == tracker.info.announce) {
                    tracker.seeders = old.seeders;
                    tracker.leechers = old.leechers;
                    tracker.downloads = old.downloads;
                    tracker.downloaders = old.downloaders;
                    tracker.session_id.clone_from(&old.session_id);
                    tracker.failures = old.failures;
                }
            }
            // If the tracker in use stays, its tier goes on as before.
            let same = old_tiers.iter().enumerate().find_map(|(old_index, old)| {
                let url = &old.tracker().info.announce;
                let index = tier.trackers.iter().position(|new| new.info.announce == *url)?;
                Some((old_index, index))
            });
            if let Some((old_index, index)) = same {
                let old = old_tiers.swap_remove(old_index);
                tier = Tier { trackers: tier.trackers, current: index, ..old };
            } else if is_running {
                tier.push_event(Event::Started, now);
            }
            torrent.tiers.push(tier);
        }
        torrent.own_tracker_count = trackers.len();
    }

    /// Removes a torrent. Its trackers are told in the next round.
    pub fn remove_torrent(&mut self, id: TorrentId, state: &TorrentState, port: u16) {
        let Some(torrent) = self.torrents.remove(&id) else {
            return;
        };
        self.by_hash.remove(&torrent.info_hash);
        let is_known = |tier: &&Tier| {
            tier.is_running && tier.last_announce.as_ref().is_some_and(|last| last.has_succeeded)
        };
        self.farewells.extend(
            torrent
                .tiers
                .iter()
                .filter(is_known)
                .map(|tier| tier.request(Event::Stopped, torrent.info_hash, state, port)),
        );
    }

    /// Changes the name that log messages use.
    pub fn rename_torrent(&mut self, id: TorrentId, name: &str) {
        if let Some(torrent) = self.torrents.get_mut(&id) {
            name.clone_into(&mut torrent.name);
        }
    }

    /// Tells the trackers of a torrent about an event as soon as possible.
    ///
    /// [`Event::None`] asks for more peers. A new port counts as [`Event::Started`].
    pub fn announce(&mut self, id: TorrentId, event: Event, now: i64) {
        for tier in self.torrents.get_mut(&id).into_iter().flat_map(|torrent| &mut torrent.tiers) {
            tier.push_event(event, now);
        }
    }

    pub fn add_traffic(&mut self, id: TorrentId, kind: Traffic, bytes: u64) {
        for tier in self.torrents.get_mut(&id).into_iter().flat_map(|torrent| &mut torrent.tiers) {
            let total = match kind {
                Traffic::Uploaded => &mut tier.uploaded,
                Traffic::Downloaded => &mut tier.downloaded,
                Traffic::Corrupt => &mut tier.corrupt,
            };
            *total += bytes;
        }
    }

    /// When the user may ask for more peers. `None` if no tracker is in contact with us.
    #[must_use]
    pub fn next_manual_announce(&self, id: TorrentId) -> Option<i64> {
        let tiers = &self.torrents.get(&id)?.tiers;
        tiers.iter().filter(|tier| tier.is_running).map(|tier| tier.manual_announce_at).min()
    }

    /// Whether the user may ask for more peers now, if the torrent is running.
    #[must_use]
    pub fn can_announce_manually(&self, id: TorrentId, now: i64) -> bool {
        let tiers = self.torrents.get(&id).into_iter().flat_map(|torrent| &torrent.tiers);
        tiers.into_iter().any(|tier| tier.manual_announce_at <= now)
    }

    /// From now on, only farewells are sent.
    pub fn begin_stopping(&mut self) {
        self.is_stopping = true;
    }

    /// Returns the requests that are due. Call this about twice a second.
    pub fn round(&mut self, torrents: &impl Torrents, now: i64) -> Vec<Outgoing> {
        let mut outgoing: Vec<_> =
            self.farewells.drain(..).map(|request| Outgoing::Announce(None, request)).collect();
        if !self.is_stopping {
            // Starting a scrape delays announcements of the same tier, unless they are due already.
            let announces = self.start_announces(torrents, now);
            outgoing.extend(self.start_scrapes(now).into_iter().map(Outgoing::Scrape));
            outgoing.extend(announces);
        }
        outgoing
    }

    fn start_scrapes(&mut self, now: i64) -> Vec<ScrapeRequest> {
        let mut requests: Vec<ScrapeRequest> = Vec::new();
        for torrent in self.torrents.values_mut() {
            let info_hash = torrent.info_hash;
            for tier in torrent.tiers.iter_mut().filter(|tier| tier.needs_scrape(now)) {
                let Some(url) = tier.tracker().info.scrape.clone() else {
                    continue;
                };
                let limit = self.scrape_limits.get(&url).copied().unwrap_or(MAX_SCRAPE_TORRENTS);
                let shared = requests
                    .iter_mut()
                    .find(|request| request.scrape_url == url && request.info_hashes.len() < limit);
                if let Some(request) = shared {
                    request.info_hashes.push(info_hash);
                } else if requests.len() < MAX_SCRAPES_PER_ROUND {
                    requests.push(ScrapeRequest { scrape_url: url, info_hashes: vec![info_hash] });
                } else {
                    continue;
                }
                tier.is_scraping = true;
                tier.scrape_started_at = now;
            }
        }
        requests
    }

    fn start_announces(&mut self, torrents: &impl Torrents, now: i64) -> Vec<Outgoing> {
        let mut due: Vec<_> = self
            .torrents
            .iter_mut()
            .filter(|(_, torrent)| torrent.tiers.iter().any(|tier| tier.needs_announce(now)))
            .filter_map(|(&id, torrent)| Some((id, torrents.state(id)?, torrent)))
            .flat_map(|(id, state, torrent)| {
                let info_hash = torrent.info_hash;
                let tiers = torrent.tiers.iter_mut().filter(|tier| tier.needs_announce(now));
                tiers.map(move |tier| (id, state, info_hash, tier))
            })
            .collect();
        due.sort_by(|(_, a_state, _, a), (_, b_state, _, b)| {
            compare_urgency(a, a_state.is_done, b, b_state.is_done)
        });
        due.into_iter()
            .take(MAX_ANNOUNCES_PER_ROUND)
            .filter_map(|(id, state, info_hash, tier)| {
                let event = tier.events.pop_front()?;
                let request = tier.request(event, info_hash, &state, torrents.peer_port());
                tier.is_announcing = true;
                tier.announce_started_at = now;
                let is_running = state.is_running;
                let ticket = AnnounceTicket { torrent: id, tier: tier.id, event, is_running };
                Some(Outgoing::Announce(Some(ticket), request))
            })
            .collect()
    }

    /// Handles the response to an announcement. There may be two, one for each address family.
    pub fn announce_done(
        &mut self,
        ticket: AnnounceTicket,
        response: AnnounceResponse,
        now: i64,
    ) -> Vec<Notice> {
        let mut notices: Vec<_> =
            response.external_ip.map(Notice::ExternalIp).into_iter().collect();
        let scrapes_paused = self.scrapes_paused;
        let Some(torrent) = self.torrents.get_mut(&ticket.torrent) else {
            return notices;
        };
        let Some(tier) = torrent.tiers.iter_mut().find(|tier| tier.id == ticket.tier) else {
            return notices;
        };

        if response.min_interval > 0 {
            tier.min_announce_interval = response.min_interval;
        }
        if response.interval > 0 {
            tier.announce_interval = response.interval;
        }
        tier.is_announcing = false;
        tier.manual_announce_at = now.saturating_add(tier.min_announce_interval);

        let announce_url = tier.tracker().info.announce.clone();
        let AnnounceResponse { did_connect, did_time_out, .. } = response;
        if let Some(error) = failure(did_connect, did_time_out, &response.error) {
            // With several trackers, one that fails is not worth mentioning.
            if did_connect && !did_time_out && torrent.own_tracker_count < 2 {
                notices.push(Notice::Error { announce_url, text: error.to_owned() });
            }
            let wait =
                if response.interval > 0 { response.interval } else { response.min_interval };
            tier.last_announce = Some(Contact {
                at: now,
                has_succeeded: false,
                did_time_out,
                result: error.to_owned(),
            });
            handle_announce_error(tier, &torrent.name, error, ticket.event, wait, now);
            return notices;
        }

        notices.push(Notice::ErrorClear { announce_url: announce_url.clone() });
        let tracker = tier.tracker_mut();
        tracker.failures = 0;
        let new_counts = usize::from(update(&mut tracker.seeders, response.seeders))
            + usize::from(update(&mut tracker.leechers, response.leechers))
            + usize::from(update(&mut tracker.downloads, response.downloads));
        if !response.tracker_id.is_empty() {
            tracker.session_id = response.tracker_id;
        }
        let can_scrape = tracker.info.scrape.is_some();

        let has_warning = !response.warning.is_empty();
        let result = if has_warning { response.warning.clone() } else { "Success".to_owned() };
        tier.last_announce =
            Some(Contact { at: now, has_succeeded: true, did_time_out: false, result });
        tier.last_peer_count = response.peers.len();
        if has_warning {
            notices.push(Notice::Warning { announce_url, text: response.warning });
        }
        if !response.peers.is_empty() {
            log::debug!("{}: tracker gave {} peers", torrent.name, response.peers.len());
            notices.push(Notice::Peers(response.peers));
        }
        notices.push(Notice::Counts {
            seeders: response.seeders,
            leechers: response.leechers,
            downloaders: None,
        });
        tier.is_running = ticket.is_running;

        // Some trackers include all statistics here, which saves a scrape.
        let last_scrape_at = tier.last_scrape.as_ref().map_or(0, |last| last.at);
        if new_counts >= 3 || (new_counts >= 1 && !can_scrape) {
            tier.schedule_scrape(tier.scrape_interval, scrapes_paused, now);
            let result = tier.last_scrape.take().map(|last| last.result).unwrap_or_default();
            tier.last_scrape =
                Some(Contact { at: now, has_succeeded: true, did_time_out: false, result });
        } else if last_scrape_at + tier.scrape_interval <= now {
            tier.schedule_scrape(0, scrapes_paused, now);
        }

        if ticket.event == Event::Stopped {
            // The next start begins a new count.
            tier.uploaded = 0;
            tier.downloaded = 0;
            tier.corrupt = 0;
        } else if tier.events.is_empty() {
            tier.push_event(Event::None, now.saturating_add(tier.announce_interval));
        }
        notices
    }

    /// Handles the response to a scrape.
    pub fn scrape_done(&mut self, response: &ScrapeResponse, now: i64) -> Vec<(TorrentId, Notice)> {
        let mut notices = Vec::new();
        let error = failure(response.did_connect, response.did_time_out, &response.error);
        for row in &response.rows {
            let Some(id) = self.by_hash.get(&row.info_hash) else {
                continue;
            };
            let Some(torrent) = self.torrents.get_mut(id) else {
                continue;
            };
            let Some(tier) = torrent.tiers.iter_mut().find(|tier| {
                tier.tracker().info.scrape.as_deref() == Some(response.scrape_url.as_str())
            }) else {
                continue;
            };
            tier.is_scraping = false;
            tier.last_scrape = Some(Contact {
                at: now,
                has_succeeded: error.is_none(),
                did_time_out: response.did_time_out,
                result: error.unwrap_or_default().to_owned(),
            });
            if let Some(error) = error {
                let tracker = tier.tracker_mut();
                tracker.failures += 1;
                let site = tracker_log_name(&tracker.info.announce);
                log::debug!("{}: Tracker '{site}' scrape error: {error}", torrent.name);
                tier.use_next_tracker();
                let wait = tier.tracker().retry_interval();
                tier.schedule_scrape(wait, self.scrapes_paused, now);
                continue;
            }

            tier.scrape_interval = max(DEFAULT_SCRAPE_INTERVAL, response.min_request_interval);
            tier.schedule_scrape(tier.scrape_interval, self.scrapes_paused, now);
            let tracker = tier.tracker_mut();
            tracker.failures = 0;
            update(&mut tracker.seeders, row.seeders);
            update(&mut tracker.leechers, row.leechers);
            update(&mut tracker.downloads, row.downloads);
            update(&mut tracker.downloaders, row.downloaders);
            let counts = Notice::Counts {
                seeders: row.seeders,
                leechers: row.leechers,
                downloaders: row.downloaders,
            };
            notices.push((*id, counts));
        }
        self.reduce_scrape_limit(response);
        notices
    }

    fn reduce_scrape_limit(&mut self, response: &ScrapeResponse) {
        if !is_scrape_too_long(&response.error) {
            return;
        }
        let limit =
            self.scrape_limits.entry(response.scrape_url.clone()).or_insert(MAX_SCRAPE_TORRENTS);
        // Several scrapes may have failed at once. Only the first one counts.
        if *limit >= response.rows.len() && *limit > 1 {
            *limit = limit.saturating_sub(SCRAPE_REDUCTION).max(1);
            let site = tracker_log_name(&response.scrape_url);
            log::debug!("{site}: Reducing multiscrape max to {limit}");
        }
    }

    /// The number of trackers of a torrent.
    #[must_use]
    pub fn tracker_count(&self, id: TorrentId) -> usize {
        let tiers = self.torrents.get(&id).into_iter().flat_map(|torrent| &torrent.tiers);
        tiers.map(|tier| tier.trackers.len()).sum()
    }

    /// Describes the trackers of a torrent.
    #[must_use]
    pub fn trackers(&self, id: TorrentId, is_running: bool, now: i64) -> Vec<TrackerView> {
        let tiers = self.torrents.get(&id).into_iter().flat_map(|torrent| &torrent.tiers);
        tiers
            .enumerate()
            .flat_map(|(index, tier)| {
                let views = (0..tier.trackers.len()).map(move |tracker| (index, tier, tracker));
                views.map(|(index, tier, tracker)| view(index, tier, tracker, is_running, now))
            })
            .collect()
    }
}

/// Which of two announcements goes first when there are too many.
fn compare_urgency(a: &Tier, a_is_done: bool, b: &Tier, b_is_done: bool) -> Ordering {
    let key = |tier: &Tier, is_done: bool| {
        let tracker = tier.tracker();
        let downloaders = tracker.downloaders.unwrap_or(-1) + tracker.leechers.unwrap_or(-1);
        (
            Reverse(tier.events.iter().max().copied()),
            // Torrents where we might upload.
            Reverse(downloaders),
            // Torrents where we might download.
            is_done,
            // Statistics that would be a loss if the program ended.
            Reverse(tier.uploaded + tier.downloaded),
            tier.announce_at,
            tier.id,
        )
    };
    key(a, a_is_done).cmp(&key(b, b_is_done))
}

fn handle_announce_error(
    tier: &mut Tier,
    torrent_name: &str,
    error: &str,
    event: Event,
    wait: i64,
    now: i64,
) {
    let tracker = tier.tracker_mut();
    tracker.failures += 1;
    let site = tracker_log_name(&tracker.info.announce);
    tier.use_next_tracker();
    if is_unregistered(error) {
        log::error!("{torrent_name}: Announce error: {error} ({site})");
        tier.announce_at = None;
        return;
    }
    let wait = max(wait, tier.tracker().retry_interval());
    log::warn!("{torrent_name}: Announce error: {error} (Retrying in {wait} seconds) ({site})");
    tier.push_event(event, now.saturating_add(wait));
}

fn view(
    index: usize,
    tier: &Tier,
    tracker_index: usize,
    is_running: bool,
    now: i64,
) -> TrackerView {
    let tracker = &tier.trackers[tracker_index];
    let url = tracker.info.url();
    let is_backup = tracker_index != tier.current;
    let activity = |is_active: bool, at: Option<i64>| match at {
        _ if is_active => Activity::Active,
        None => Activity::Inactive,
        Some(at) if at > now => Activity::Waiting,
        Some(_) => Activity::Queued,
    };
    let mut view = TrackerView {
        id: tracker.info.id,
        tier: index,
        announce_url: tracker.info.announce.clone(),
        scrape_url: tracker.info.scrape.clone().unwrap_or_default(),
        host_and_port: format!("{}:{}", url.host, url.port),
        site_name: url.site_name().to_owned(),
        is_backup,
        announce_activity: Activity::Inactive,
        announce_started_at: 0,
        last_announce: None,
        last_peer_count: 0,
        next_announce_at: 0,
        scrape_activity: Activity::Inactive,
        scrape_started_at: tier.scrape_started_at,
        last_scrape: None,
        next_scrape_at: 0,
        seeders: tracker.seeders,
        leechers: tracker.leechers,
        downloads: tracker.downloads,
        downloaders: tracker.downloaders,
    };
    if !is_backup {
        view.announce_activity =
            activity(tier.is_announcing, tier.announce_at.filter(|_| is_running));
        view.announce_started_at = tier.announce_started_at;
        view.last_announce = tier.last_announce.clone();
        view.last_peer_count = tier.last_peer_count;
        view.scrape_activity = activity(tier.is_scraping, tier.scrape_at);
        view.last_scrape = tier.last_scrape.clone();
        if view.announce_activity == Activity::Waiting {
            view.next_announce_at = tier.announce_at.unwrap_or(0);
        }
        if view.scrape_activity == Activity::Waiting {
            view.next_scrape_at = tier.scrape_at.unwrap_or(0);
        }
    }
    view
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_000_000;
    const PORT: u16 = 51413;
    const URL: &str = "http://one.example/announce";
    const SECOND_URL: &str = "http://two.example/announce";

    struct Fake(HashMap<TorrentId, TorrentState>);

    impl Torrents for Fake {
        fn state(&self, id: TorrentId) -> Option<TorrentState> {
            self.0.get(&id).copied()
        }

        fn peer_port(&self) -> u16 {
            PORT
        }
    }

    fn state() -> TorrentState {
        TorrentState {
            is_running: true,
            is_done: false,
            is_partial_seed: false,
            left: Some(1000),
            peer_id: [9; 20],
            key: 5,
        }
    }

    fn list(tiers: &[&[&str]]) -> AnnounceList {
        let mut list = AnnounceList::new();
        for (tier, urls) in (0..).zip(tiers) {
            for url in *urls {
                assert!(list.add_to_tier(url, tier));
            }
        }
        list
    }

    /// An announcer with torrents that have the same trackers.
    fn fixture(count: i32, tiers: &[&[&str]]) -> (Announcer, Fake) {
        let mut announcer = Announcer::new(false);
        let mut torrents = HashMap::new();
        for id in 1..=count {
            let info_hash = [u8::try_from(id).expect("small"); 20];
            let none = AnnounceList::new();
            announcer.add_torrent(id, info_hash, "torrent", &list(tiers), &none, NOW);
            torrents.insert(id, state());
        }
        (announcer, Fake(torrents))
    }

    fn success() -> AnnounceResponse {
        AnnounceResponse { did_connect: true, interval: 1800, ..AnnounceResponse::default() }
    }

    /// Takes the only announcement of a round. Scrapes are answered at once.
    fn one_announce(
        announcer: &mut Announcer,
        torrents: &Fake,
        now: i64,
    ) -> (AnnounceTicket, AnnounceRequest) {
        let mut announces = Vec::new();
        for outgoing in announcer.round(torrents, now) {
            match outgoing {
                Outgoing::Announce(ticket, request) => {
                    announces.push((ticket.expect("a ticket"), request));
                }
                Outgoing::Scrape(request) => {
                    let response =
                        ScrapeResponse { did_connect: true, ..ScrapeResponse::new(&request) };
                    announcer.scrape_done(&response, now);
                }
            }
        }
        assert_eq!(announces.len(), 1);
        announces.remove(0)
    }

    fn is_quiet(announcer: &mut Announcer, torrents: &Fake, now: i64) -> bool {
        !announcer
            .round(torrents, now)
            .iter()
            .any(|outgoing| matches!(outgoing, Outgoing::Announce(..)))
    }

    #[test]
    fn a_torrent_starts_reannounces_and_stops() {
        let (mut announcer, torrents) = fixture(1, &[&[URL]]);
        assert_eq!(announcer.round(&torrents, NOW), []);

        announcer.announce(1, Event::Started, NOW);
        announcer.add_traffic(1, Traffic::Uploaded, 10);
        announcer.add_traffic(1, Traffic::Downloaded, 20);
        announcer.add_traffic(1, Traffic::Corrupt, 30);
        let (ticket, request) = one_announce(&mut announcer, &torrents, NOW);
        let expected = AnnounceRequest {
            announce_url: URL.to_owned(),
            event: Event::Started,
            info_hash: [1; 20],
            peer_id: [9; 20],
            key: 5,
            port: PORT,
            uploaded: 10,
            downloaded: 20,
            corrupt: 30,
            left: 1000,
            wanted_peers: 80,
            is_partial_seed: false,
            tracker_id: String::new(),
        };
        assert_eq!(request, expected);
        assert!(is_quiet(&mut announcer, &torrents, NOW));

        let peers = vec![SocketAddress::parse("1.2.3.4:5").expect("valid")];
        let response = AnnounceResponse {
            peers: peers.clone(),
            seeders: Some(3),
            leechers: Some(4),
            tracker_id: "abc".to_owned(),
            ..success()
        };
        let notices = announcer.announce_done(ticket, response, NOW + 1);
        let counts = Notice::Counts { seeders: Some(3), leechers: Some(4), downloaders: None };
        let clear = Notice::ErrorClear { announce_url: URL.to_owned() };
        assert_eq!(notices, [clear, Notice::Peers(peers), counts]);
        assert_eq!(announcer.next_manual_announce(1), Some(NOW + 121));
        assert!(!announcer.can_announce_manually(1, NOW + 120));

        // The tracker did not send all statistics, so it is scraped.
        let scrape = ScrapeRequest {
            scrape_url: "http://one.example/scrape".to_owned(),
            info_hashes: vec![[1; 20]],
        };
        assert_eq!(announcer.round(&torrents, NOW + 10), [Outgoing::Scrape(scrape.clone())]);
        let row = crate::ScrapeRow {
            seeders: Some(5),
            leechers: Some(6),
            downloaders: Some(7),
            ..ScrapeResponse::new(&scrape).rows[0]
        };
        let response =
            ScrapeResponse { did_connect: true, rows: vec![row], ..ScrapeResponse::new(&scrape) };
        let counts = Notice::Counts { seeders: Some(5), leechers: Some(6), downloaders: Some(7) };
        assert_eq!(announcer.scrape_done(&response, NOW + 11), [(1, counts)]);

        assert!(is_quiet(&mut announcer, &torrents, NOW + 1800));
        let (ticket, request) = one_announce(&mut announcer, &torrents, NOW + 1801);
        assert_eq!((request.event, request.tracker_id.as_str()), (Event::None, "abc"));
        assert_eq!(request.uploaded, 10);
        announcer.announce_done(ticket, success(), NOW + 1802);

        announcer.announce(1, Event::Stopped, NOW + 1900);
        let (ticket, request) = one_announce(&mut announcer, &torrents, NOW + 1900);
        assert_eq!((request.event, request.wanted_peers), (Event::Stopped, 0));
        announcer.announce_done(ticket, success(), NOW + 1901);
        announcer.announce(1, Event::Started, NOW + 2000);
        let (_, request) = one_announce(&mut announcer, &torrents, NOW + 2000);
        assert_eq!((request.uploaded, request.downloaded, request.corrupt), (0, 0, 0));
    }

    #[test]
    fn redundant_events_are_dropped() {
        let queue = |events: &[Event]| {
            let mut tier = Tier::new(1, list(&[&[URL]]).tiers().next().expect("a tier"));
            for event in events {
                tier.push_event(*event, NOW);
            }
            Vec::from(tier.events)
        };
        use Event::{Completed, None, Started, Stopped};
        assert_eq!(queue(&[Started, None, None]), [Started, None]);
        assert_eq!(queue(&[None, Started, Started]), [Started]);
        assert_eq!(queue(&[Started, Completed, None, Stopped]), [Completed, Stopped]);
        assert_eq!(queue(&[Started, Stopped]), [Stopped]);
        assert_eq!(queue(&[Stopped, Started]), [Stopped, Started]);
    }

    #[test]
    fn after_an_error_the_next_tracker_is_used() {
        let (mut announcer, torrents) = fixture(1, &[&[URL, SECOND_URL]]);
        announcer.announce(1, Event::Started, NOW);
        let (ticket, _) = one_announce(&mut announcer, &torrents, NOW);
        let failure = AnnounceResponse::failed(false, true, "");
        assert_eq!(announcer.announce_done(ticket, failure.clone(), NOW), []);
        let (ticket, request) = one_announce(&mut announcer, &torrents, NOW);
        assert_eq!((request.announce_url.as_str(), request.event), (SECOND_URL, Event::Started));

        announcer.announce_done(ticket, failure, NOW);
        assert!(is_quiet(&mut announcer, &torrents, NOW + 19));
        let (_, request) = one_announce(&mut announcer, &torrents, NOW + 20);
        assert_eq!(request.announce_url, URL);
    }

    #[test]
    fn errors_are_only_reported_for_a_single_tracker() {
        let refusal = AnnounceResponse::failed(true, false, "go away");
        for (tiers, expected) in [(&[&[URL][..]][..], 1), (&[&[URL], &[SECOND_URL]], 0)] {
            let (mut announcer, torrents) = fixture(1, tiers);
            announcer.announce(1, Event::Started, NOW);
            let outgoing = announcer.round(&torrents, NOW);
            let Some(Outgoing::Announce(Some(ticket), _)) = outgoing.first() else {
                unreachable!("an announcement");
            };
            let notices = announcer.announce_done(*ticket, refusal.clone(), NOW);
            assert_eq!(notices.len(), expected);
        }
    }

    #[test]
    fn unregistered_torrents_are_not_announced_again() {
        let (mut announcer, torrents) = fixture(1, &[&[URL]]);
        announcer.announce(1, Event::Started, NOW);
        let (ticket, _) = one_announce(&mut announcer, &torrents, NOW);
        let refusal = AnnounceResponse::failed(true, false, "Unregistered torrent");
        announcer.announce_done(ticket, refusal, NOW);
        assert!(is_quiet(&mut announcer, &torrents, NOW + 1_000_000));
        let view = &announcer.trackers(1, true, NOW + 1)[0];
        assert_eq!(view.announce_activity, Activity::Inactive);
    }

    #[test]
    fn urgent_announcements_go_first() {
        let (mut announcer, torrents) = fixture(30, &[&[URL]]);
        for id in 1..=30 {
            announcer.announce(id, if id == 30 { Event::Stopped } else { Event::Started }, NOW);
        }
        announcer.add_traffic(29, Traffic::Uploaded, 1);
        let first = announcer.round(&torrents, NOW);
        assert_eq!(first.len(), 20);
        let id = |outgoing: &Outgoing| match outgoing {
            Outgoing::Announce(Some(ticket), _) => ticket.torrent,
            _ => 0,
        };
        assert_eq!([id(&first[0]), id(&first[1])], [30, 29]);
        assert_eq!(announcer.round(&torrents, NOW).len(), 10);
    }

    #[test]
    fn scrapes_are_shared_and_shrink_if_they_are_too_long() {
        let (mut announcer, torrents) = fixture(70, &[&[URL]]);
        announcer.set_scrapes_paused(true);
        for tier in announcer.torrents.values_mut().flat_map(|torrent| &mut torrent.tiers) {
            tier.schedule_scrape(0, true, NOW);
        }
        let sizes = |outgoing: &[Outgoing]| -> Vec<usize> {
            let scrape = |outgoing: &Outgoing| match outgoing {
                Outgoing::Scrape(request) => Some(request.info_hashes.len()),
                Outgoing::Announce(..) => None,
            };
            outgoing.iter().filter_map(scrape).collect()
        };
        let outgoing = announcer.round(&torrents, NOW);
        assert_eq!(sizes(&outgoing), [60, 10]);
        for outgoing in &outgoing {
            if let Outgoing::Scrape(request) = outgoing {
                let response = ScrapeResponse {
                    did_connect: true,
                    error: "Tracker HTTP response 414 (Request-URI Too Long)".to_owned(),
                    ..ScrapeResponse::new(request)
                };
                assert_eq!(announcer.scrape_done(&response, NOW), []);
            }
        }
        assert_eq!(sizes(&announcer.round(&torrents, NOW + 30)), [50, 20]);
    }

    #[test]
    fn edited_trackers_keep_their_state() {
        let (mut announcer, torrents) = fixture(1, &[&[URL]]);
        announcer.announce(1, Event::Started, NOW);
        let (ticket, _) = one_announce(&mut announcer, &torrents, NOW);
        let both = list(&[&[SECOND_URL], &[URL]]);
        announcer.set_trackers(1, &both, &AnnounceList::new(), true, NOW);
        let (_, request) = one_announce(&mut announcer, &torrents, NOW);
        assert_eq!((request.announce_url.as_str(), request.event), (SECOND_URL, Event::Started));

        // The response that was under way still counts.
        let response = AnnounceResponse { seeders: Some(3), ..success() };
        assert!(!announcer.announce_done(ticket, response, NOW).is_empty());
        let views = announcer.trackers(1, true, NOW);
        assert_eq!([views[0].seeders, views[1].seeders], [None, Some(3)]);
        assert_eq!(views[1].next_announce_at, NOW + 1800);
    }

    #[test]
    fn removed_torrents_say_goodbye() {
        let (mut announcer, torrents) = fixture(2, &[&[URL]]);
        announcer.announce(1, Event::Started, NOW);
        let (ticket, _) = one_announce(&mut announcer, &torrents, NOW);
        announcer.announce_done(ticket, success(), NOW);
        announcer.add_traffic(1, Traffic::Uploaded, 10);
        // The second one was never announced.
        announcer.remove_torrent(1, &state(), PORT);
        announcer.remove_torrent(2, &state(), PORT);
        announcer.begin_stopping();
        let outgoing = announcer.round(&torrents, NOW);
        let [Outgoing::Announce(None, request)] = &outgoing[..] else {
            unreachable!("one farewell: {outgoing:?}");
        };
        assert_eq!((request.event, request.uploaded), (Event::Stopped, 10));
        assert_eq!(announcer.round(&torrents, NOW), []);
        assert_eq!(announcer.announce_done(ticket, success(), NOW), []);
    }

    #[test]
    fn views_describe_the_trackers() {
        let (mut announcer, torrents) =
            fixture(1, &[&[URL, SECOND_URL], &["udp://three.example.co.uk:80/x"]]);
        let views = announcer.trackers(1, true, NOW);
        assert_eq!(announcer.tracker_count(1), 3);
        let hosts: Vec<_> = views
            .iter()
            .map(|view| (view.tier, view.is_backup, view.host_and_port.as_str()))
            .collect();
        let expected = [
            (0, false, "one.example:80"),
            (0, true, "two.example:80"),
            (1, false, "three.example.co.uk:80"),
        ];
        assert_eq!(hosts, expected);
        assert_eq!(views[2].site_name, "example");

        announcer.announce(1, Event::Started, NOW + 5);
        let activity =
            |announcer: &Announcer, now| announcer.trackers(1, true, now)[0].announce_activity;
        assert_eq!(activity(&announcer, NOW), Activity::Waiting);
        assert_eq!(activity(&announcer, NOW + 5), Activity::Queued);
        assert_eq!(announcer.trackers(1, true, NOW)[0].next_announce_at, NOW + 5);
        announcer.round(&torrents, NOW + 5);
        assert_eq!(activity(&announcer, NOW + 5), Activity::Active);
        assert_eq!(announcer.trackers(1, false, NOW)[2].announce_activity, Activity::Active);
    }
}
