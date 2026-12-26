use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use tr_base::net::{AddressFamily, SocketAddress};
use tr_base::types::Sha1Digest;

use crate::engine::Engine;
use crate::state::State;
use crate::{Datagram, FoundPeers, Random};

const FAMILIES: [AddressFamily; 2] = [AddressFamily::V4, AddressFamily::V6];
const FIRST_BOOTSTRAP_DELAY: Duration = Duration::from_millis(100);
const ANNOUNCE_CHECK_INTERVAL: Duration = Duration::from_secs(1);
const MAX_SAVED_NODES: usize = 300;

/// The engine counts seconds from here, so that it can subtract without going below zero.
const CLOCK_START: u64 = 1_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Options {
    /// The port on which we accept peers.
    pub peer_port: u16,
    /// Whether there is a UDP socket for each family.
    pub has_v4: bool,
    pub has_v6: bool,
}

/// How well we are connected.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Health {
    Stopped,
    Broken,
    Poor,
    /// We know many nodes, but none of them contacts us.
    Firewalled,
    Good,
}

struct AnnounceTimes {
    /// For IPv4 and IPv6.
    next: [Instant; 2],
    last_seen: Instant,
}

/// Our node, with the timing of announcements and of the first contacts.
pub struct Dht {
    engine: Engine,
    options: Options,
    id_timestamp: i64,
    started_at: Instant,
    tick_at: Instant,
    bootstrap_queue: VecDeque<SocketAddress>,
    bootstrapped: usize,
    bootstrap_at: Option<Instant>,
    announce_check_at: Instant,
    announce_times: HashMap<Sha1Digest, AnnounceTimes>,
}

impl Dht {
    #[must_use]
    pub fn new(options: Options, state: State, now: Instant) -> Self {
        Self::with_random(options, state, Random::system(), now)
    }

    pub(crate) fn with_random(
        options: Options,
        state: State,
        random: Random,
        now: Instant,
    ) -> Self {
        let engine = Engine::new(state.id, options.has_v4, options.has_v6, random, CLOCK_START);
        let mut dht = Self {
            engine,
            options,
            id_timestamp: state.id_timestamp,
            started_at: now,
            tick_at: now,
            bootstrap_queue: VecDeque::new(),
            bootstrapped: 0,
            bootstrap_at: None,
            announce_check_at: now,
            announce_times: HashMap::new(),
        };
        dht.add_bootstrap_nodes(state.nodes, now);
        dht
    }

    fn seconds(&self, now: Instant) -> u64 {
        CLOCK_START + now.saturating_duration_since(self.started_at).as_secs()
    }

    /// Adds nodes to contact until the DHT works. They are contacted slowly, in this order.
    pub fn add_bootstrap_nodes(
        &mut self,
        nodes: impl IntoIterator<Item = SocketAddress>,
        now: Instant,
    ) {
        let Options { has_v4, has_v6, .. } = self.options;
        self.bootstrap_queue.extend(nodes.into_iter().filter(|node| match node.family() {
            AddressFamily::V4 => has_v4,
            AddressFamily::V6 => has_v6,
        }));
        if self.bootstrap_at.is_none() && !self.bootstrap_queue.is_empty() {
            self.bootstrap_at = Some(now + FIRST_BOOTSTRAP_DELAY);
        }
    }

    #[must_use]
    pub fn health(&self, family: AddressFamily, now: Instant) -> Health {
        if self.engine.table(family).is_none() {
            return Health::Stopped;
        }
        let counts = self.engine.counts(family, self.seconds(now));
        if counts.good < 4 || counts.good + counts.dubious <= 8 {
            Health::Broken
        } else if counts.good < 40 {
            Health::Poor
        } else if counts.incoming < 8 {
            Health::Firewalled
        } else {
            Health::Good
        }
    }

    /// Whether every family that has a socket is well connected.
    fn is_ready(&self, now: Instant) -> bool {
        FAMILIES
            .into_iter()
            .map(|family| self.health(family, now))
            .filter(|health| *health != Health::Stopped)
            .all(|health| health >= Health::Firewalled)
    }

    /// Contacts a node, for example a peer that told us its DHT port.
    pub fn ping(&mut self, node: SocketAddress) {
        self.engine.ping(node);
    }

