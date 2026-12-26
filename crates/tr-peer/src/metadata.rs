//! Downloads the description of a torrent that was added with a magnet link.

use std::collections::VecDeque;

use tr_base::types::Timestamp;

/// The part of a description that fits in one message.
pub const PIECE_LEN: usize = 16 * 1024;
/// Protects the memory from peers that claim a huge size.
const MAX_LEN: usize = 8 * 1024 * 1024;
/// Seconds before the same piece is requested again.
const MIN_REPEAT_INTERVAL: Timestamp = 3;

struct Missing {
    piece: usize,
    requested_at: Option<Timestamp>,
}

pub struct MetadataDownload {
    data: Vec<u8>,
    piece_count: usize,
    /// The next one to request comes first.
    missing: VecDeque<Missing>,
}

fn checked_size(size: i64) -> Option<usize> {
    usize::try_from(size).ok().filter(|size| (1..=MAX_LEN).contains(size))
}

#[must_use]
pub fn is_valid_size(size: i64) -> bool {
    checked_size(size).is_some()
}

/// Returns one piece of a complete description.
#[must_use]
pub fn piece_of(info_dict: &[u8], piece: i64) -> Option<&[u8]> {
    info_dict.chunks(PIECE_LEN).nth(usize::try_from(piece).ok()?)
}

impl MetadataDownload {
    /// Returns `None` if the size cannot be right.
    #[must_use]
    pub fn new(size: i64) -> Option<Self> {
        let size = checked_size(size)?;
        let piece_count = size.div_ceil(PIECE_LEN);
        let missing = (0..piece_count).map(|piece| Missing { piece, requested_at: None });
        Some(Self { data: vec![0; size], piece_count, missing: missing.collect() })
    }

    /// Chooses a piece to request from any peer.
    pub fn next_request(&mut self, now: Timestamp) -> Option<i64> {
        let is_recent = |missing: &Missing| {
            missing.requested_at.is_some_and(|at| at + MIN_REPEAT_INTERVAL >= now)
        };
        let mut next = self.missing.pop_front_if(|missing| !is_recent(missing))?;
        next.requested_at = Some(now);
        let piece = i64::try_from(next.piece).ok();
        self.missing.push_back(next);
        piece
    }

    /// Stores a piece. Returns whether everything is complete now.
    pub fn receive(&mut self, piece: i64, data: &[u8]) -> bool {
        let Ok(piece) = usize::try_from(piece) else {
            return false;
        };
        let Some(position) = self.missing.iter().position(|missing| missing.piece == piece) else {
            return false;
        };
        let Some(target) = self.data.chunks_mut(PIECE_LEN).nth(piece) else {
            return false;
        };
        if target.len() != data.len() {
            return false;
        }
        target.copy_from_slice(data);
        self.missing.remove(position);
        self.missing.is_empty()
    }

    /// The description. Its hash must be checked, since any peer can send anything.
    #[must_use]
    pub fn data(&self) -> &[u8] {
        &self.data
    }

    /// From zero to one.
    #[must_use]
    #[expect(clippy::cast_precision_loss, reason = "the numbers are small")]
    pub fn progress(&self) -> f64 {
        (self.piece_count - self.missing.len()) as f64 / self.piece_count as f64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pieces_are_requested_and_put_together() {
        let original: Vec<u8> = (0..=u8::MAX).cycle().take(PIECE_LEN * 2 + 100).collect();
        let size = i64::try_from(original.len()).expect("small");
        let mut download = MetadataDownload::new(size).expect("a valid size");
        let requests: Vec<_> = std::iter::from_fn(|| download.next_request(100)).collect();
        assert_eq!(requests, [0, 1, 2]);
        assert_eq!(download.next_request(103), None);
        assert_eq!(download.next_request(104), Some(0));

        let piece = |index| piece_of(&original, index).expect("a piece");
        assert!(!download.receive(1, piece(1)));
        assert!(!download.receive(1, piece(1)));
        assert!((download.progress() - 1.0 / 3.0).abs() < 1e-9);
        assert!(!download.receive(2, piece(1)), "the last piece is shorter");
        assert!(!download.receive(2, piece(2)));
        assert!(!download.receive(3, piece(0)));
        assert!(!download.receive(-1, piece(0)));
        assert!(download.receive(0, piece(0)));
        assert_eq!(download.data(), original);
        assert_eq!(download.next_request(200), None);
    }

    #[test]
    fn impossible_sizes_are_refused() {
        for size in [-1, 0, 8 * 1024 * 1024 + 1, i64::MAX] {
            assert!(MetadataDownload::new(size).is_none(), "{size}");
        }
        assert_eq!(piece_of(b"abc", 0), Some(&b"abc"[..]));
        assert_eq!(piece_of(b"abc", 1), None);
        assert_eq!(piece_of(b"abc", -1), None);
    }
}
