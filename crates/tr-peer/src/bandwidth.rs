//! Shares bandwidth between peers and measures speeds.
//!
//! Limits form a tree: the program, then groups, then torrents, then peers. What a peer transfers
//! counts for everything above it.

use std::cmp::min;

use tr_base::types::Priority;
use tr_base::values::Speed;
use tr_crypto::random;

const HISTORY_MS: u64 = 2000;
const GRANULARITY_MS: u64 = 250;
const HISTORY_LEN: usize = 8;

/// How much a peer may transfer before it is the next one's turn.
///
/// Slightly more than two uTP packets: one leaves at once, and the next one follows soon.
const TURN_LEN: usize = 3000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    Up,
    Down,
}

impl Direction {
    pub const BOTH: [Self; 2] = [Self::Up, Self::Down];
}

/// Measures a speed over the last two seconds.
#[derive(Clone, Copy, Debug, Default)]
struct Meter {
    /// Time and number of bytes. The oldest entry is overwritten.
    entries: [(u64, u64); HISTORY_LEN],
    newest: usize,
}

impl Meter {
    fn add(&mut self, bytes: u64, now_ms: u64) {
        let (at, total) = &mut self.entries[self.newest];
        if *at + GRANULARITY_MS >= now_ms {
            *total += bytes;
        } else {
            self.newest = (self.newest + 1) % HISTORY_LEN;
            self.entries[self.newest] = (now_ms, bytes);
        }
    }

    fn speed(&self, now_ms: u64) -> Speed {
        let cutoff = now_ms.saturating_sub(HISTORY_MS);
        let recent = self.entries.iter().filter(|(at, _)| *at > cutoff);
        let bytes: u64 = recent.map(|(_, bytes)| bytes).sum();
        Speed::from_base(bytes * 1000 / HISTORY_MS)
    }
}

#[derive(Clone, Copy, Debug)]
struct Band {
    is_limited: bool,
    honors_parent: bool,
    limit: Speed,
    /// What may still be transferred until the next allocation.
    bytes_left: usize,
    /// Everything, including protocol messages.
    raw: Meter,
    /// Only the contents of torrents.
    pieces: Meter,
}

impl Default for Band {
    fn default() -> Self {
        Self {
            is_limited: false,
            honors_parent: true,
            limit: Speed::ZERO,
            bytes_left: 0,
            raw: Meter::default(),
            pieces: Meter::default(),
        }
    }
}

#[derive(Debug)]
struct Node {
    parent: Option<NodeId>,
    children: Vec<NodeId>,
    /// `None` does not limit the priority of what is below.
    priority: Option<Priority>,
    is_peer: bool,
    /// For [`Direction::Up`] and [`Direction::Down`].
    bands: [Band; 2],
}

/// A place in a [`Bandwidth`] tree.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct NodeId(usize);

/// Transfers data for the peers of a [`Bandwidth`] tree.
pub trait Transfer {
    /// Sends the protocol messages that are first in the queue.
    fn flush_messages(&mut self, bandwidth: &mut Bandwidth, peer: NodeId);
    /// Transfers up to `limit` bytes. Returns how many it were.
    fn flush(
        &mut self,
        bandwidth: &mut Bandwidth,
        peer: NodeId,
        direction: Direction,
        limit: usize,
    ) -> usize;
    /// Lets the peer transfer data as soon as its socket is ready, or stops that.
    fn set_enabled(&mut self, peer: NodeId, direction: Direction, is_enabled: bool);
}

/// The tree of limits.
#[derive(Debug, Default)]
pub struct Bandwidth {
    nodes: Vec<Option<Node>>,
    free: Vec<usize>,
}

impl Bandwidth {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn insert(
        &mut self,
        parent: Option<NodeId>,
        priority: Option<Priority>,
        is_peer: bool,
    ) -> NodeId {
        let bands = [Band::default(); 2];
        let node = Some(Node { parent: None, children: Vec::new(), priority, is_peer, bands });
        let id = match self.free.pop() {
            Some(index) => {
                self.nodes[index] = node;
                NodeId(index)
            }
            None => {
                self.nodes.push(node);
                NodeId(self.nodes.len() - 1)
            }
        };
        self.set_parent(id, parent);
        id
    }

    /// Adds the whole program, or a group of torrents.
    pub fn add_group(&mut self, parent: Option<NodeId>) -> NodeId {
        self.insert(parent, None, false)
    }

