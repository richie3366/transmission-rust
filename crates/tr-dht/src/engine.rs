//! One node of the DHT: answers others, keeps its table fresh and runs searches.

use std::collections::VecDeque;

use tr_base::net::{AddressExt, AddressFamily, SocketAddress};
use tr_base::types::Sha1Digest;
use tr_crypto::hash::sha1;

use crate::id::{NodeId, distance};
use crate::message::{self, Body, Query, Reply, Want};
use crate::search::{RETRANSMIT_AFTER, Request, RequestKind, Search};
use crate::store::Store;
use crate::table::{Counts, Evidence, Pings, Table};
use crate::{Datagram, FoundPeers, MINUTE, Random};

const MAX_SEARCHES: usize = 1024;
const MAX_BANNED: usize = 10;
const TOKEN_LEN: usize = 8;
const CLOSEST_NODES: usize = 8;
/// Keeps an answer below 1024 bytes.
const MAX_PEERS_PER_ANSWER: usize = 50;

/// Requests we answer: bursts of this many, and this many a second after that.
const MAX_REQUESTS: u64 = 400;
const REQUESTS_PER_SECOND: u64 = 100;

const PROTOCOL_ERROR: i64 = 203;

/// Our transaction IDs have two letters for the kind and two bytes for the search.
const TAG_PING: [u8; 2] = *b"pn";
const TAG_FIND_NODE: [u8; 2] = *b"fn";
const TAG_GET_PEERS: [u8; 2] = *b"gp";
const TAG_ANNOUNCE: [u8; 2] = *b"ap";

fn transaction(tag: [u8; 2], number: u16) -> [u8; 4] {
    let [high, low] = number.to_be_bytes();
    [tag[0], tag[1], high, low]
}

/// Addresses that cannot belong to a node.
fn is_unusable(address: &SocketAddress) -> bool {
    let ip = &address.address;
    address.port == 0
        || ip.is_ipv4_current_network()
        || ip.is_ipv4_loopback()
        || matches!(ip, std::net::IpAddr::V4(v4) if v4.octets()[0] >= 224)
        || ip.is_ipv6_multicast()
        || ip.is_ipv6_link_local()
        || ip.is_ipv6_unspecified()
        || ip.is_ipv6_loopback()
        || ip.is_ipv6_ipv4_mapped()
}

pub struct Engine {
    my_id: NodeId,
    random: Random,
    /// For IPv4 and IPv6. `None` if there is no socket for that family.
    tables: [Option<Table>; 2],
    searches: Vec<Search>,
    next_search: u16,
    store: Store,
    /// Nodes that sent broken messages, oldest first.
    banned: VecDeque<SocketAddress>,
    secret: [u8; 8],
    old_secret: [u8; 8],
    requests_left: u64,
    requests_counted_at: u64,

    rotate_secrets_at: u64,
    expire_at: u64,
    maintain_at: u64,
    /// `None` while no search is running.
    search_at: Option<u64>,

    pub datagrams: VecDeque<Datagram>,
    pub found: VecDeque<FoundPeers>,
}

impl Engine {
    pub fn new(my_id: NodeId, has_v4: bool, has_v6: bool, mut random: Random, now: u64) -> Self {
        let secret = random.id();
        let mut engine = Self {
            my_id,
            tables: [has_v4, has_v6].map(|enabled| enabled.then(|| Table::new(my_id, now))),
            searches: Vec::new(),
            next_search: random.number(),
            store: Store::default(),
            banned: VecDeque::new(),
            secret: std::array::from_fn(|index| secret[index]),
            old_secret: std::array::from_fn(|index| secret[index + 8]),
            requests_left: MAX_REQUESTS,
            requests_counted_at: now,
            rotate_secrets_at: 0,
            expire_at: 0,
            maintain_at: now + random.up_to(3),
            search_at: None,
            datagrams: VecDeque::new(),
            found: VecDeque::new(),
            random,
        };
        engine.schedule_secrets(now);
        engine.schedule_expiry(now);
        engine
    }

    pub fn my_id(&self) -> NodeId {
        self.my_id
    }

    pub fn random(&mut self) -> &mut Random {
        &mut self.random
    }

    pub fn table(&self, family: AddressFamily) -> Option<&Table> {
        self.tables[family as usize].as_ref()
    }

    pub fn counts(&self, family: AddressFamily, now: u64) -> Counts {
        self.table(family).map_or_else(Counts::default, |table| table.counts(now))
    }

    /// When [`Self::tick`] has something to do.
    pub fn next_tick(&self) -> u64 {
        self.search_at.map_or(self.maintain_at, |at| at.min(self.maintain_at))
    }

    // --- Sending

    fn send(&mut self, to: SocketAddress, data: Vec<u8>) {
        if self.table(to.family()).is_some() && !self.banned.contains(&to) {
            self.datagrams.push_back(Datagram { to, data });
        }
    }

