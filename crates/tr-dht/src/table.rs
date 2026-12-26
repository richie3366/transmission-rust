//! The nodes we know, for one address family.

use tr_base::net::SocketAddress;

use crate::id::{ID_BITS, NodeId, depth, distance};
use crate::{MINUTE, Random};

const INITIAL_CAPACITY: usize = 128;
const MIN_CAPACITY: usize = 8;

/// How long a node gets to answer before it counts as pinged in vain.
const PING_TIMEOUT: u64 = 15;
/// After this many unanswered requests, a node can be replaced.
const BAD_AFTER: u32 = 3;
/// After this many, it is removed.
const REMOVED_AFTER: u32 = 4;

/// How we learned about a node.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Evidence {
    /// Another node mentioned it.
    Hearsay,
    /// It sent us a request.
    Request,
    /// It answered a request of ours.
    Reply,
}

/// Times are in seconds. Zero means never.
#[derive(Clone, Debug)]
pub struct Node {
    pub id: NodeId,
    pub address: SocketAddress,
    heard_at: u64,
    replied_at: u64,
    pinged_at: u64,
    /// Requests since the last reply.
    unanswered: u32,
}

impl Node {
    fn new(id: NodeId, address: SocketAddress, evidence: Evidence, now: u64) -> Self {
        Self {
            id,
            address,
            heard_at: if evidence >= Evidence::Request { now } else { 0 },
            replied_at: if evidence >= Evidence::Reply { now } else { 0 },
            pinged_at: 0,
            unanswered: 0,
        }
    }

    pub fn is_good(&self, now: u64) -> bool {
        self.unanswered <= 2
            && self.replied_at + 120 * MINUTE >= now
            && self.heard_at + 15 * MINUTE >= now
    }
}

struct Bucket {
    /// The lowest ID of this bucket. It extends to the start of the next one.
    first: NodeId,
    capacity: usize,
    /// Last reply from a node in this bucket.
    replied_at: u64,
    nodes: Vec<Node>,
    /// A node to try when there is room.
    candidate: Option<SocketAddress>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    pub good: usize,
    pub dubious: usize,
    /// Good nodes that contacted us first. Zero means that a firewall is in the way.
    pub incoming: usize,
}

/// Addresses that should get a ping.
pub type Pings = Vec<SocketAddress>;

pub struct Table {
    my_id: NodeId,
    /// Sorted, and covering all IDs.
    buckets: Vec<Bucket>,
    /// When a node was last added near our own ID.
    grew_at: u64,
}

impl Table {
    pub fn new(my_id: NodeId, now: u64) -> Self {
        let bucket = Bucket {
            first: [0; 20],
            capacity: INITIAL_CAPACITY,
            replied_at: 0,
            nodes: Vec::new(),
            candidate: None,
        };
        Self { my_id, buckets: vec![bucket], grew_at: now }
    }

    pub fn grew_at(&self) -> u64 {
        self.grew_at
    }

    fn index_of(&self, id: &NodeId) -> usize {
        // The first bucket starts at zero, so there is always one.
        self.buckets.partition_point(|bucket| bucket.first <= *id).saturating_sub(1)
    }

    fn my_index(&self) -> usize {
        self.index_of(&self.my_id)
    }

    /// The first bit in which IDs of a bucket differ. `None` if it holds a single ID.
    fn free_bit(&self, index: usize) -> Option<usize> {
        let next = self.buckets.get(index + 1).map_or(0, |next| depth(&next.first));
        let bit = depth(&self.buckets[index].first).max(next);
        (bit < ID_BITS).then_some(bit)
    }

    fn random_id_in(&self, index: usize, random: &mut Random) -> NodeId {
        let mut id = self.buckets[index].first;
        for bit in self.free_bit(index).unwrap_or(ID_BITS)..ID_BITS {
            if random.below(2) == 1 {
                id[bit / 8] |= 0x80 >> (bit % 8);
            }
        }
        id
    }

    /// Splits a bucket. Its nodes are returned and must be added again.
    fn split_bucket(&mut self, index: usize, pings: &mut Pings) -> Option<Vec<Node>> {
        let bit = self.free_bit(index)?;
        let bucket = &mut self.buckets[index];
        pings.extend(bucket.candidate.take());
        let mut first = bucket.first;
        first[bit / 8] |= 0x80 >> (bit % 8);
        let nodes = std::mem::take(&mut bucket.nodes);
        let large = bucket.capacity;
        let small = (large / 2).max(MIN_CAPACITY);
        // The part that will not contain our ID keeps more nodes, as it is not split again.
        let upper_is_mine = self.my_id >= first;
        bucket.capacity = if upper_is_mine { large } else { small };
        let capacity = if upper_is_mine { small } else { large };
        let replied_at = bucket.replied_at;
        self.buckets.insert(
            index + 1,
            Bucket { first, capacity, replied_at, nodes: Vec::new(), candidate: None },
        );
        Some(nodes)
    }

