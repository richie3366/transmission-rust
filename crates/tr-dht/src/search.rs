//! A search walks towards the nodes whose IDs are closest to an info-hash.

use tr_base::net::{AddressFamily, SocketAddress};
use tr_base::types::Sha1Digest;

use crate::MINUTE;
use crate::id::{NodeId, distance};

/// Eight nodes are needed. The others replace those that do not answer.
const MAX_NODES: usize = 14;
const NEEDED_NODES: usize = 8;
const MAX_IN_FLIGHT: usize = 4;
const MAX_ATTEMPTS: u32 = 3;
/// Seconds before a request is repeated.
pub const RETRANSMIT_AFTER: u64 = 10;
const EXPIRES_AFTER: u64 = 62 * MINUTE;

/// Times are in seconds. Zero means never.
#[derive(Clone, Debug)]
struct SearchNode {
    id: NodeId,
    address: SocketAddress,
    requested_at: u64,
    replied_at: u64,
    /// Requests since the last reply.
    unanswered: u32,
    token: Vec<u8>,
    has_replied: bool,
    has_acknowledged: bool,
}

impl SearchNode {
    fn needs_request(&self, now: u64) -> bool {
        self.unanswered < MAX_ATTEMPTS
            && !self.has_replied
            && self.requested_at + RETRANSMIT_AFTER < now
    }
}

/// A request to send for a search.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request {
    pub to: SocketAddress,
    pub node: NodeId,
    pub search: u16,
    pub info_hash: Sha1Digest,
    pub kind: RequestKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RequestKind {
    GetPeers,
    Announce { port: u16, token: Vec<u8> },
}

pub struct Search {
    /// Links replies to this search.
    pub number: u16,
    pub family: AddressFamily,
    pub info_hash: Sha1Digest,
    /// The port to announce. `None` only looks for peers.
    port: Option<u16>,
    pub stepped_at: u64,
    pub is_done: bool,
    /// Closest first.
    nodes: Vec<SearchNode>,
}

impl Search {
    pub fn new(number: u16, family: AddressFamily, info_hash: Sha1Digest) -> Self {
        Self {
            number,
            family,
            info_hash,
            port: None,
            stepped_at: 0,
            is_done: false,
            nodes: Vec::new(),
        }
    }

    /// Starts again, with the nodes that answered recently.
    pub fn restart(&mut self, port: Option<u16>, now: u64) {
        self.port = port;
        self.is_done = false;
        self.nodes
            .retain(|node| node.unanswered < MAX_ATTEMPTS && node.replied_at + 120 * MINUTE >= now);
        for node in &mut self.nodes {
            node.unanswered = 0;
            node.token.clear();
            node.has_replied = false;
            node.has_acknowledged = false;
        }
    }

    pub fn is_expired(&self, now: u64) -> bool {
        self.stepped_at + EXPIRES_AFTER < now
    }

    pub fn has_room(&self) -> bool {
        self.nodes.len() < MAX_NODES
    }

    /// Adds a node, or updates its address. Returns its position unless it is too far away.
    pub fn insert(&mut self, id: NodeId, address: SocketAddress) -> Option<usize> {
        if address.family() != self.family {
            return None;
        }
        let key = distance(&id, &self.info_hash);
        match self.nodes.binary_search_by_key(&key, |node| distance(&node.id, &self.info_hash)) {
            Ok(index) => {
                self.nodes[index].address = address;
                Some(index)
            }
            Err(MAX_NODES) => None,
            Err(index) => {
                self.nodes.truncate(MAX_NODES - 1);
                self.nodes.insert(
                    index,
                    SearchNode {
                        id,
                        address,
                        requested_at: 0,
                        replied_at: 0,
                        unanswered: 0,
                        token: Vec::new(),
                        has_replied: false,
                        has_acknowledged: false,
                    },
                );
                Some(index)
            }
        }
    }

    pub fn remove(&mut self, id: &NodeId) {
        self.nodes.retain(|node| node.id != *id);
    }

    /// Records the answer to a [`RequestKind::GetPeers`].
    pub fn receive_reply(&mut self, id: NodeId, address: SocketAddress, token: &[u8], now: u64) {
        if let Some(index) = self.insert(id, address) {
            let node = &mut self.nodes[index];
            node.has_replied = true;
            node.replied_at = now;
            node.requested_at = 0;
            node.unanswered = 0;
            if !token.is_empty() {
                node.token = token.to_vec();
            }
        }
    }