    pub fn ping(&mut self, to: SocketAddress) {
        let data =
            message::encode_query(&self.my_id, &Query::Ping, None, &transaction(TAG_PING, 0));
        self.send(to, data);
    }

    fn send_pings(&mut self, pings: Pings) {
        for to in pings {
            self.ping(to);
        }
    }

    fn send_find_node(&mut self, target: NodeId, to: SocketAddress, want: Option<Want>) {
        let query = Query::FindNode { target };
        let transaction = transaction(TAG_FIND_NODE, 0);
        let data = message::encode_query(&self.my_id, &query, want, &transaction);
        self.send(to, data);
    }

    fn send_search_requests(&mut self, requests: impl IntoIterator<Item = Request>, now: u64) {
        for request in requests {
            let info_hash = Some(request.info_hash);
            let (query, tag) = match request.kind {
                RequestKind::GetPeers => (Query::GetPeers { info_hash }, TAG_GET_PEERS),
                RequestKind::Announce { port, token } => {
                    (Query::AnnouncePeer { info_hash, port: Some(port), token }, TAG_ANNOUNCE)
                }
            };
            let transaction = transaction(tag, request.search);
            let data = message::encode_query(&self.my_id, &query, None, &transaction);
            self.send(request.to, data);
            let mut pings = Vec::new();
            if let Some(table) = &mut self.tables[request.to.family() as usize] {
                table.note_request(&request.node, now, &mut pings);
            }
            self.send_pings(pings);
        }
    }

    // --- Learning about nodes

    fn learn(&mut self, id: NodeId, address: SocketAddress, evidence: Evidence, now: u64) {
        let Some(table) = &mut self.tables[address.family() as usize] else {
            return;
        };
        if is_unusable(&address) || self.banned.contains(&address) {
            return;
        }
        let mut pings = Vec::new();
        let is_useful = table.learn(id, address, evidence, now, &mut pings);
        self.send_pings(pings);

        if is_useful && evidence == Evidence::Reply {
            // This node is alive, so running searches can use it.
            let requests: Vec<_> = self
                .searches
                .iter_mut()
                .filter(|search| search.family == address.family() && search.has_room())
                .filter_map(|search| {
                    let index = search.insert(id, address)?;
                    search.ask(index, now)
                })
                .collect();
            self.send_search_requests(requests, now);
        }
    }

    /// Ignores a node that sends broken messages.
    fn ban(&mut self, id: &NodeId, address: SocketAddress, now: u64) {
        let mut pings = Vec::new();
        if let Some(table) = &mut self.tables[address.family() as usize] {
            table.distrust(id, now, &mut pings);
        }
        self.send_pings(pings);
        for search in &mut self.searches {
            search.remove(id);
        }
        if self.banned.len() >= MAX_BANNED {
            self.banned.pop_front();
        }
        self.banned.push_back(address);
    }

    // --- Receiving

    pub fn receive(&mut self, data: &[u8], from: SocketAddress, now: u64) {
        if is_unusable(&from) || self.banned.contains(&from) || self.table(from.family()).is_none()
        {
            return;
        }
        let Some(message) = message::parse(data) else {
            return;
        };
        if message.sender == self.my_id {
            return;
        }
        match message.body {
            Body::Reply(reply) => {
                self.receive_reply(message.sender, &message.transaction, reply, from, now);
            }
            Body::Query { query, want } => {
                if self.may_answer(now) {
                    self.learn(message.sender, from, Evidence::Request, now);
                    let answer = self.answer(&query, want, &message.transaction, from, now);
                    self.send(from, answer);
                }
            }
        }
    }

    fn may_answer(&mut self, now: u64) -> bool {
        if self.requests_left == 0 {
            let elapsed = now.saturating_sub(self.requests_counted_at);
            self.requests_left = MAX_REQUESTS.min(REQUESTS_PER_SECOND.saturating_mul(elapsed));
            self.requests_counted_at = now;
        }
        let allowed = self.requests_left > 0;
        self.requests_left = self.requests_left.saturating_sub(1);
        allowed
    }

