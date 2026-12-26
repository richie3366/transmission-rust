//! Magnet links (BEP 9).

use tr_base::strings::{strip, to_utf8};
use tr_base::types::{Sha1Digest, Sha256Digest};
use tr_crypto::encoding::{from_hex, sha1_from_base32, to_hex};

use crate::trackers::AnnounceList;
use crate::url::{Url, is_valid, percent_decode, percent_encode};

/// What a magnet link says about a torrent. Torrent files hold the same information.
#[derive(Clone, Debug, Default)]
pub struct Magnet {
    pub info_hash: Sha1Digest,
    /// The version 2 hash. Transmission does not use it yet.
    pub info_hash_v2: Option<Sha256Digest>,
    pub name: String,
    pub trackers: AnnounceList,
    pub webseeds: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("Error parsing URL")]
pub struct InvalidMagnet;

fn parse_hash(text: &str) -> Option<Sha1Digest> {
    from_hex(text).or_else(|| sha1_from_base32(text))
}

impl Magnet {
    /// Parses a magnet link, or an info-hash on its own.
    pub fn parse(link: &str) -> Result<Self, InvalidMagnet> {
        let link = strip(link);
        if let Some(info_hash) = parse_hash(link) {
            return Ok(Self { info_hash, name: to_hex(&info_hash), ..Self::default() });
        }

        let url = Url::parse(link).filter(|url| url.scheme == "magnet").ok_or(InvalidMagnet)?;
        let mut magnet = Self::default();
        let mut info_hash = None;
        for (key, value) in url.query_entries() {
            match key {
                "dn" => magnet.name = to_utf8(&percent_decode(value)),
                "ws" => {
                    let webseed = String::from_utf8(percent_decode(value)).unwrap_or_default();
                    if is_valid(&webseed) {
                        magnet.webseeds.push(strip(&webseed).to_owned());
                    }
                }
                "xt" => {
                    if let Some(hash) = value.strip_prefix("urn:btih:") {
                        info_hash = parse_hash(hash).or(info_hash);
                    } else if let Some(hash) = value.strip_prefix("urn:btmh:1220") {
                        // 1220 means that a 32-byte SHA-256 follows.
                        magnet.info_hash_v2 = from_hex(hash).or(magnet.info_hash_v2);
                    }
                }
                // Some links number their trackers: `tr.1`, `tr.2`, and so on.
                _ if key == "tr" || key.starts_with("tr.") => {
                    if let Ok(announce) = String::from_utf8(percent_decode(value)) {
                        magnet.trackers.add(&announce);
                    }
                }
                _ => {}
            }
        }

        magnet.info_hash = info_hash.ok_or(InvalidMagnet)?;
        if magnet.name.is_empty() {
            magnet.name = magnet.info_hash_string();
        }
        Ok(magnet)
    }

    /// The hash in hexadecimal: how users and other programs name a torrent.
    #[must_use]
    pub fn info_hash_string(&self) -> String {
        to_hex(&self.info_hash)
    }

    #[must_use]
    pub fn info_hash_v2_string(&self) -> Option<String> {
        self.info_hash_v2.map(|hash| to_hex(&hash))
    }

    /// Adds a webseed unless its URL is invalid or already listed.
    pub fn add_webseed(&mut self, url: &str) {
        if is_valid(url) && !self.webseeds.iter().any(|item| item == url) {
            self.webseeds.push(url.to_owned());
        }
    }

    /// The link that [`Self::parse`] reads.
    #[must_use]
    pub fn link(&self) -> String {
        let mut link = format!("magnet:?xt=urn:btih:{}", self.info_hash_string());
        if !self.name.is_empty() {
            link += &format!("&dn={}", percent_encode(self.name.as_bytes()));
        }
        for tracker in &self.trackers {
            link += &format!("&tr={}", percent_encode(tracker.announce.as_bytes()));
        }
        for webseed in &self.webseeds {
            link += &format!("&ws={}", percent_encode(webseed.as_bytes()));
        }
        link
    }
}