    /// Splits our own bucket until its nodes fit. Returns false if it cannot be split.
    fn split(&mut self, index: usize, pings: &mut Pings) -> bool {
        let Some(mut nodes) = self.split_bucket(index, pings) else {
            return false;
        };
        while let Some(node) = nodes.pop() {
            let index = self.index_of(&node.id);
            let bucket = &mut self.buckets[index];
            if bucket.nodes.len() < bucket.capacity {
                bucket.nodes.push(node);
            } else if index == self.my_index()
                && let Some(more) = self.split_bucket(index, pings)
            {
                nodes.push(node);
                nodes.extend(more);
            }
        }
        true
    }

    /// Records a node. Returns false if it is of no interest.
    pub fn learn(
        &mut self,
        id: NodeId,
        address: SocketAddress,
        evidence: Evidence,
        now: u64,
        pings: &mut Pings,
    ) -> bool {
        if id == self.my_id {
            return false;
        }
        loop {
            let index = self.index_of(&id);
            let is_mine = index == self.my_index();
            let bucket = &mut self.buckets[index];
            if evidence == Evidence::Reply {
                bucket.replied_at = now;
            }

            if let Some(node) = bucket.nodes.iter_mut().find(|node| node.id == id) {
                if evidence >= Evidence::Request || node.heard_at + 15 * MINUTE < now {
                    node.address = address;
                }
                if evidence >= Evidence::Request {
                    node.heard_at = now;
                }
                if evidence >= Evidence::Reply {
                    node.replied_at = now;
                    node.unanswered = 0;
                    node.pinged_at = 0;
                }
                return true;
            }

            if is_mine {
                self.grew_at = now;
            }

            if let Some(bad) = bucket
                .nodes
                .iter_mut()
                .find(|node| node.unanswered >= BAD_AFTER && node.pinged_at + PING_TIMEOUT < now)
            {
                *bad = Node::new(id, address, evidence, now);
                return true;
            }

            if bucket.nodes.len() < bucket.capacity {
                bucket.nodes.push(Node::new(id, address, evidence, now));
                return true;
            }

            let mut has_dubious = false;
            for node in bucket.nodes.iter_mut().filter(|node| !node.is_good(now)) {
                has_dubious = true;
                if node.pinged_at + PING_TIMEOUT < now {
                    pings.push(node.address);
                    node.unanswered += 1;
                    node.pinged_at = now;
                    break;
                }
            }
            if is_mine && !has_dubious {
                if self.split(index, pings) {
                    continue;
                }
                return false;
            }
            if evidence >= Evidence::Request || bucket.candidate.is_none() {
                bucket.candidate = Some(address);
            }
            return true;
        }
    }

    fn note_request_to(&mut self, bucket: usize, node: usize, now: u64, pings: &mut Pings) {
        let bucket = &mut self.buckets[bucket];
        let node = &mut bucket.nodes[node];
        node.unanswered += 1;
        node.pinged_at = now;
        if node.unanswered >= BAD_AFTER {
            pings.extend(bucket.candidate.take());
        }
    }

    /// Records that a request was sent to a node, if we know it.
    pub fn note_request(&mut self, id: &NodeId, now: u64, pings: &mut Pings) {
        let index = self.index_of(id);
        if let Some(node) = self.buckets[index].nodes.iter().position(|node| node.id == *id) {
            self.note_request_to(index, node, now, pings);
        }
    }

    /// Makes a misbehaving node easy to replace.
    pub fn distrust(&mut self, id: &NodeId, now: u64, pings: &mut Pings) {
        let index = self.index_of(id);
        if let Some(node) = self.buckets[index].nodes.iter().position(|node| node.id == *id) {
            self.buckets[index].nodes[node].unanswered = BAD_AFTER;
            self.note_request_to(index, node, now, pings);
        }
    }

    pub fn remove_dead(&mut self, pings: &mut Pings) {
        for bucket in &mut self.buckets {
            let before = bucket.nodes.len();
            bucket.nodes.retain(|node| node.unanswered < REMOVED_AFTER);
            if bucket.nodes.len() < before {
                pings.extend(bucket.candidate.take());
            }
        }
    }