    fn receive_reply(
        &mut self,
        sender: NodeId,
        transaction: &[u8],
        reply: Option<Reply>,
        from: SocketAddress,
        now: u64,
    ) {
        let Some(&[tag0, tag1, high, low]) =
            transaction.first_chunk().filter(|_| transaction.len() == 4)
        else {
            // This node truncates transaction IDs, so searches that use it would never end.
            self.ban(&sender, from, now);
            return;
        };
        let number = u16::from_be_bytes([high, low]);
        let find = |search: &&mut Search| search.number == number && search.family == from.family();
        match [tag0, tag1] {
            TAG_PING => self.learn(sender, from, Evidence::Reply, now),
            TAG_FIND_NODE => match reply {
                Some(reply) => {
                    self.learn(sender, from, Evidence::Reply, now);
                    self.learn_nodes(&reply.nodes, now);
                }
                None => self.ban(&sender, from, now),
            },
            TAG_GET_PEERS => {
                let Some(reply) = reply else {
                    self.ban(&sender, from, now);
                    return;
                };
                if !self.searches.iter_mut().any(|search| find(&search)) {
                    self.learn(sender, from, Evidence::Request, now);
                    return;
                }
                self.learn(sender, from, Evidence::Reply, now);
                self.learn_nodes(&reply.nodes, now);
                let my_id = self.my_id;
                if let Some(search) = self.searches.iter_mut().find(find) {
                    for (id, address) in reply.nodes {
                        if id != my_id && !is_unusable(&address) {
                            search.insert(id, address);
                        }
                    }
                    search.receive_reply(sender, from, &reply.token, now);
                    let request = search.ask_next(now);
                    if !reply.values.is_empty() {
                        let info_hash = search.info_hash;
                        self.found.push_back(FoundPeers { info_hash, peers: reply.values });
                    }
                    self.send_search_requests(request, now);
                }
            }
            TAG_ANNOUNCE => {
                if !self.searches.iter_mut().any(|search| find(&search)) {
                    self.learn(sender, from, Evidence::Request, now);
                    return;
                }
                self.learn(sender, from, Evidence::Reply, now);
                if let Some(search) = self.searches.iter_mut().find(find) {
                    search.receive_acknowledgement(&sender, now);
                    let request = search.ask_next(now);
                    self.send_search_requests(request, now);
                }
            }
            _ => {}
        }
    }

    fn learn_nodes(&mut self, nodes: &[(NodeId, SocketAddress)], now: u64) {
        for &(id, address) in nodes {
            self.learn(id, address, Evidence::Hearsay, now);
        }
    }

    fn answer(
        &mut self,
        query: &Query,
        want: Option<Want>,
        transaction: &[u8],
        from: SocketAddress,
        now: u64,
    ) -> Vec<u8> {
        let error = |text| message::encode_error(PROTOCOL_ERROR, text, transaction);
        let reply = match query {
            Query::Ping => Reply::default(),
            Query::FindNode { target } => Reply {
                nodes: self.closest_nodes(target, want, from.family(), now),
                ..Reply::default()
            },
            Query::GetPeers { info_hash: None } => {
                return error("Get_peers with no info_hash");
            }
            Query::GetPeers { info_hash: Some(info_hash) } => Reply {
                nodes: self.closest_nodes(info_hash, want, from.family(), now),
                token: token(&self.secret, &from).to_vec(),
                values: self.store.sample(
                    info_hash,
                    from.family(),
                    MAX_PEERS_PER_ANSWER,
                    &mut self.random,
                ),
            },
            Query::AnnouncePeer { info_hash, port, token: theirs } => {
                let Some(info_hash) = info_hash else {
                    return error("Announce_peer with no info_hash");
                };
                if [&self.secret, &self.old_secret]
                    .iter()
                    .all(|secret| token(secret, &from)[..] != theirs[..])
                {
                    return error("Announce_peer with wrong token");
                }
                let port = port.unwrap_or(from.port);
                if port == 0 {
                    return error("Announce_peer with forbidden port number");
                }
                self.store.add(*info_hash, SocketAddress::new(from.address, port), now);
                Reply::default()
            }
        };
        message::encode_reply(&self.my_id, &reply, transaction)
    }

    fn closest_nodes(
        &self,
        target: &NodeId,
        want: Option<Want>,
        family: AddressFamily,
        now: u64,
    ) -> Vec<(NodeId, SocketAddress)> {
        let want = want
            .unwrap_or(Want { v4: family == AddressFamily::V4, v6: family == AddressFamily::V6 });
        let families = [(want.v4, AddressFamily::V4), (want.v6, AddressFamily::V6)];
        families
            .into_iter()
            .filter(|(wanted, _)| *wanted)
            .filter_map(|(_, family)| self.table(family))
            .flat_map(|table| table.closest(target, CLOSEST_NODES, now))
            .collect()
    }

    // --- Searching