    pub fn receive(&mut self, data: &[u8], from: SocketAddress, now: Instant) {
        let seconds = self.seconds(now);
        self.engine.receive(data, from, seconds);
        self.engine.tick(seconds);
        self.schedule_tick(now);
    }

    fn schedule_tick(&mut self, now: Instant) {
        let wait = self.engine.next_tick().saturating_sub(self.seconds(now));
        // Being a little late does no harm and avoids that many nodes act at once.
        let jitter = Duration::from_millis(self.engine.random().up_to(1000));
        self.tick_at = now + Duration::from_secs(wait) + jitter;
    }

    /// When to call [`Self::poll`] next.
    #[must_use]
    pub fn next_wake(&self) -> Instant {
        let next = self.tick_at.min(self.announce_check_at);
        self.bootstrap_at.map_or(next, |at| at.min(next))
    }

    /// Runs the timers that are due.
    ///
    /// `torrents` returns the torrents to announce. It is only called when needed.
    pub fn poll(&mut self, now: Instant, torrents: impl FnOnce() -> Vec<Sha1Digest>) {
        if self.bootstrap_at.is_some_and(|at| now >= at) {
            self.bootstrap(now);
        }
        if now >= self.announce_check_at {
            self.announce_check_at = now + ANNOUNCE_CHECK_INTERVAL;
            if FAMILIES.iter().any(|&family| self.health(family, now) >= Health::Poor) {
                self.announce(&torrents(), now);
            }
        }
        if now >= self.tick_at {
            let seconds = self.seconds(now);
            self.engine.tick(seconds);
            self.schedule_tick(now);
        }
    }

    fn bootstrap(&mut self, now: Instant) {
        self.bootstrap_at = None;
        // The first nodes are public servers, which should not be used without need.
        if self.is_ready(now) {
            return;
        }
        if let Some(node) = self.bootstrap_queue.pop_front() {
            self.ping(node);
            self.bootstrapped += 1;
            // A new table takes about nine nodes at once. Later ones need buckets to be split.
            let wait = match self.bootstrapped {
                0..8 => 2,
                8..16 => 15,
                _ => 40,
            };
            self.bootstrap_at = Some(now + Duration::from_secs(wait));
        }
    }

    fn announce(&mut self, torrents: &[Sha1Digest], now: Instant) {
        let seconds = self.seconds(now);
        for &info_hash in torrents {
            let times = self
                .announce_times
                .entry(info_hash)
                .or_insert(AnnounceTimes { next: [now; 2], last_seen: now });
            times.last_seen = now;
            for (family, next) in FAMILIES.into_iter().zip(&mut times.next) {
                if *next > now {
                    continue;
                }
                let port = Some(self.options.peer_port);
                let wait = if self.engine.search(info_hash, port, family, seconds) {
                    25 * 60 + self.engine.random().up_to(3 * 60)
                } else {
                    5 + self.engine.random().up_to(5)
                };
                *next = now + Duration::from_secs(wait);
            }
        }
        // A torrent that is paused for a moment is not announced again when it resumes.
        self.announce_times
            .retain(|_, times| times.last_seen == now || times.next.iter().any(|next| *next > now));
    }

    pub fn next_datagram(&mut self) -> Option<Datagram> {
        self.engine.datagrams.pop_front()
    }

    pub fn next_found_peers(&mut self) -> Option<FoundPeers> {
        let mut found = self.engine.found.pop_front()?;
        // Some implementations report peers with port 1, which are never real.
        found.peers.retain(|peer| peer.port > 1);
        Some(found)
    }

    /// The state to save when stopping. `None` if we know too few nodes to replace older data.
    #[must_use]
    pub fn state(&self, now: Instant) -> Option<State> {
        if FAMILIES.iter().all(|&family| self.health(family, now) < Health::Firewalled) {
            return None;
        }
        let seconds = self.seconds(now);
        let nodes = FAMILIES
            .into_iter()
            .filter_map(|family| self.engine.table(family))
            .flat_map(|table| table.good_nodes(MAX_SAVED_NODES, seconds))
            .collect();
        Some(State { id: self.engine.my_id(), id_timestamp: self.id_timestamp, nodes })
    }
}

#[cfg(test)]
mod tests;
