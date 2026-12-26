//! Trackers tell peers about each other and collect statistics.
//!
//! [`announcer::Announcer`] decides when to contact which tracker. Its requests go to
//! [`http`] or [`udp`], depending on the tracker, and the responses go back to it.
//!
//! Times are in seconds since 1970, because users see them.

pub mod announcer;
pub mod http;
pub mod udp;

use std::net::IpAddr;
use std::time::Duration;

use tr_base::net::SocketAddress;
use tr_base::types::{AnnounceKey, PeerId, Sha1Digest};

pub const ANNOUNCE_TIMEOUT: Duration = Duration::from_secs(45);
pub const SCRAPE_TIMEOUT: Duration = Duration::from_secs(30);

/// Fits the limits of common trackers: opentracker allows 64, and the UDP protocol 74.
pub const MAX_SCRAPE_TORRENTS: usize = 60;

/// Why we contact a tracker. A higher value is more urgent.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Event {
    /// Just to stay on its list and get more peers.
    None,
    Started,
    Completed,
    Stopped,
}

impl Event {
    fn name(self) -> &'static str {
        match self {
            Self::None => "",
            Self::Started => "started",
            Self::Completed => "completed",
            Self::Stopped => "stopped",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AnnounceRequest {
    pub announce_url: String,
    pub event: Event,
    pub info_hash: Sha1Digest,
    /// Changes when the torrent is restarted.
    pub peer_id: PeerId,
    /// Lets the tracker recognise us when our address changes.
    pub key: AnnounceKey,
    /// The port on which we accept peers.
    pub port: u16,
    /// Bytes since the last [`Event::Started`].
    pub uploaded: u64,
    pub downloaded: u64,
    pub corrupt: u64,
    /// Bytes that are still missing.
    pub left: u64,
    /// The number of peers we would like to get.
    pub wanted_peers: u32,
    /// We have all files we want, but not all of the torrent.
    pub is_partial_seed: bool,
    /// Sent back to a tracker that gave it to us.
    pub tracker_id: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AnnounceResponse {
    pub did_connect: bool,
    pub did_time_out: bool,
    /// Empty if the tracker accepted the announcement.
    pub error: String,
    pub warning: String,
    /// Seconds until the next regular announcement. Zero if the tracker did not say.
    pub interval: i64,
    /// Seconds before the user may ask for another announcement. Zero if not given.
    pub min_interval: i64,
    pub seeders: Option<i64>,
    pub leechers: Option<i64>,
    pub downloads: Option<i64>,
    pub peers: Vec<SocketAddress>,
    pub tracker_id: String,
    /// Our own address, as the tracker sees it (BEP 24).
    pub external_ip: Option<IpAddr>,
}

impl AnnounceResponse {
    fn is_success(&self) -> bool {
        self.did_connect && !self.did_time_out && self.error.is_empty()
    }

    fn failed(did_connect: bool, did_time_out: bool, error: impl Into<String>) -> Self {
        Self { did_connect, did_time_out, error: error.into(), ..Self::default() }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScrapeRequest {
    pub scrape_url: String,
    /// At most [`MAX_SCRAPE_TORRENTS`].
    pub info_hashes: Vec<Sha1Digest>,
}

/// Statistics of one torrent.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ScrapeRow {
    pub info_hash: Sha1Digest,
    pub seeders: Option<i64>,
    pub leechers: Option<i64>,
    pub downloads: Option<i64>,
    /// Leechers that still download, as opposed to partial seeds (BEP 21).
    pub downloaders: Option<i64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScrapeResponse {
    pub scrape_url: String,
    pub did_connect: bool,
    pub did_time_out: bool,
    /// Empty if there was no error.
    pub error: String,
    /// One for each torrent of the request.
    pub rows: Vec<ScrapeRow>,
    /// Seconds before the next scrape. Zero if the tracker did not say.
    pub min_request_interval: i64,
}

impl ScrapeResponse {
    /// A response without any statistics.
    #[must_use]
    pub fn new(request: &ScrapeRequest) -> Self {
        Self {
            scrape_url: request.scrape_url.clone(),
            rows: request
                .info_hashes
                .iter()
                .map(|&info_hash| ScrapeRow { info_hash, ..ScrapeRow::default() })
                .collect(),
            ..Self::default()
        }
    }
}

/// Merges the responses to an announcement that was sent over both IPv4 and IPv6.
///
/// Every success counts. A failure only counts if nothing succeeded.
#[derive(Debug, Default)]
struct Attempts {
    pending: usize,
    has_succeeded: bool,
    best_failure: Option<AnnounceResponse>,
}

impl Attempts {
    fn new(count: usize) -> Self {
        Self { pending: count, ..Self::default() }
    }

    /// Returns the response to report, if any.
    fn finish(&mut self, response: AnnounceResponse) -> Option<AnnounceResponse> {
        self.pending = self.pending.saturating_sub(1);
        if response.is_success() {
            self.has_succeeded = true;
            return Some(response);
        }
        // The user should see the failure that says the most.
        let quality = |failure: &AnnounceResponse| {
            (failure.did_connect, !failure.did_time_out, !failure.error.is_empty())
        };
        if self.best_failure.as_ref().is_none_or(|best| quality(&response) > quality(best)) {
            self.best_failure = Some(response);
        }
        if self.pending == 0 && !self.has_succeeded { self.best_failure.take() } else { None }
    }

    fn is_finished(&self) -> bool {
        self.pending == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failures_only_count_when_nothing_succeeded() {
        let success = AnnounceResponse { did_connect: true, interval: 5, ..Default::default() };
        let failure = AnnounceResponse::failed(true, false, "nope");

        let mut attempts = Attempts::new(2);
        assert_eq!(attempts.finish(failure.clone()), None);
        assert_eq!(attempts.finish(success.clone()), Some(success.clone()));

        let mut attempts = Attempts::new(2);
        assert_eq!(attempts.finish(success.clone()), Some(success));
        assert_eq!(attempts.finish(failure.clone()), None);
        assert!(attempts.is_finished());

        let unreachable = AnnounceResponse::failed(false, true, "");
        for order in [[&failure, &unreachable], [&unreachable, &failure]] {
            let mut attempts = Attempts::new(2);
            assert_eq!(attempts.finish(order[0].clone()), None);
            assert_eq!(attempts.finish(order[1].clone()), Some(failure.clone()));
        }
    }
}
