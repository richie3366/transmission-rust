//! Remembers which peer told us about another one, so that it can introduce us (BEP 55).

use std::collections::HashMap;

use tr_base::net::SocketAddress;
use tr_base::types::Timestamp;

const MAX_ENTRIES: usize = 256;
const MAX_AGE: Timestamp = 300;

#[derive(Debug, Default)]
pub struct Introducers {
    /// By the address of the introduced peer.
    entries: HashMap<SocketAddress, (SocketAddress, Timestamp)>,
}

impl Introducers {
    pub fn record(&mut self, target: SocketAddress, introducer: SocketAddress, now: Timestamp) {
        if self.entries.len() >= MAX_ENTRIES && !self.entries.contains_key(&target) {
            let oldest = self.entries.iter().min_by_key(|(_, (_, at))| *at);
            if let Some(oldest) = oldest.map(|(target, _)| *target) {
                self.entries.remove(&oldest);
            }
        }
        self.entries.insert(target, (introducer, now));
    }

    #[must_use]
    pub fn find(&self, target: SocketAddress, now: Timestamp) -> Option<SocketAddress> {
        let (introducer, at) = self.entries.get(&target)?;
        (at + MAX_AGE >= now).then_some(*introducer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn address(port: usize) -> SocketAddress {
        let port = u16::try_from(port).expect("small");
        SocketAddress::new(std::net::IpAddr::from([10, 0, 0, 1]), port)
    }

    #[test]
    fn the_oldest_entry_is_replaced() {
        let mut introducers = Introducers::default();
        for index in 0..=MAX_ENTRIES {
            let now = Timestamp::try_from(index).expect("small");
            introducers.record(address(index + 1), address(9999), now);
        }
        assert_eq!(introducers.entries.len(), MAX_ENTRIES);
        assert_eq!(introducers.find(address(1), 256), None);
        assert_eq!(introducers.find(address(2), 256), Some(address(9999)));
        assert_eq!(introducers.find(address(2), 302), None);
    }
}