    /// Picks a random node from a bucket, or sometimes from a neighbour. This fills empty
    /// buckets, and helps when all nodes of a bucket are broken.
    fn pick(&mut self, index: usize, random: &mut Random) -> Option<(usize, usize)> {
        let mut choice = index;
        let is_empty = |table: &Self, index: usize| table.buckets[index].nodes.is_empty();
        if index + 1 < self.buckets.len() && (is_empty(self, choice) || random.below(8) == 0) {
            choice = index + 1;
        }
        if (is_empty(self, choice) || random.below(8) == 0)
            && index > 0
            && !is_empty(self, index - 1)
        {
            choice = index - 1;
        }
        let count = self.buckets[choice].nodes.len();
        (count > 0).then(|| (choice, random.below(count)))
    }

    /// Chooses a node to ask about the neighbourhood of our own ID.
    pub fn explore_neighbourhood(
        &mut self,
        now: u64,
        random: &mut Random,
        pings: &mut Pings,
    ) -> Option<(NodeId, SocketAddress)> {
        let mut target = self.my_id;
        target[19] = u8::try_from(random.below(256)).unwrap_or(0);
        let (bucket, node) = self.pick(self.my_index(), random)?;
        let address = self.buckets[bucket].nodes[node].address;
        self.note_request_to(bucket, node, now, pings);
        Some((target, address))
    }

    /// Chooses a node to ask about a bucket that has been quiet for too long.
    pub fn explore_quiet_bucket(
        &mut self,
        now: u64,
        random: &mut Random,
        pings: &mut Pings,
    ) -> Option<(NodeId, SocketAddress)> {
        for index in 0..self.buckets.len() {
            // Ten minutes for a bucket with eight nodes, and less for larger ones.
            let limit = (10 * MINUTE / (self.buckets[index].capacity as u64 / 8)).max(30);
            if self.buckets[index].replied_at + limit >= now {
                continue;
            }
            let target = self.random_id_in(index, random);
            if let Some((bucket, node)) = self.pick(index, random) {
                let address = self.buckets[bucket].nodes[node].address;
                self.note_request_to(bucket, node, now, pings);
                return Some((target, address));
            }
        }
        None
    }

    pub fn has_room_near(&self, id: &NodeId) -> bool {
        let bucket = &self.buckets[self.index_of(id)];
        bucket.nodes.len() < bucket.capacity
    }

    /// Nodes from the bucket of `id` and from both of its neighbours.
    pub fn around(&self, id: &NodeId) -> impl Iterator<Item = &Node> {
        let index = self.index_of(id);
        let last = (index + 2).min(self.buckets.len());
        self.buckets[index.saturating_sub(1)..last].iter().flat_map(|bucket| &bucket.nodes)
    }

    /// Nodes from the bucket of our own ID.
    pub fn near_me(&self) -> impl Iterator<Item = &Node> {
        self.buckets[self.my_index()].nodes.iter()
    }

    /// Good nodes near `id`, closest first.
    pub fn closest(&self, id: &NodeId, count: usize, now: u64) -> Vec<(NodeId, SocketAddress)> {
        let mut nodes: Vec<_> = self
            .around(id)
            .filter(|node| node.is_good(now))
            .map(|node| (node.id, node.address))
            .collect();
        nodes.sort_by_cached_key(|(node, _)| distance(node, id));
        nodes.truncate(count);
        nodes
    }

    pub fn counts(&self, now: u64) -> Counts {
        let mut counts = Counts::default();
        for node in self.buckets.iter().flat_map(|bucket| &bucket.nodes) {
            if node.is_good(now) {
                counts.good += 1;
                counts.incoming += usize::from(node.heard_at > node.replied_at);
            } else {
                counts.dubious += 1;
            }
        }
        counts
    }

