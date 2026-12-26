//! Tracks which blocks of a torrent we have.

use std::cell::Cell;
use std::ops::Range;

use tr_base::bitfield::Bitfield;
use tr_base::block_info::{BLOCK_SIZE, BlockInfo};
use tr_base::types::{BlockIndex, ByteSpan, Completeness, PieceIndex};

/// A torrent without a description has no blocks at all.
#[derive(Clone, Debug)]
pub struct Completion {
    info: BlockInfo,
    blocks: Bitfield,
    /// The number of bytes that we have.
    size_now: u64,
    /// Computed when needed, because it takes a look at every piece.
    size_when_done: Cell<Option<u64>>,
    size_valid: Cell<Option<u64>>,
}

#[expect(clippy::cast_precision_loss, reason = "the result is only shown")]
fn fraction(part: u64, whole: u64) -> f64 {
    if whole == 0 { 0.0 } else { (part as f64 / whole as f64).clamp(0.0, 1.0) }
}

impl Completion {
    #[must_use]
    pub fn new(info: BlockInfo) -> Self {
        let mut blocks = Bitfield::new(info.block_count() as usize);
        blocks.set_has_none();
        Self {
            info,
            blocks,
            size_now: 0,
            size_when_done: Cell::new(None),
            size_valid: Cell::new(None),
        }
    }

    fn forget_sizes(&mut self) {
        self.size_when_done.set(None);
        self.size_valid.set(None);
    }

    #[must_use]
    pub fn blocks(&self) -> &Bitfield {
        &self.blocks
    }

    fn has_description(&self) -> bool {
        !self.blocks.is_empty()
    }

    #[must_use]
    pub fn has_all(&self) -> bool {
        self.has_description() && self.blocks.has_all()
    }

    #[must_use]
    pub fn has_none(&self) -> bool {
        !self.has_description() || self.blocks.has_none()
    }

    #[must_use]
    pub fn has_block(&self, block: BlockIndex) -> bool {
        self.blocks.test(block as usize)
    }

    #[must_use]
    pub fn has_blocks(&self, blocks: Range<BlockIndex>) -> bool {
        let blocks = blocks.start as usize..blocks.end as usize;
        self.blocks.count_range(blocks.clone()) == blocks.len()
    }

    #[must_use]
    pub fn has_piece(&self, piece: PieceIndex) -> bool {
        self.has_description() && self.has_blocks(self.info.block_span_for_piece(piece))
    }

    /// The pieces that we have.
    #[must_use]
    pub fn pieces(&self) -> Bitfield {
        let mut pieces = Bitfield::new(self.info.piece_count() as usize);
        if self.has_all() {
            pieces.set_has_all();
        } else if self.has_none() {
            pieces.set_has_none();
        } else {
            let has: Vec<_> =
                (0..self.info.piece_count()).map(|piece| self.has_piece(piece)).collect();
            pieces.set_from_bools(&has);
        }
        pieces
    }

    /// The number of bytes that we have, whether they were checked or not.
    #[must_use]
    pub fn size_now(&self) -> u64 {
        self.size_now
    }

    /// The size of the complete pieces.
    #[must_use]
    pub fn size_valid(&self) -> u64 {
        if let Some(size) = self.size_valid.get() {
            return size;
        }
        let pieces = (0..self.info.piece_count()).filter(|piece| self.has_piece(*piece));
        let size = pieces.map(|piece| u64::from(self.info.piece_size(piece))).sum();
        self.size_valid.set(Some(size));
        size
    }

    /// The size that we will have: everything wanted, plus what is here already.
    pub fn size_when_done(&self, wants_piece: impl Fn(PieceIndex) -> bool) -> u64 {
        if let Some(size) = self.size_when_done.get() {
            return size;
        }
        let piece_size = |piece| {
            if wants_piece(piece) {
                u64::from(self.info.piece_size(piece))
            } else {
                self.bytes_in_span(self.info.byte_span_for_piece(piece))
            }
        };
        let size = if self.has_all() {
            self.info.total_size()
        } else {
            (0..self.info.piece_count()).map(piece_size).sum()
        };
        self.size_when_done.set(Some(size));
        size
    }