    pub fn add_torrent(&mut self, parent: NodeId) -> NodeId {
        self.insert(Some(parent), Some(Priority::Normal), false)
    }

    pub fn add_peer(&mut self, parent: NodeId) -> NodeId {
        self.insert(Some(parent), Some(Priority::Normal), true)
    }

    /// Removes a node. Its children stay without a parent.
    pub fn remove(&mut self, id: NodeId) {
        self.set_parent(id, None);
        if let Some(node) = self.nodes.get_mut(id.0).and_then(Option::take) {
            for child in node.children {
                if let Some(child) = self.node_mut(child) {
                    child.parent = None;
                }
            }
            self.free.push(id.0);
        }
    }

    fn node(&self, id: NodeId) -> Option<&Node> {
        self.nodes.get(id.0)?.as_ref()
    }

    fn node_mut(&mut self, id: NodeId) -> Option<&mut Node> {
        self.nodes.get_mut(id.0)?.as_mut()
    }

    fn band(&self, id: NodeId, direction: Direction) -> Option<&Band> {
        Some(&self.node(id)?.bands[direction as usize])
    }

    pub fn set_parent(&mut self, id: NodeId, parent: Option<NodeId>) {
        let old = self.node(id).and_then(|node| node.parent);
        if let Some(old) = old.and_then(|old| self.node_mut(old)) {
            old.children.retain(|child| *child != id);
        }
        if let Some(node) = self.node_mut(id) {
            node.parent = parent;
        }
        if let Some(parent) = parent.and_then(|parent| self.node_mut(parent)) {
            parent.children.push(id);
        }
    }

    pub fn set_priority(&mut self, id: NodeId, priority: Priority) {
        if let Some(node) = self.node_mut(id) {
            node.priority = Some(priority);
        }
    }

    /// Sets a limit. `None` removes it.
    pub fn set_limit(&mut self, id: NodeId, direction: Direction, limit: Option<Speed>) {
        if let Some(node) = self.node_mut(id) {
            let band = &mut node.bands[direction as usize];
            band.is_limited = limit.is_some();
            band.limit = limit.unwrap_or(band.limit);
        }
    }

    #[must_use]
    pub fn limit(&self, id: NodeId, direction: Direction) -> Option<Speed> {
        self.band(id, direction).filter(|band| band.is_limited).map(|band| band.limit)
    }

    /// Whether the limits above this node apply to it.
    pub fn set_honors_parent(&mut self, id: NodeId, direction: Direction, honors_parent: bool) {
        if let Some(node) = self.node_mut(id) {
            node.bands[direction as usize].honors_parent = honors_parent;
        }
    }

    /// The speed of everything, including protocol messages.
    #[must_use]
    pub fn raw_speed(&self, id: NodeId, direction: Direction, now_ms: u64) -> Speed {
        self.band(id, direction).map_or(Speed::ZERO, |band| band.raw.speed(now_ms))
    }

    /// The speed of torrent contents.
    #[must_use]
    pub fn piece_speed(&self, id: NodeId, direction: Direction, now_ms: u64) -> Speed {
        self.band(id, direction).map_or(Speed::ZERO, |band| band.pieces.speed(now_ms))
    }

    /// Whether this node uses all of its own limit.
    #[must_use]
    pub fn is_maxed_out(&self, id: NodeId, direction: Direction, now_ms: u64) -> bool {
        self.limit(id, direction)
            .is_some_and(|limit| self.raw_speed(id, direction, now_ms) >= limit)
    }

    /// Returns how many of `bytes` may be transferred now.
    #[must_use]
    pub fn clamp(&self, id: NodeId, direction: Direction, mut bytes: usize) -> usize {
        let mut next = Some(id);
        while let Some(node) = next.and_then(|id| self.node(id)) {
            let band = &node.bands[direction as usize];
            if band.is_limited {
                bytes = min(bytes, band.bytes_left);
            }
            next = node.parent.filter(|_| band.honors_parent && bytes > 0);
        }
        bytes
    }

    fn for_each_above(&mut self, id: NodeId, mut action: impl FnMut(&mut Node)) {
        let mut next = Some(id);
        while let Some(node) = next.and_then(|id| self.node_mut(id)) {
            action(node);
            next = node.parent;
        }
    }

    /// Records that data was transferred.
    pub fn consume(&mut self, id: NodeId, direction: Direction, bytes: usize, now_ms: u64) {
        self.for_each_above(id, |node| {
            let band = &mut node.bands[direction as usize];
            band.raw.add(bytes as u64, now_ms);
            band.bytes_left = band.bytes_left.saturating_sub(bytes);
        });
    }