    /// Records the answer to a [`RequestKind::Announce`].
    pub fn receive_acknowledgement(&mut self, id: &NodeId, now: u64) {
        if let Some(node) = self.nodes.iter_mut().find(|node| node.id == *id) {
            node.has_acknowledged = true;
            node.replied_at = now;
            node.requested_at = 0;
            node.unanswered = 0;
        }
    }

    fn request(&mut self, index: usize, kind: RequestKind, now: u64) -> Request {
        let node = &mut self.nodes[index];
        node.unanswered += 1;
        node.requested_at = now;
        Request {
            to: node.address,
            node: node.id,
            search: self.number,
            info_hash: self.info_hash,
            kind,
        }
    }

    /// Asks a certain node, unless it was asked already.
    pub fn ask(&mut self, index: usize, now: u64) -> Option<Request> {
        self.nodes[index]
            .needs_request(now)
            .then(|| self.request(index, RequestKind::GetPeers, now))
    }

    /// Asks one more node, after another one has answered.
    pub fn ask_next(&mut self, now: u64) -> Option<Request> {
        let index = self.nodes.iter().position(|node| node.needs_request(now))?;
        self.ask(index, now)
    }

    /// Moves the search forward.
    pub fn step(&mut self, now: u64) -> Vec<Request> {
        let mut requests = Vec::new();
        let closest: Vec<usize> = (0..self.nodes.len())
            .filter(|&index| self.nodes[index].unanswered < MAX_ATTEMPTS)
            .take(NEEDED_NODES)
            .collect();
        if closest.iter().all(|&index| self.nodes[index].has_replied) {
            if let Some(port) = self.port {
                for index in closest {
                    let node = &self.nodes[index];
                    // A node without a token does not want announcements.
                    if !node.has_acknowledged && !node.token.is_empty() {
                        let token = node.token.clone();
                        requests.push(self.request(
                            index,
                            RequestKind::Announce { port, token },
                            now,
                        ));
                    }
                }
            }
            self.is_done = requests.is_empty();
        } else {
            if self.stepped_at + RETRANSMIT_AFTER >= now {
                return requests;
            }
            for index in 0..self.nodes.len() {
                requests.extend(self.ask(index, now));
                if requests.len() >= MAX_IN_FLIGHT {
                    break;
                }
            }
        }
        self.stepped_at = now;
        requests
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_000_000;
    const HASH: Sha1Digest = [0; 20];

    fn address(n: u8) -> SocketAddress {
        SocketAddress::new(std::net::IpAddr::from([10, 0, 0, n]), 1)
    }

    fn search(nodes: u8) -> Search {
        let mut search = Search::new(1, AddressFamily::V4, HASH);
        search.restart(Some(51413), NOW);
        for n in 1..=nodes {
            search.insert([n; 20], address(n));
        }
        search
    }

    fn asked(requests: &[Request]) -> Vec<u8> {
        requests.iter().map(|request| request.node[0]).collect()
    }

    #[test]
    fn keeps_the_closest_nodes_in_order() {
        let mut search = search(0);
        for n in (1..=20).rev() {
            search.insert([n; 20], address(n));
        }
        assert!(search.insert([30; 20], address(30)).is_none());
        let ids: Vec<u8> = search.nodes.iter().map(|node| node.id[0]).collect();
        assert_eq!(ids, (1..=14).collect::<Vec<u8>>());
    }

    #[test]
    fn asks_then_announces_then_ends() {
        let mut search = search(10);
        assert_eq!(asked(&search.step(NOW)), [1, 2, 3, 4]);
        assert_eq!(search.step(NOW + 5), []);
        for n in 1..=8 {
            search.receive_reply([n; 20], address(n), b"token", NOW + 6);
        }
        let requests = search.step(NOW + 6);
        assert_eq!(asked(&requests), [1, 2, 3, 4, 5, 6, 7, 8]);
        let token = b"token".to_vec();
        assert_eq!(requests[0].kind, RequestKind::Announce { port: 51413, token });
        for n in 1..=8 {
            search.receive_acknowledgement(&[n; 20], NOW + 7);
        }
        assert_eq!(search.step(NOW + 7), []);
        assert!(search.is_done);
    }

    #[test]
    fn silent_nodes_are_skipped() {
        let mut search = search(9);
        let mut now = NOW;
        for _ in 0..12 {
            for request in search.step(now) {
                if request.node[0] != 1 {
                    search.receive_reply(request.node, request.to, b"", now);
                }
            }
            now += 11;
        }
        assert!(search.is_done);
        assert_eq!(search.nodes[0].unanswered, MAX_ATTEMPTS);
    }
}