    /// Call this when the user wants other files than before.
    pub fn on_wanted_changed(&mut self) {
        self.size_when_done.set(None);
    }

    /// From zero to one, of the whole torrent.
    #[must_use]
    pub fn percent_complete(&self) -> f64 {
        fraction(self.size_now, self.info.total_size())
    }

    /// From zero to one, of what is wanted.
    pub fn percent_done(&self, wants_piece: impl Fn(PieceIndex) -> bool) -> f64 {
        fraction(self.size_now, self.size_when_done(wants_piece))
    }

    pub fn completeness(&self, wants_piece: impl Fn(PieceIndex) -> bool) -> Completeness {
        if !self.has_description() {
            Completeness::Leech
        } else if self.has_all() {
            Completeness::Seed
        } else if self.size_now == self.size_when_done(wants_piece) {
            Completeness::PartialSeed
        } else {
            Completeness::Leech
        }
    }

    /// Divides the torrent into equal parts, and tells how much of each we have.
    #[must_use]
    #[expect(clippy::cast_precision_loss, reason = "the result is only shown")]
    pub fn amount_done(&self, part_count: usize) -> Vec<f32> {
        let count = self.blocks.len();
        (0..part_count)
            .map(|part| {
                let start = part * count / part_count;
                let end = ((part + 1) * count / part_count).max(start + 1).min(count);
                let has = self.blocks.count_range(start..end);
                has as f32 / end.saturating_sub(start).max(1) as f32
            })
            .collect()
    }

    /// How many bytes of a range we have.
    #[must_use]
    pub fn bytes_in_span(&self, span: ByteSpan) -> u64 {
        let total = self.info.total_size();
        let (start, end) = (span.start.min(total), span.end.min(total));
        if start >= end {
            return 0;
        }
        let first = self.info.byte_loc(start).block;
        let last = self.info.byte_loc(end - 1).block;
        if first == last {
            return if self.has_block(first) { end - start } else { 0 };
        }
        let block_start = |block: BlockIndex| u64::from(block) * u64::from(BLOCK_SIZE);
        let middle = self.blocks.count_range(first as usize + 1..last as usize) as u64;
        let mut size = middle * u64::from(BLOCK_SIZE);
        if self.has_block(first) {
            size += block_start(first + 1) - start;
        }
        if self.has_block(last) {
            size += end - block_start(last);
        }
        size
    }

    #[must_use]
    pub fn missing_bytes_in_piece(&self, piece: PieceIndex) -> u64 {
        let size = u64::from(self.info.piece_size(piece));
        size - self.bytes_in_span(self.info.byte_span_for_piece(piece))
    }

    // --- Changes

    fn set_has_block(&mut self, block: BlockIndex, has: bool) {
        if self.has_block(block) == has || block >= self.info.block_count() {
            return;
        }
        self.blocks.assign(block as usize, has);
        let size = u64::from(self.info.block_size(block));
        if has {
            self.size_now += size;
        } else {
            self.size_now -= size;
        }
        self.forget_sizes();
    }

    pub fn add_block(&mut self, block: BlockIndex) {
        self.set_has_block(block, true);
    }

    pub fn set_has_piece(&mut self, piece: PieceIndex, has: bool) {
        for block in self.info.block_span_for_piece(piece) {
            self.set_has_block(block, has);
        }
    }

    pub fn set_has_all(&mut self) {
        self.blocks.set_has_all();
        self.size_now = self.info.total_size();
        self.forget_sizes();
    }

