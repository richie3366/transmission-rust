//! Maps files to pieces and back, with per-file priorities and wanted flags.

use std::cmp::Ordering;

use crate::bitfield::Bitfield;
use crate::block_info::BlockInfo;
use crate::types::{ByteSpan, FileIndex, FileSpan, PieceIndex, PieceSpan, Priority};

#[derive(Clone, Debug, Default)]
pub struct FilePieceMap {
    file_bytes: Vec<ByteSpan>,
    file_pieces: Vec<PieceSpan>,
    /// Pieces where a file begins or ends. Sorted, without duplicates.
    edge_pieces: Vec<PieceIndex>,
}

/// Where `item` lies relative to `span`, for searching a sorted list of spans.
fn compare_span<T: PartialOrd>(span: &std::ops::Range<T>, item: &T) -> Ordering {
    if *item < span.start {
        Ordering::Greater
    } else if *item >= span.end {
        Ordering::Less
    } else {
        Ordering::Equal
    }
}

impl FilePieceMap {
    #[must_use]
    pub fn new(block_info: &BlockInfo, file_sizes: &[u64]) -> Self {
        let last_piece = block_info.piece_count().saturating_sub(1);
        let mut map = Self::default();
        let mut offset = 0;

        for &size in file_sizes {
            // An empty file at the very end of the torrent belongs to the last piece.
            let begin_piece = block_info.byte_loc(offset).piece.min(last_piece);
            let end = offset + size;
            let final_piece = if size == 0 {
                begin_piece
            } else {
                block_info.byte_loc(end - 1).piece
            };

            map.file_bytes.push(offset..end);
            map.file_pieces.push(begin_piece..final_piece + 1);
            map.edge_pieces.extend([begin_piece, final_piece]);
            offset = end;
        }

        map.edge_pieces.sort_unstable();
        map.edge_pieces.dedup();
        map
    }

    #[must_use]
    pub fn file_count(&self) -> usize {
        self.file_pieces.len()
    }

    #[must_use]
    pub fn piece_span_for_file(&self, file: FileIndex) -> PieceSpan {
        self.file_pieces[file].clone()
    }

    #[must_use]
    pub fn byte_span_for_file(&self, file: FileIndex) -> ByteSpan {
        self.file_bytes[file].clone()
    }

    #[must_use]
    pub fn file_span_for_piece(&self, piece: PieceIndex) -> FileSpan {
        let begin = self
            .file_pieces
            .partition_point(|span| compare_span(span, &piece).is_lt());
        let end = self
            .file_pieces
            .partition_point(|span| compare_span(span, &piece).is_le());
        begin..end
    }

    /// The file holding the torrent's byte `offset`, and the position in that file.
    ///
    /// Empty files hold no bytes, so they are never returned.
    #[must_use]
    pub fn file_offset(&self, offset: u64) -> Option<(FileIndex, u64)> {
        let file = self
            .file_bytes
            .partition_point(|span| compare_span(span, &offset).is_lt());
        let span = self.file_bytes.get(file)?;
        Some((file, offset - span.start))
    }

    /// Whether a file begins or ends in `piece`.
    #[must_use]
    pub fn is_edge_piece(&self, piece: PieceIndex) -> bool {
        self.edge_pieces.binary_search(&piece).is_ok()
    }
}

#[derive(Clone, Debug, Default)]
pub struct FilePriorities {
    /// Empty while every file has normal priority.
    priorities: Vec<Priority>,
}

impl FilePriorities {
    /// Returns whether the priority changed. An unknown file changes nothing.
    pub fn set(&mut self, map: &FilePieceMap, file: FileIndex, priority: Priority) -> bool {
        if file >= map.file_count() {
            return false;
        }
        if self.priorities.is_empty() {
            if priority == Priority::Normal {
                return false;
            }
            self.priorities = vec![Priority::Normal; map.file_count()];
        }
        std::mem::replace(&mut self.priorities[file], priority) != priority
    }

    /// Returns whether any priority changed. One unknown file rejects the whole list.
    pub fn set_many(
        &mut self,
        map: &FilePieceMap,
        files: &[FileIndex],
        priority: Priority,
    ) -> bool {
        if files.iter().any(|file| *file >= map.file_count()) {
            return false;
        }
        let mut changed = false;
        for file in files {
            changed |= self.set(map, *file, priority);
        }
        changed
    }

    #[must_use]
    pub fn file_priority(&self, file: FileIndex) -> Priority {
        self.priorities
            .get(file)
            .copied()
            .unwrap_or(Priority::Normal)
    }

    /// Pieces at the edge of a file are always high priority: players and archive tools read
    /// the start and end of a file first.
    #[must_use]
    pub fn piece_priority(&self, map: &FilePieceMap, piece: PieceIndex) -> Priority {
        if map.is_edge_piece(piece) {
            return Priority::High;
        }
        self.priorities
            .get(map.file_span_for_piece(piece))
            .and_then(|priorities| priorities.iter().copied().max())
            .unwrap_or(Priority::Normal)
    }
}

#[derive(Clone, Debug)]
pub struct FilesWanted {
    wanted: Bitfield,
}

impl FilesWanted {
    /// Every file is wanted at first.
    #[must_use]
    pub fn new(map: &FilePieceMap) -> Self {
        let mut wanted = Bitfield::new(map.file_count());
        wanted.set_has_all();
        Self { wanted }
    }

    /// Unknown files are ignored.
    pub fn set(&mut self, file: FileIndex, wanted: bool) {
        if file < self.wanted.len() {
            self.wanted.assign(file, wanted);
        }
    }

    pub fn set_many(&mut self, files: &[FileIndex], wanted: bool) {
        for file in files {
            self.set(*file, wanted);
        }
    }

    #[must_use]
    pub fn file_wanted(&self, file: FileIndex) -> bool {
        self.wanted.test(file)
    }

    /// A piece is wanted if any file in it is wanted.
    #[must_use]
    pub fn piece_wanted(&self, map: &FilePieceMap, piece: PieceIndex) -> bool {
        self.wanted.has_all() || self.wanted.count_range(map.file_span_for_piece(piece)) != 0
    }
}
