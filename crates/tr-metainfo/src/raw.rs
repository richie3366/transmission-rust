//! Edits a torrent file without touching what is not edited.
//!
//! Decoding and encoding a whole torrent would sort its keys. That changes the info-hash of
//! torrents whose info dictionary is not sorted, and so makes them a different torrent.

use std::collections::BTreeMap;

use tr_variant::benc::{self, Error, Parser, Token};
use tr_variant::{Map, Variant};

/// The top level of a torrent file. Values stay encoded.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RawTorrent {
    entries: BTreeMap<Vec<u8>, Vec<u8>>,
}

impl RawTorrent {
    pub fn parse(input: &[u8]) -> Result<Self, Error> {
        let mut entries = BTreeMap::new();
        let mut parser = Parser::new(input, 511);
        let mut depth = 0;
        let mut current: Option<(&[u8], usize)> = None;

        while let Some((token, range)) = parser.next_token()? {
            match token {
                Token::ListStart if depth == 0 => return Err(Error::Token),
                Token::ListStart | Token::MapStart => depth += 1,
                Token::ListEnd | Token::MapEnd => depth -= 1,
                Token::Key(key) if depth == 1 => {
                    current = Some((key, range.end));
                    continue;
                }
                Token::Int(_) | Token::Bytes(_) if depth == 0 => return Err(Error::Token),
                _ => {}
            }
            if depth == 1
                && let Some((key, begin)) = current.take()
            {
                entries.insert(key.to_vec(), input[begin..range.end].to_vec());
            }
        }
        Ok(Self { entries })
    }

    #[must_use]
    pub fn get(&self, key: &str) -> Option<Variant> {
        benc::parse(self.entries.get(key.as_bytes())?).ok()
    }

    pub fn set(&mut self, key: &str, value: &Variant) {
        self.entries.insert(key.as_bytes().to_vec(), benc::to_bytes(value));
    }

    /// Sets a value that is bencoded already. It is written exactly as it is.
    pub fn set_encoded(&mut self, key: &str, value: &[u8]) {
        self.entries.insert(key.as_bytes().to_vec(), value.to_vec());
    }

    pub fn remove(&mut self, key: &str) {
        self.entries.remove(key.as_bytes());
    }

    pub fn set_trackers(&mut self, trackers: &crate::AnnounceList) {
        self.remove("announce");
        self.remove("announce-list");
        let mut map = Map::new();
        trackers.write_to(&mut map);
        for (key, value) in &map.into_iter().collect::<Vec<_>>() {
            self.set(key, value);
        }
    }

    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = vec![b'd'];
        for (key, value) in &self.entries {
            benc::write_string(key, &mut out);
            out.extend(value);
        }
        out.push(b'e');
        out
    }
}