    /// Good nodes to save. Those near us come first, so that restoring keeps most of them.
    pub fn good_nodes(&self, limit: usize, now: u64) -> Vec<SocketAddress> {
        let mine = self.my_index();
        let others = self.buckets.iter().enumerate().filter(|(index, _)| *index != mine);
        self.near_me()
            .chain(others.flat_map(|(_, bucket)| &bucket.nodes))
            .filter(|node| node.is_good(now))
            .map(|node| node.address)
            .take(limit)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_000_000;

    fn address(n: usize) -> SocketAddress {
        let bytes = u32::try_from(n + 1).expect("small").to_be_bytes();
        SocketAddress::new(std::net::IpAddr::from([10, bytes[1], bytes[2], bytes[3]]), 6881)
    }

    fn check(table: &Table) {
        assert_eq!(table.buckets[0].first, [0; 20]);
        assert!(table.buckets.is_sorted_by(|a, b| a.first < b.first));
        for (index, bucket) in table.buckets.iter().enumerate() {
            assert!(bucket.nodes.len() <= bucket.capacity);
            assert!(bucket.nodes.iter().all(|node| table.index_of(&node.id) == index));
        }
    }

    #[test]
    fn buckets_split_around_our_id() {
        let mut random = Random::repeatable(1);
        let my_id = random.id();
        let mut table = Table::new(my_id, NOW);
        let mut pings = Vec::new();
        for n in 0..5000 {
            table.learn(random.id(), address(n), Evidence::Reply, NOW, &mut pings);
            check(&table);
        }
        assert!(table.buckets.len() > 5, "{}", table.buckets.len());
        assert!(table.counts(NOW).good > 200, "{:?}", table.counts(NOW));

        let target = random.id();
        let closest = table.closest(&target, 8, NOW);
        assert_eq!(closest.len(), 8);
        assert!(closest.is_sorted_by_key(|(id, _)| distance(id, &target)));
        assert_eq!(table.good_nodes(50, NOW).len(), 50);
    }

    #[test]
    fn a_node_with_our_own_id_is_not_kept() {
        let mut table = Table::new([7; 20], NOW);
        assert!(!table.learn([7; 20], address(1), Evidence::Reply, NOW, &mut Vec::new()));
    }

    #[test]
    fn silent_nodes_are_replaced() {
        let mut random = Random::repeatable(2);
        // Our ID is in the upper half, so the lower bucket cannot split.
        let mut table = Table::new([0xff; 20], NOW);
        let mut pings = Vec::new();
        let low = |random: &mut Random| {
            let mut id = random.id();
            id[0] &= 0x7f;
            id
        };
        for n in 0..INITIAL_CAPACITY {
            table.learn(random.id(), address(n), Evidence::Reply, NOW, &mut pings);
        }
        table.learn(random.id(), address(500), Evidence::Reply, NOW, &mut pings);
        let count = table.buckets[0].nodes.len();
        for n in count..INITIAL_CAPACITY {
            table.learn(low(&mut random), address(1000 + n), Evidence::Reply, NOW, &mut pings);
        }
        assert_eq!(table.buckets[0].nodes.len(), INITIAL_CAPACITY);

        // While all are good, a new node only becomes a candidate.
        let newcomer = low(&mut random);
        table.learn(newcomer, address(9000), Evidence::Request, NOW, &mut pings);
        assert_eq!(table.buckets[0].candidate, Some(address(9000)));

        // The candidate gets its chance when a node stops answering.
        let victim = table.buckets[0].nodes[0].id;
        pings.clear();
        for _ in 0..3 {
            table.note_request(&victim, NOW, &mut pings);
        }
        assert_eq!(pings, [address(9000)]);
        table.learn(newcomer, address(9000), Evidence::Reply, NOW + 16, &mut pings);
        assert!(table.buckets[0].nodes.iter().all(|node| node.id != victim));
        assert!(table.buckets[0].nodes.iter().any(|node| node.id == newcomer));
    }

    #[test]
    fn nodes_expire() {
        let mut table = Table::new([1; 20], NOW);
        let mut pings = Vec::new();
        table.learn([2; 20], address(1), Evidence::Reply, NOW, &mut pings);
        table.learn([3; 20], address(2), Evidence::Hearsay, NOW, &mut pings);
        assert_eq!(table.counts(NOW), Counts { good: 1, dubious: 1, incoming: 0 });
        assert_eq!(table.counts(NOW + 16 * MINUTE).good, 0);
        for _ in 0..4 {
            table.note_request(&[3; 20], NOW, &mut pings);
        }
        table.remove_dead(&mut pings);
        assert_eq!(table.counts(NOW).dubious, 0);
    }

    #[test]
    fn random_ids_stay_in_their_bucket() {
        let mut random = Random::repeatable(3);
        let mut table = Table::new(random.id(), NOW);
        for n in 0..3000 {
            table.learn(random.id(), address(n), Evidence::Reply, NOW, &mut Vec::new());
        }
        for index in 0..table.buckets.len() {
            for _ in 0..20 {
                let id = table.random_id_in(index, &mut random);
                assert_eq!(table.index_of(&id), index);
            }
        }
    }
}