    /// Looks for peers of a torrent, and announces us if there is a port.
    ///
    /// Returns false if the family is not available or too many searches are running.
    pub fn search(
        &mut self,
        info_hash: Sha1Digest,
        port: Option<u16>,
        family: AddressFamily,
        now: u64,
    ) -> bool {
        let Some(table) = &self.tables[family as usize] else {
            return false;
        };
        let known = self.store.all(&info_hash);
        if !known.is_empty() {
            self.found.push_back(FoundPeers { info_hash, peers: known });
        }

        let same = |search: &Search| search.family == family && search.info_hash == info_hash;
        let index = self.searches.iter().position(same).or_else(|| {
            let number = self.next_search;
            let search = Search::new(number, family, info_hash);
            let index = if self.searches.len() < MAX_SEARCHES {
                self.searches.push(search);
                self.searches.len() - 1
            } else {
                let finished = self.searches.iter().enumerate().filter(|(_, old)| old.is_done);
                let (oldest, _) = finished.min_by_key(|(_, old)| old.stepped_at)?;
                self.searches[oldest] = search;
                oldest
            };
            self.next_search = number.wrapping_add(1);
            Some(index)
        });
        let Some(index) = index else {
            return false;
        };

        let search = &mut self.searches[index];
        search.restart(port, now);
        let mut nodes: Vec<_> = table
            .around(&info_hash)
            .chain(table.near_me())
            .map(|node| (node.id, node.address))
            .collect();
        nodes.sort_by_cached_key(|(id, _)| distance(id, &info_hash));
        nodes.dedup();
        for (id, address) in nodes {
            search.insert(id, address);
        }
        let requests = search.step(now);
        self.send_search_requests(requests, now);
        self.search_at = Some(now);
        true
    }

    // --- Timers

    fn schedule_secrets(&mut self, now: u64) {
        self.rotate_secrets_at = now + 15 * MINUTE + self.random.up_to(30 * MINUTE);
    }

    fn schedule_expiry(&mut self, now: u64) {
        self.expire_at = now + 2 * MINUTE + self.random.up_to(4 * MINUTE);
    }

    pub fn tick(&mut self, now: u64) {
        if now >= self.rotate_secrets_at {
            self.old_secret = self.secret;
            let new = self.random.id();
            self.secret = std::array::from_fn(|index| new[index]);
            self.schedule_secrets(now);
        }

        if now >= self.expire_at {
            let mut pings = Vec::new();
            for table in self.tables.iter_mut().flatten() {
                table.remove_dead(&mut pings);
            }
            self.send_pings(pings);
            self.store.expire(now);
            self.searches.retain(|search| !search.is_expired(now));
            self.schedule_expiry(now);
        }

        if self.search_at.is_some_and(|at| now >= at) {
            let requests: Vec<_> = self
                .searches
                .iter_mut()
                .filter(|search| !search.is_done && search.stepped_at + RETRANSMIT_AFTER / 2 < now)
                .flat_map(|search| search.step(now))
                .collect();
            self.send_search_requests(requests, now);
            let random = &mut self.random;
            self.search_at = self
                .searches
                .iter()
                .filter(|search| !search.is_done)
                .map(|search| search.stepped_at + RETRANSMIT_AFTER + random.up_to(RETRANSMIT_AFTER))
                .min();
        }

        if now >= self.maintain_at {
            self.maintain_at = if self.maintain(now) {
                now + 5 + self.random.up_to(10)
            } else {
                now + MINUTE + self.random.up_to(2 * MINUTE)
            };
        }
    }

    /// Asks for more nodes. Returns whether there is more to do soon.
    fn maintain(&mut self, now: u64) -> bool {
        const FAMILIES: [AddressFamily; 2] = [AddressFamily::V4, AddressFamily::V6];
        // A node that knows both families can help to connect both networks.
        const BOTH: Want = Want { v4: true, v6: true };
        let has_both = self.tables.iter().all(Option::is_some);
        let mut is_busy = false;
        let mut pings = Vec::new();

        for (index, family) in FAMILIES.into_iter().enumerate() {
            let Some(table) = &mut self.tables[family as usize] else {
                continue;
            };
            if let Some((target, to)) =
                table.explore_quiet_bucket(now, &mut self.random, &mut pings)
            {
                let other = self.tables[FAMILIES[1 - index] as usize].as_ref();
                let other_has_room = other.is_some_and(|table| table.has_room_near(&target));
                let ask_both = has_both && (other_has_room || self.random.below(37) == 0);
                self.send_find_node(target, to, ask_both.then_some(BOTH));
                is_busy = true;
            }
        }

        if !is_busy {
            for family in FAMILIES {
                let Some(table) = &mut self.tables[family as usize] else {
                    continue;
                };
                if table.grew_at() + 150 >= now {
                    is_busy = true;
                    if let Some((target, to)) =
                        table.explore_neighbourhood(now, &mut self.random, &mut pings)
                    {
                        self.send_find_node(target, to, has_both.then_some(BOTH));
                    }
                }
            }
        }
        self.send_pings(pings);
        is_busy
    }
}

fn token(secret: &[u8; 8], owner: &SocketAddress) -> [u8; TOKEN_LEN] {
    let digest = sha1(&[secret, &owner.address.compact(), &owner.port.to_be_bytes()]);
    std::array::from_fn(|index| digest[index])
}
