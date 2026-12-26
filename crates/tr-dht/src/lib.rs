//! Distributed hash table, which finds peers without a tracker.
//!
//! See [BEP 5](https://www.bittorrent.org/beps/bep_0005.html) and, for IPv6,
//! [BEP 32](https://www.bittorrent.org/beps/bep_0032.html).
//!
//! This crate performs no network I/O. The owner of the UDP sockets passes messages to
//! [`Dht::receive`], calls [`Dht::poll`] at [`Dht::next_wake`], and sends what
//! [`Dht::next_datagram`] returns.
//!
//! The node itself is derived from the library by Juliusz Chroboczek. See `licenses/dht.txt`.

mod dht;
mod engine;
mod id;
mod message;
mod search;
mod state;
mod store;
mod table;

pub use dht::{Dht, Health, Options};
pub use state::{DEFAULT_BOOTSTRAP_HOSTS, State, read_bootstrap_hosts};

use tr_base::net::SocketAddress;
use tr_base::types::Sha1Digest;

const MINUTE: u64 = 60;

/// A UDP datagram to send.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Datagram {
    pub to: SocketAddress,
    pub data: Vec<u8>,
}

/// Peers of a torrent, as reported by one node.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FoundPeers {
    pub info_hash: Sha1Digest,
    pub peers: Vec<SocketAddress>,
}

/// Random numbers. Tests use a repeatable source.
struct Random(Box<dyn FnMut(usize) -> usize + Send>);

impl Random {
    fn system() -> Self {
        Self(Box::new(tr_crypto::random::below))
    }

    #[cfg(test)]
    fn repeatable(seed: u64) -> Self {
        let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
        Self(Box::new(move |limit| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            usize::try_from(state >> 33).unwrap_or(0) % limit.max(1)
        }))
    }

    /// From zero up to, but not including, `limit`. Zero if `limit` is zero.
    fn below(&mut self, limit: usize) -> usize {
        (self.0)(limit)
    }

    /// Like [`Self::below`], for seconds.
    fn up_to(&mut self, limit: u64) -> u64 {
        self.below(usize::try_from(limit).unwrap_or(usize::MAX)) as u64
    }

    fn number(&mut self) -> u16 {
        u16::try_from(self.below(0x1_0000)).unwrap_or(0)
    }

    fn id(&mut self) -> id::NodeId {
        std::array::from_fn(|_| u8::try_from(self.below(256)).unwrap_or(0))
    }
}