    /// Records how much of the transferred data belongs to torrents. This is in addition to
    /// [`Self::consume`].
    pub fn consume_piece_data(
        &mut self,
        id: NodeId,
        direction: Direction,
        bytes: usize,
        now_ms: u64,
    ) {
        self.for_each_above(id, |node| {
            node.bands[direction as usize].pieces.add(bytes as u64, now_ms);
        });
    }

    /// Distributes the bandwidth of the next `period_ms`, and transfers data fairly.
    pub fn allocate(&mut self, root: NodeId, period_ms: u64, transfer: &mut impl Transfer) {
        let mut peers = Vec::new();
        self.refill(root, None, period_ms, &mut peers);
        for &(peer, _) in &peers {
            transfer.flush_messages(self, peer);
        }

        // Peers with a high priority take part in all three rounds, and those with a low one only
        // in the last.
        for lowest in [Priority::High, Priority::Normal, Priority::Low] {
            let mut round: Vec<_> = peers
                .iter()
                .filter(|(_, priority)| *priority >= lowest)
                .map(|(peer, _)| *peer)
                .collect();
            for direction in Direction::BOTH {
                self.take_turns(&mut round, direction, transfer);
            }
        }

        // With bandwidth left, peers do not have to wait for the next allocation.
        for (peer, _) in peers {
            for direction in Direction::BOTH {
                let has_bandwidth = self.clamp(peer, direction, 1024) > 0;
                transfer.set_enabled(peer, direction, has_bandwidth);
            }
        }
    }

    /// Restores the budget of a subtree and lists its peers with their priorities.
    fn refill(
        &mut self,
        id: NodeId,
        above: Option<Priority>,
        period_ms: u64,
        peers: &mut Vec<(NodeId, Priority)>,
    ) {
        let Some(node) = self.node_mut(id) else {
            return;
        };
        let priority = match (above, node.priority) {
            (Some(above), Some(own)) => Some(min(above, own)),
            (above, own) => above.or(own),
        };
        for band in node.bands.iter_mut().filter(|band| band.is_limited) {
            let bytes = band.limit.base_quantity() * period_ms / 1000;
            band.bytes_left = usize::try_from(bytes).unwrap_or(usize::MAX);
        }
        if node.is_peer {
            peers.push((id, priority.unwrap_or(Priority::Normal)));
        }
        for child in node.children.clone() {
            self.refill(child, priority, period_ms, peers);
        }
    }