    /// Replaces everything. `blocks` must have one flag for each block.
    pub fn set_blocks(&mut self, blocks: Bitfield) {
        debug_assert_eq!(blocks.len(), self.blocks.len());
        self.blocks = blocks;
        self.size_now = self.bytes_in_span(0..self.info.total_size());
        self.forget_sizes();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BLOCK: u64 = BLOCK_SIZE as u64;

    /// The last block has only one byte.
    fn completion() -> Completion {
        Completion::new(BlockInfo::new(BLOCK * 4096 + 1, BLOCK_SIZE * 64))
    }

    #[test]
    fn magnet_links_have_nothing() {
        let completion = Completion::new(BlockInfo::default());
        assert!(!completion.has_all());
        assert!(completion.has_none());
        assert!(!completion.has_blocks(0..1000));
        assert!(!completion.has_piece(0));
        assert_eq!(completion.percent_done(|_| true), 0.0);
        assert_eq!(completion.percent_complete(), 0.0);
        assert_eq!(completion.completeness(|_| true), Completeness::Leech);
        assert_eq!((completion.size_now(), completion.size_valid()), (0, 0));
        assert_eq!(completion.size_when_done(|_| true), 0);
        assert_eq!(completion.amount_done(2), [0.0, 0.0]);
    }

    #[test]
    fn blocks_make_pieces() {
        let mut completion = completion();
        for block in 1..64 {
            completion.add_block(block);
        }
        assert!(completion.has_blocks(1..64));
        assert!(!completion.has_blocks(0..64));
        assert!(!completion.has_piece(0));
        assert_eq!(completion.size_valid(), 0);
        completion.add_block(0);
        assert!(completion.has_piece(0));
        assert_eq!(completion.size_valid(), 64 * BLOCK);
        assert_eq!(completion.pieces().count(), 1);
        completion.set_has_piece(0, false);
        assert!(completion.has_none());
        assert_eq!((completion.size_valid(), completion.size_now()), (0, 0));
    }

    #[test]
    fn unwanted_pieces_count_if_they_are_here() {
        let mut completion = completion();
        (0..32).for_each(|piece| completion.set_has_piece(piece, true));
        let half = completion.percent_complete();
        assert!((half - 0.5).abs() < 0.001);
        assert_eq!(completion.percent_done(|_| true), half);

        completion.on_wanted_changed();
        assert_eq!(completion.percent_done(|piece| piece >= 16), half);
        completion.on_wanted_changed();
        assert_eq!(completion.completeness(|piece| piece < 33), Completeness::Leech);
        completion.on_wanted_changed();
        assert_eq!(completion.percent_done(|piece| piece < 32), 1.0);
        assert_eq!(completion.completeness(|_| true), Completeness::PartialSeed);
        completion.set_has_all();
        assert_eq!(completion.completeness(|_| true), Completeness::Seed);
        assert_eq!(completion.size_now(), BLOCK * 4096 + 1);
    }

    #[test]
    fn bytes_are_counted_exactly() {
        let mut completion = completion();
        assert_eq!(completion.bytes_in_span(0..100), 0);
        for block in [0, 2, 4096] {
            completion.add_block(block);
        }
        for (span, expected) in [
            (0..0, 0),
            (0..1, 1),
            (0..BLOCK, BLOCK),
            (0..BLOCK + 1, BLOCK),
            (5..3 * BLOCK, 2 * BLOCK - 5),
            (BLOCK..2 * BLOCK + 7, 7),
            (0..u64::MAX, 2 * BLOCK + 1),
            (u64::MAX - 1..u64::MAX, 0),
        ] {
            assert_eq!(completion.bytes_in_span(span.clone()), expected, "{span:?}");
        }
        assert_eq!(completion.missing_bytes_in_piece(0), 62 * BLOCK);
        assert_eq!(completion.missing_bytes_in_piece(64), 0);
    }

    #[test]
    fn progress_can_be_drawn() {
        let mut completion = Completion::new(BlockInfo::new(BLOCK * 10, BLOCK_SIZE));
        (0..3).for_each(|block| completion.add_block(block));
        assert_eq!(completion.amount_done(5), [1.0, 0.5, 0.0, 0.0, 0.0]);
        // More parts than blocks.
        let parts = completion.amount_done(20);
        assert_eq!(parts.len(), 20);
        assert_eq!((parts[5], parts[19]), (1.0, 0.0));
    }

    #[test]
    fn saved_blocks_can_be_restored() {
        let mut completion = completion();
        completion.add_block(4096);
        completion.add_block(7);
        let mut copy = self::completion();
        copy.set_blocks(completion.blocks().clone());
        assert_eq!(copy.size_now(), BLOCK + 1);
        // Blocks that do not exist change nothing.
        copy.add_block(5000);
        assert_eq!(copy.size_now(), BLOCK + 1);
    }
}
