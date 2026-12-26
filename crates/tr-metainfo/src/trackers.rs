//! The trackers of a torrent, grouped into tiers.

use std::sync::atomic::{AtomicU32, Ordering};

use tr_base::strings::strip;
use tr_base::types::{TrackerId, TrackerTier};
use tr_variant::{Map, Variant};

use crate::url::Url;

#[derive(Clone, Debug)]
pub struct Tracker {
    pub announce: String,
    /// `None` if the tracker does not support scraping.
    pub scrape: Option<String>,
    pub tier: TrackerTier,
    /// Unique among all trackers of all torrents.
    pub id: TrackerId,
}

impl Tracker {
    /// The parts of the announce URL.
    #[must_use]
    pub fn url(&self) -> Url<'_> {
        Url::parse_tracker(&self.announce).unwrap_or_default()
    }
}

/// Trackers are equal if they have the same URL and tier. The ID does not count.
impl PartialEq for Tracker {
    fn eq(&self, other: &Self) -> bool {
        self.tier == other.tier && self.announce == other.announce
    }
}

impl Eq for Tracker {}

/// Sorted by tier. Trackers in one tier keep the order in which they were added.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AnnounceList {
    trackers: Vec<Tracker>,
}

/// Derives the scrape URL by replacing `/announce` in the last part of the path.
#[must_use]
pub fn announce_to_scrape(announce: &str) -> Option<String> {
    if let Some(slash) = announce.rfind('/')
        && let Some(rest) = announce[slash..].strip_prefix("/announce")
    {
        return Some(format!("{}/scrape{rest}", &announce[..slash]));
    }
    // UDP trackers use one URL for both.
    announce.starts_with("udp:").then(|| announce.to_owned())
}

impl AnnounceList {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.trackers.is_empty()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.trackers.len()
    }

    #[must_use]
    pub fn get(&self, index: usize) -> Option<&Tracker> {
        self.trackers.get(index)
    }

    pub fn iter(&self) -> std::slice::Iter<'_, Tracker> {
        self.trackers.iter()
    }

    #[must_use]
    pub fn next_tier(&self) -> TrackerTier {
        self.trackers.last().map_or(0, |tracker| tracker.tier + 1)
    }

    /// Adds a tracker in a new tier. Returns whether it was added.
    pub fn add(&mut self, announce: &str) -> bool {
        self.add_to_tier(announce, self.next_tier())
    }

    /// Adds a tracker unless its URL is invalid or already listed. Returns whether it was added.
    ///
    /// If a tracker with the same host and path is listed, the new one joins that tier instead.
    pub fn add_to_tier(&mut self, announce: &str, tier: TrackerTier) -> bool {
        static NEXT_ID: AtomicU32 = AtomicU32::new(0);

        let Some(url) = Url::parse_tracker(announce).filter(|url| self.can_add(url)) else {
            return false;
        };
        let sibling = self.trackers.iter().find(|tracker| {
            let other = tracker.url();
            other.host == url.host && other.path == url.path
        });
        let tier = sibling.map_or(tier, |tracker| tracker.tier);

        let position = self
            .trackers
            .partition_point(|tracker| tracker.tier <= tier);
        let tracker = Tracker {
            announce: announce.to_owned(),
            scrape: announce_to_scrape(announce),
            tier,
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
        };
        self.trackers.insert(position, tracker);
        true
    }

    /// Comparing the parts finds duplicates that differ only by an explicit default port.
    fn can_add(&self, url: &Url<'_>) -> bool {
        self.trackers.iter().all(|tracker| {
            let other = tracker.url();
            (
                other.scheme,
                other.host,
                other.port,
                other.path,
                other.query,
            ) != (url.scheme, url.host, url.port, url.path, url.query)
        })
    }

    /// Appends the tiers of `other` after our own.
    pub fn extend(&mut self, other: &Self) {
        let mut tier = self.next_tier();
        let mut previous = None;
        for tracker in &other.trackers {
            if previous.is_some_and(|previous| previous != tracker.tier) {
                tier += 1;
            }
            previous = Some(tracker.tier);
            self.add_to_tier(&tracker.announce, tier);
        }
    }

    /// Returns whether the tracker was listed.
    pub fn remove(&mut self, announce: &str) -> bool {
        self.remove_where(|tracker| tracker.announce == announce)
            .is_some()
    }

    /// Returns whether the tracker was listed.
    pub fn remove_id(&mut self, id: TrackerId) -> bool {
        self.remove_where(|tracker| tracker.id == id).is_some()
    }

    fn remove_where(&mut self, test: impl Fn(&Tracker) -> bool) -> Option<Tracker> {
        let position = self.trackers.iter().position(test)?;
        Some(self.trackers.remove(position))
    }

    /// Changes a tracker's URL, keeping its tier. Returns whether it was changed.
    pub fn replace(&mut self, id: TrackerId, announce: &str) -> bool {
        if !Url::parse_tracker(announce).is_some_and(|url| self.can_add(&url)) {
            return false;
        }
        match self.remove_where(|tracker| tracker.id == id) {
            Some(old) => self.add_to_tier(announce, old.tier),
            None => false,
        }
    }

    pub fn clear(&mut self) {
        self.trackers.clear();
    }

    /// Reads one URL per line. A blank line starts a new tier.
    ///
    /// Returns `None` if a URL is invalid or listed twice.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        let mut list = Self::new();
        let mut tier = 0;
        let mut tier_is_empty = true;
        for line in text.split_terminator('\n').map(strip) {
            if line.is_empty() {
                if !tier_is_empty {
                    tier += 1;
                    tier_is_empty = true;
                }
            } else if list.add_to_tier(line, tier) {
                tier_is_empty = false;
            } else {
                return None;
            }
        }
        Some(list)
    }

    /// The announce URLs of each tier.
    pub fn tiers(&self) -> impl Iterator<Item = &[Tracker]> {
        self.trackers.chunk_by(|a, b| a.tier == b.tier)
    }

    /// Sets the `announce` and `announce-list` entries of a torrent file.
    pub fn write_to(&self, torrent: &mut Map) {
        torrent.remove("announce");
        torrent.remove("announce-list");
        if let Some(first) = self.trackers.first() {
            torrent.insert("announce", first.announce.as_str());
        }
        if self.trackers.len() > 1 {
            let tiers = self.tiers().map(|tier| {
                Variant::List(
                    tier.iter()
                        .map(|tracker| tracker.announce.as_str().into())
                        .collect(),
                )
            });
            torrent.insert("announce-list", Variant::List(tiers.collect()));
        }
    }
}

/// The format that [`AnnounceList::parse`] reads.
impl std::fmt::Display for AnnounceList {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for (i, tier) in self.tiers().enumerate() {
            if i > 0 {
                writeln!(f)?;
            }
            for tracker in tier {
                writeln!(f, "{}", tracker.announce)?;
            }
        }
        Ok(())
    }
}

impl<'a> IntoIterator for &'a AnnounceList {
    type Item = &'a Tracker;
    type IntoIter = std::slice::Iter<'a, Tracker>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}