    /// Lets peers transfer a little at a time, so that fast ones do not starve the others.
    fn take_turns(
        &mut self,
        peers: &mut [NodeId],
        direction: Direction,
        transfer: &mut impl Transfer,
    ) {
        // Everyone has the same chance to be first.
        for index in (1..peers.len()).rev() {
            peers.swap(index, random::below(index + 1));
        }
        let mut active = peers.to_vec();
        while !active.is_empty() {
            active.retain(|&peer| transfer.flush(self, peer, direction, TURN_LEN) == TURN_LEN);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    const NOW: u64 = 1_000_000;

    /// Peers that always have a certain amount of data to transfer.
    #[derive(Default)]
    struct Fake {
        waiting: HashMap<NodeId, usize>,
        sent: HashMap<NodeId, usize>,
        enabled: HashMap<NodeId, bool>,
    }

    impl Transfer for Fake {
        fn flush_messages(&mut self, _bandwidth: &mut Bandwidth, _peer: NodeId) {}

        fn flush(
            &mut self,
            bandwidth: &mut Bandwidth,
            peer: NodeId,
            direction: Direction,
            limit: usize,
        ) -> usize {
            if direction == Direction::Down {
                return 0;
            }
            let waiting = self.waiting.entry(peer).or_default();
            let bytes = bandwidth.clamp(peer, direction, limit.min(*waiting));
            *waiting -= bytes;
            *self.sent.entry(peer).or_default() += bytes;
            bandwidth.consume(peer, direction, bytes, NOW);
            bytes
        }

        fn set_enabled(&mut self, peer: NodeId, direction: Direction, is_enabled: bool) {
            if direction == Direction::Up {
                self.enabled.insert(peer, is_enabled);
            }
        }
    }

    fn limit(bytes: u64) -> Option<Speed> {
        Some(Speed::from_base(bytes))
    }

    #[test]
    fn speeds_cover_two_seconds() {
        let mut meter = Meter::default();
        for step in 0..20 {
            meter.add(1000, NOW + step * 100);
        }
        assert_eq!(meter.speed(NOW + 1900).base_quantity(), 10_000);
        assert_eq!(meter.speed(NOW + 3900).base_quantity(), 0);
        meter.add(500, NOW + 10_000);
        assert_eq!(meter.speed(NOW + 10_000).base_quantity(), 250);
    }

    #[test]
    fn the_lowest_limit_counts() {
        let mut bandwidth = Bandwidth::new();
        let top = bandwidth.add_group(None);
        let torrent = bandwidth.add_torrent(top);
        let peer = bandwidth.add_peer(torrent);
        assert_eq!(bandwidth.clamp(peer, Direction::Up, 9999), 9999);

        bandwidth.set_limit(top, Direction::Up, limit(2000));
        bandwidth.set_limit(torrent, Direction::Up, limit(4000));
        bandwidth.allocate(top, 500, &mut Fake::default());
        assert_eq!(bandwidth.clamp(peer, Direction::Up, 9999), 1000);
        assert_eq!(bandwidth.clamp(peer, Direction::Down, 9999), 9999);
        bandwidth.set_honors_parent(torrent, Direction::Up, false);
        assert_eq!(bandwidth.clamp(peer, Direction::Up, 9999), 2000);

        bandwidth.consume(peer, Direction::Up, 1500, NOW);
        bandwidth.consume_piece_data(peer, Direction::Up, 1400, NOW);
        assert_eq!(bandwidth.clamp(peer, Direction::Up, 9999), 500);
        assert_eq!(bandwidth.raw_speed(top, Direction::Up, NOW).base_quantity(), 750);
        assert_eq!(bandwidth.piece_speed(torrent, Direction::Up, NOW).base_quantity(), 700);
        bandwidth.set_limit(torrent, Direction::Up, None);
        assert_eq!(bandwidth.clamp(peer, Direction::Up, 9999), 9999);
    }

    #[test]
    fn peers_get_equal_shares() {
        let mut bandwidth = Bandwidth::new();
        let top = bandwidth.add_group(None);
        let torrent = bandwidth.add_torrent(top);
        let peers = [0; 4].map(|_| bandwidth.add_peer(torrent));
        bandwidth.set_limit(top, Direction::Up, limit(240_000));
        let waiting = peers.iter().map(|peer| (*peer, 1_000_000)).collect();
        let mut fake = Fake { waiting, ..Fake::default() };
        fake.waiting.insert(peers[0], 6000);
        bandwidth.allocate(top, 500, &mut fake);
        assert_eq!(fake.sent[&peers[0]], 6000);
        for peer in &peers[1..] {
            assert!(fake.sent[peer].abs_diff(38_000) <= TURN_LEN, "{:?}", fake.sent);
        }
        assert!(!fake.enabled[&peers[0]]);
    }

    #[test]
    fn important_torrents_go_first() {
        let mut bandwidth = Bandwidth::new();
        let top = bandwidth.add_group(None);
        let torrents = [Priority::High, Priority::Normal, Priority::Low].map(|priority| {
            let torrent = bandwidth.add_torrent(top);
            bandwidth.set_priority(torrent, priority);
            let peer = bandwidth.add_peer(torrent);
            bandwidth.set_priority(peer, Priority::High);
            peer
        });
        bandwidth.set_limit(top, Direction::Up, limit(60_000));
        let mut fake =
            Fake { waiting: torrents.map(|peer| (peer, 20_000)).into(), ..Fake::default() };
        bandwidth.allocate(top, 500, &mut fake);
        assert_eq!(
            torrents.map(|peer| fake.sent.get(&peer).copied().unwrap_or(0)),
            [20_000, 10_000, 0]
        );
    }

    #[test]
    fn removed_nodes_are_reused() {
        let mut bandwidth = Bandwidth::new();
        let top = bandwidth.add_group(None);
        let torrent = bandwidth.add_torrent(top);
        let peer = bandwidth.add_peer(torrent);
        bandwidth.remove(torrent);
        bandwidth.set_limit(top, Direction::Up, limit(0));
        bandwidth.allocate(top, 500, &mut Fake::default());
        assert_eq!(bandwidth.clamp(peer, Direction::Up, 10), 10);
        bandwidth.set_parent(peer, Some(top));
        assert_eq!(bandwidth.clamp(peer, Direction::Up, 10), 0);
        assert_eq!(bandwidth.add_torrent(top), torrent);
    }
}
