//! Peers that other nodes announced to us.

use std::collections::HashMap;

use tr_base::net::{AddressFamily, SocketAddress};
use tr_base::types::Sha1Digest;

use crate::{MINUTE, Random};

const MAX_TORRENTS: usize = 16384;
const MAX_PEERS: usize = 2048;
const EXPIRES_AFTER: u64 = 32 * MINUTE;

struct Peer {
    address: SocketAddress,
    announced_at: u64,
}

#[derive(Default)]
pub struct Store {
    torrents: HashMap<Sha1Digest, Vec<Peer>>,
}

impl Store {
    pub fn add(&mut self, info_hash: Sha1Digest, address: SocketAddress, now: u64) {
        if self.torrents.len() >= MAX_TORRENTS && !self.torrents.contains_key(&info_hash) {
            return;
        }
        let peers = self.torrents.entry(info_hash).or_default();
        if let Some(peer) = peers.iter_mut().find(|peer| peer.address == address) {
            peer.announced_at = now;
        } else if peers.len() < MAX_PEERS {
            peers.push(Peer { address, announced_at: now });
        }
    }

    pub fn all(&self, info_hash: &Sha1Digest) -> Vec<SocketAddress> {
        self.torrents.get(info_hash).into_iter().flatten().map(|peer| peer.address).collect()
    }

    /// Up to `limit` peers, starting at a random one.
    pub fn sample(
        &self,
        info_hash: &Sha1Digest,
        family: AddressFamily,
        limit: usize,
        random: &mut Random,
    ) -> Vec<SocketAddress> {
        let mut peers = self.all(info_hash);
        peers.retain(|peer| peer.family() == family);
        let start = random.below(peers.len());
        peers.rotate_left(start);
        peers.truncate(limit);
        peers
    }

    pub fn expire(&mut self, now: u64) {
        self.torrents.retain(|_, peers| {
            peers.retain(|peer| peer.announced_at + EXPIRES_AFTER >= now);
            !peers.is_empty()
        });
    }
}
