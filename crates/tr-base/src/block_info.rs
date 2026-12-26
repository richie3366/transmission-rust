//! Converts between bytes, blocks and pieces of a torrent.

use crate::types::{BlockIndex, BlockSpan, ByteSpan, PieceIndex};

/// Size of a block: the unit of data requested from peers.
pub const BLOCK_SIZE: u32 = 16 * 1024;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BlockInfo {
    total_size: u64,
    block_count: BlockIndex,
    piece_count: PieceIndex,
    final_block_size: u32,
    piece_size: u32,
    final_piece_size: u32,
}

/// A byte position expressed in every unit. Two locations are equal if they name the same byte.
#[derive(Clone, Copy, Debug, Default)]
pub struct Location {
    pub byte: u64,
    pub piece: PieceIndex,
    pub piece_offset: u32,
    pub block: BlockIndex,
    pub block_offset: u32,
}

impl PartialEq for Location {
    fn eq(&self, other: &Self) -> bool {
        self.byte == other.byte
    }
}

impl Eq for Location {}

impl PartialOrd for Location {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Location {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.byte.cmp(&other.byte)
    }
}

/// Size of the last chunk when `total` is split into chunks of `chunk` bytes.
fn final_chunk(total: u64, chunk: u32) -> u32 {
    match (total % u64::from(chunk)) as u32 {
        0 => chunk,
        remainder => remainder,
    }
}

impl BlockInfo {
    /// A `piece_size` of zero means the layout is not known yet, as with a magnet link.
    #[must_use]
    pub fn new(total_size: u64, piece_size: u32) -> Self {
        if piece_size == 0 {
            return Self::default();
        }

        Self {
            total_size,
            piece_size,
            piece_count: total_size.div_ceil(u64::from(piece_size)) as PieceIndex,
            block_count: total_size.div_ceil(u64::from(BLOCK_SIZE)) as BlockIndex,
            final_piece_size: final_chunk(total_size, piece_size),
            final_block_size: final_chunk(total_size, BLOCK_SIZE),
        }
    }

    #[must_use]
    pub fn block_count(&self) -> BlockIndex {
        self.block_count
    }

    #[must_use]
    pub fn block_size(&self, block: BlockIndex) -> u32 {
        if block.wrapping_add(1) == self.block_count {
            self.final_block_size
        } else {
            BLOCK_SIZE
        }
    }

    #[must_use]
    pub fn piece_count(&self) -> PieceIndex {
        self.piece_count
    }

    /// Size of every piece except possibly the last one.
    #[must_use]
    pub fn standard_piece_size(&self) -> u32 {
        self.piece_size
    }

    #[must_use]
    pub fn piece_size(&self, piece: PieceIndex) -> u32 {
        if piece.wrapping_add(1) == self.piece_count {
            self.final_piece_size
        } else {
            self.piece_size
        }
    }

    #[must_use]
    pub fn total_size(&self) -> u64 {
        self.total_size
    }

    #[must_use]
    pub fn byte_loc(&self, byte: u64) -> Location {
        if self.piece_size == 0 {
            return Location::default();
        }

        let block_size = u64::from(BLOCK_SIZE);
        let piece_size = u64::from(self.piece_size);
        Location {
            byte,
            piece: (byte / piece_size) as PieceIndex,
            piece_offset: (byte % piece_size) as u32,
            block: (byte / block_size) as BlockIndex,
            block_offset: (byte % block_size) as u32,
        }
    }

    /// The first byte of `block`.
    #[must_use]
    pub fn block_loc(&self, block: BlockIndex) -> Location {
        self.byte_loc(u64::from(block) * u64::from(BLOCK_SIZE))
    }

    /// The last byte of `block`.
    #[must_use]
    pub fn block_last_loc(&self, block: BlockIndex) -> Location {
        let begin = u64::from(block) * u64::from(BLOCK_SIZE);
        self.byte_loc(begin + u64::from(self.block_size(block)) - 1)
    }

    #[must_use]
    pub fn byte_span_for_block(&self, block: BlockIndex) -> ByteSpan {
        let begin = self.block_loc(block).byte;
        begin..begin + u64::from(self.block_size(block))
    }

    /// The byte at `offset` within `piece`.
    #[must_use]
    pub fn piece_loc(&self, piece: PieceIndex, offset: u32) -> Location {
        self.byte_loc(u64::from(piece) * u64::from(self.piece_size) + u64::from(offset))
    }

    /// The last byte of `piece`.
    #[must_use]
    pub fn piece_last_loc(&self, piece: PieceIndex) -> Location {
        let begin = u64::from(piece) * u64::from(self.piece_size);
        self.byte_loc((begin + u64::from(self.piece_size(piece))).saturating_sub(1))
    }

    /// The bytes named by a peer's request message.
    #[must_use]
    pub fn byte_span_for_request(&self, piece: PieceIndex, offset: u32, length: u32) -> ByteSpan {
        let begin = self.piece_loc(piece, offset).byte;
        begin..begin + u64::from(length)
    }

    /// Every block that has at least one byte in `piece`.
    #[must_use]
    pub fn block_span_for_piece(&self, piece: PieceIndex) -> BlockSpan {
        if self.piece_size == 0 {
            return 0..0;
        }
        self.piece_loc(piece, 0).block..self.piece_last_loc(piece).block + 1
    }

    #[must_use]
    pub fn byte_span_for_piece(&self, piece: PieceIndex) -> ByteSpan {
        if self.piece_size == 0 {
            return 0..0;
        }
        let begin = self.piece_loc(piece, 0).byte;
        begin..begin + u64::from(self.piece_size(piece))
    }
}
