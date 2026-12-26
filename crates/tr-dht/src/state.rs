//! What is kept between two runs.

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use tr_base::net::{AddressFamily, SocketAddress};
use tr_fs::file;
use tr_variant::{Map, Variant, benc};

use crate::id::NodeId;

const STATE_FILE: &str = "dht.dat";
const BOOTSTRAP_FILE: &str = "dht.bootstrap";
const ID_LIFETIME_SECS: i64 = 30 * 24 * 60 * 60;

/// Well-known nodes, for the first start.
pub const DEFAULT_BOOTSTRAP_HOSTS: [(&str, u16); 3] = [
    ("dht.transmissionbt.com", 6881),
    ("router.bittorrent.com", 6881),
    ("dht.libtorrent.org", 25401),
];

/// Our ID and the good nodes we know.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct State {
    pub id: NodeId,
    /// When the ID was created, in seconds since 1970. It is replaced after 30 days.
    pub id_timestamp: i64,
    pub nodes: Vec<SocketAddress>,
}

impl State {
    /// A new node with a random ID.
    #[must_use]
    pub fn new() -> Self {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
        Self {
            id: tr_crypto::random::bytes(),
            id_timestamp: i64::try_from(now).unwrap_or(0),
            nodes: Vec::new(),
        }
    }

    /// Reads the state from a config folder. Whatever is missing or damaged starts afresh.
    #[must_use]
    pub fn load(config_dir: &Path) -> Self {
        let mut state = Self::new();
        let Ok(contents) = std::fs::read(config_dir.join(STATE_FILE)) else {
            return state;
        };
        let saved = benc::parse(&contents);
        let Some(saved) = saved.as_ref().ok().and_then(Variant::as_map) else {
            return state;
        };
        let bytes = |key| saved.get(key).and_then(Variant::as_bytes);
        let timestamp = saved.get("id_timestamp").and_then(Variant::as_i64);
        if let Some(timestamp) = timestamp
            && timestamp.saturating_add(ID_LIFETIME_SECS) > state.id_timestamp
            && let Some(id) = bytes("id").and_then(|id| id.try_into().ok())
        {
            state.id = id;
            state.id_timestamp = timestamp;
        }
        for (key, family) in [("nodes", AddressFamily::V4), ("nodes6", AddressFamily::V6)] {
            let chunks = bytes(key).unwrap_or_default().chunks_exact(family.compact_len());
            if chunks.remainder().is_empty() {
                state.nodes.extend(chunks.filter_map(SocketAddress::from_compact));
            }
        }
        state
    }

    /// Writes the state to a config folder.
    pub fn save(&self, config_dir: &Path) -> std::io::Result<()> {
        let mut map = Map::new();
        map.insert("id", &self.id[..]);
        map.insert("id_timestamp", Variant::Int(self.id_timestamp));
        for (key, family) in [("nodes", AddressFamily::V4), ("nodes6", AddressFamily::V6)] {
            let mut compact = Vec::new();
            for node in self.nodes.iter().filter(|node| node.family() == family) {
                node.write_compact(&mut compact);
            }
            if !compact.is_empty() {
                map.insert(key, &compact[..]);
            }
        }
        file::save(&config_dir.join(STATE_FILE), &benc::to_bytes(&map.into()))
    }
}

impl Default for State {
    fn default() -> Self {
        Self::new()
    }
}

/// Reads extra hosts from `dht.bootstrap`. Each line has a host name or address, and a port.
#[must_use]
pub fn read_bootstrap_hosts(config_dir: &Path) -> Vec<(String, u16)> {
    let path = config_dir.join(BOOTSTRAP_FILE);
    let Ok(contents) = std::fs::read(&path) else {
        return Vec::new();
    };
    let contents = String::from_utf8_lossy(&contents);
    let parse = |line: &str| {
        let mut words = line.split_whitespace();
        Some((words.next()?.to_owned(), words.next()?.parse().ok()?))
    };
    let mut hosts = Vec::new();
    for line in contents.lines() {
        match parse(line) {
            Some(host) => hosts.push(host),
            None => log::warn!("Couldn't parse '{}' line: '{line}'", path.display()),
        }
    }
    hosts
}
