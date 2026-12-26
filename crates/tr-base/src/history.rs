//! Counts how often something happened over the last `N` seconds.

use crate::types::Timestamp;

#[derive(Clone, Debug)]
pub struct RecentHistory<const N: usize = 60> {
    timestamps: [Timestamp; N],
    counts: [usize; N],
    newest: usize,
}

impl<const N: usize> Default for RecentHistory<N> {
    fn default() -> Self {
        Self {
            timestamps: [0; N],
            counts: [0; N],
            newest: 0,
        }
    }
}

impl<const N: usize> RecentHistory<N> {
    pub fn add(&mut self, now: Timestamp, n: usize) {
        if self.timestamps[self.newest] != now {
            self.newest = (self.newest + 1) % N;
            self.timestamps[self.newest] = now;
            self.counts[self.newest] = 0;
        }
        self.counts[self.newest] += n;
    }

    /// The number of events in the last `age_seconds`.
    #[must_use]
    pub fn count(&self, now: Timestamp, age_seconds: u32) -> usize {
        let oldest = now - Timestamp::from(age_seconds);
        self.timestamps
            .iter()
            .zip(&self.counts)
            .filter(|(timestamp, _)| **timestamp >= oldest)
            .map(|(_, count)| count)
            .sum()
    }
}
