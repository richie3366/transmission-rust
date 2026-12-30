//! Chooses which blocks to request next.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

use tr_base::bitfield::Bitfield;
use tr_base::types::{BlockIndex, PieceIndex, Priority};
use tr_crypto::random;

/// What the wishlist needs to know about a torrent.
pub trait Source {
    fn piece_count(&self) -> PieceIndex;
    /// The blocks that contain a piece. Two pieces may share a block.
    fn block_span(&self, piece: PieceIndex) -> Range<BlockIndex>;
    fn has_block(&self, block: BlockIndex) -> bool;
    fn has_piece(&self, piece: PieceIndex) -> bool;
    fn wants_piece(&self, piece: PieceIndex) -> bool;
    fn priority(&self, piece: PieceIndex) -> Priority;
    /// How many peers have a piece.
    fn replication(&self, piece: PieceIndex) -> usize;
    /// The piece to start with if pieces are downloaded in order. `None` otherwise.
    fn sequential_from(&self) -> Option<PieceIndex>;
}

/// A piece that we want and do not have.
struct Candidate {
    /// A block that is shared with another candidate belongs to the first of both.
    blocks: Range<BlockIndex>,
    /// Blocks that we have or that are requested.
    taken: BTreeSet<BlockIndex>,
    priority: Priority,
    replication: usize,
    /// Puts equal pieces in a random order, so that peers do not all ask for the same.
    salt: u32,
}

/// Candidates are requested in this order: nearly complete, important, rare.
type Rank = (usize, Reverse<Priority>, usize, u32, PieceIndex);

impl Candidate {
    fn unrequested_count(&self) -> usize {
        self.blocks.len().saturating_sub(self.taken.len())
    }

    fn rank(&self, piece: PieceIndex, is_sequential: bool) -> Rank {
        // In sequential mode, only what the user has chosen may change the order.
        let (count, replication) =
            if is_sequential { (0, 0) } else { (self.unrequested_count(), self.replication) };
        (count, Reverse(self.priority), replication, self.salt, piece)
    }
}

pub struct Wishlist {
    candidates: BTreeMap<PieceIndex, Candidate>,
    /// The first block of each candidate that has any.
    by_block: BTreeMap<BlockIndex, PieceIndex>,
    order: BTreeSet<Rank>,
    is_sequential: bool,
}

/// The position of a piece among otherwise equal ones.
fn salt(source: &impl Source, piece: PieceIndex) -> u32 {
    let Some(start) = source.sequential_from() else {
        return u32::from_ne_bytes(random::bytes());
    };
    let count = source.piece_count();
    // Media players need the first and last piece to begin.
    if piece == 0 {
        0
    } else if piece + 1 == count {
        1
    } else if start <= 1 {
        piece + 1
    } else if piece < start {
        count.saturating_sub(start - piece)
    } else {
        piece - start + 2
    }
}

fn to_spans(mut blocks: Vec<BlockIndex>) -> Vec<Range<BlockIndex>> {
    blocks.sort_unstable();
    let mut spans: Vec<Range<BlockIndex>> = Vec::new();
    for block in blocks {
        match spans.last_mut() {
            Some(last) if last.end == block => last.end += 1,
            _ => spans.push(block..block + 1),
        }
    }
    spans
}

impl Wishlist {
    #[must_use]
    pub fn new(source: &impl Source) -> Self {
        let mut wishlist = Self {
            candidates: BTreeMap::new(),
            by_block: BTreeMap::new(),
            order: BTreeSet::new(),
            is_sequential: false,
        };
        wishlist.rebuild(source, 0..0);
        wishlist
    }

    /// Finds out again which pieces are wanted. Requests stay known, except for `forgotten` blocks.
    fn rebuild(&mut self, source: &impl Source, forgotten: Range<BlockIndex>) {
        let old = std::mem::take(&mut self.candidates);
        let taken: BTreeSet<_> = old
            .values()
            .flat_map(|candidate| &candidate.taken)
            .copied()
            .filter(|block| !forgotten.contains(block))
            .collect();
        let was_sequential = self.is_sequential;
        self.is_sequential = source.sequential_from().is_some();
        // The salts of the other mode mean something else.
        let has_salts = was_sequential == self.is_sequential;
        self.by_block.clear();
        let mut next_block = 0;
        for piece in 0..source.piece_count() {
            if source.has_piece(piece) || !source.wants_piece(piece) {
                continue;
            }
            let span = source.block_span(piece);
            let blocks = span.start.max(next_block)..span.end.max(next_block);
            next_block = blocks.end;
            if !blocks.is_empty() {
                self.by_block.insert(blocks.start, piece);
            }
            let is_taken = |block: &BlockIndex| source.has_block(*block) || taken.contains(block);
            let candidate = Candidate {
                taken: blocks.clone().filter(is_taken).collect(),
                blocks,
                priority: source.priority(piece),
                replication: source.replication(piece),
                salt: old
                    .get(&piece)
                    .filter(|_| has_salts)
                    .map_or_else(|| salt(source, piece), |old| old.salt),
            };
            self.candidates.insert(piece, candidate);
        }
        self.sort();
    }

    #[cfg(test)]
    pub(crate) fn is_sequential(&self) -> bool {
        self.is_sequential
    }

    fn sort(&mut self) {
        let is_sequential = self.is_sequential;
        let candidates = self.candidates.iter();
        self.order =
            candidates.map(|(&piece, candidate)| candidate.rank(piece, is_sequential)).collect();
    }

    fn update(&mut self, piece: PieceIndex, change: impl FnOnce(&mut Candidate)) {
        if let Some(candidate) = self.candidates.get_mut(&piece) {
            self.order.remove(&candidate.rank(piece, self.is_sequential));
            change(candidate);
            self.order.insert(candidate.rank(piece, self.is_sequential));
        }
    }

    fn piece_of(&self, block: BlockIndex) -> Option<PieceIndex> {
        let (_, piece) = self.by_block.range(..=block).next_back()?;
        self.candidates.get(piece)?.blocks.contains(&block).then_some(*piece)
    }

    /// Chooses up to `count` blocks that a peer has.
    #[must_use]
    pub fn next(
        &self,
        count: usize,
        peer_has_piece: impl Fn(PieceIndex) -> bool,
    ) -> Vec<Range<BlockIndex>> {
        let mut blocks = Vec::new();
        for (.., piece) in &self.order {
            if blocks.len() >= count {
                break;
            }
            let Some(candidate) = self.candidates.get(piece) else {
                continue;
            };
            if candidate.replication > 0 && peer_has_piece(*piece) {
                let free =
                    candidate.blocks.clone().filter(|block| !candidate.taken.contains(block));
                blocks.extend(free.take(count - blocks.len()));
            }
        }
        to_spans(blocks)
    }

    // --- Events

    /// The user has chosen other files.
    pub fn on_wanted_changed(&mut self, source: &impl Source) {
        self.rebuild(source, 0..0);
    }

    /// A piece failed its check and has to be downloaded again.
    pub fn on_bad_piece(&mut self, source: &impl Source, piece: PieceIndex) {
        self.rebuild(source, source.block_span(piece));
    }

    pub fn on_priority_changed(&mut self, source: &impl Source) {
        for (&piece, candidate) in &mut self.candidates {
            candidate.priority = source.priority(piece);
        }
        self.sort();
    }

    pub fn on_sequential_changed(&mut self, source: &impl Source) {
        self.is_sequential = source.sequential_from().is_some();
        for (&piece, candidate) in &mut self.candidates {
            candidate.salt = salt(source, piece);
        }
        self.sort();
    }

    /// Peers have come, gone, or got pieces. This can start or end the sequential mode.
    pub fn on_peers_changed(&mut self, source: &impl Source) {
        if source.sequential_from().is_some() != self.is_sequential {
            self.on_sequential_changed(source);
        }
    }

    pub fn on_piece_completed(&mut self, piece: PieceIndex) {
        if let Some(candidate) = self.candidates.remove(&piece) {
            self.order.remove(&candidate.rank(piece, self.is_sequential));
            self.by_block.remove(&candidate.blocks.start);
        }
    }

    pub fn on_block_received(&mut self, block: BlockIndex) {
        if let Some(piece) = self.piece_of(block) {
            self.update(piece, |candidate| {
                candidate.taken.insert(block);
            });
        }
    }

    pub fn on_requested(&mut self, blocks: Range<BlockIndex>) {
        let mut next = blocks.start;
        while next < blocks.end {
            let Some(piece) = self.piece_of(next) else {
                next += 1;
                continue;
            };
            let end = blocks.end.min(self.candidates[&piece].blocks.end);
            self.update(piece, |candidate| candidate.taken.extend(next..end));
            next = end;
        }
    }

    /// A request was refused or cancelled, so another peer can get it.
    pub fn on_request_ended(&mut self, block: BlockIndex) {
        if let Some(piece) = self.piece_of(block) {
            self.update(piece, |candidate| {
                candidate.taken.remove(&block);
            });
        }
    }

    pub fn on_peer_got_piece(&mut self, piece: PieceIndex) {
        self.update(piece, |candidate| candidate.replication += 1);
    }

    /// A peer has told us which pieces it has.
    pub fn on_peer_pieces(&mut self, pieces: &Bitfield) {
        self.change_replication(pieces, |replication| *replication += 1);
    }

    pub fn on_peer_gone(&mut self, pieces: &Bitfield) {
        self.change_replication(pieces, |replication| *replication = replication.saturating_sub(1));
    }

    fn change_replication(&mut self, pieces: &Bitfield, change: impl Fn(&mut usize)) {
        if pieces.has_none() {
            return;
        }
        for (&piece, candidate) in &mut self.candidates {
            if pieces.test(piece as usize) {
                change(&mut candidate.replication);
            }
        }
        self.sort();
    }
}

#[cfg(test)]
#[expect(clippy::single_range_in_vec_init, reason = "lists of ranges are meant")]
mod tests {
    use std::collections::HashSet;

    use super::*;

    /// Equal pieces are chosen at random, so each case runs several times.
    const RUNS: usize = 100;

    struct Torrent {
        spans: Vec<Range<BlockIndex>>,
        blocks: HashSet<BlockIndex>,
        pieces: HashSet<PieceIndex>,
        wanted: HashSet<PieceIndex>,
        priorities: Vec<Priority>,
        replication: Vec<usize>,
        sequential_from: Option<PieceIndex>,
    }

    impl Source for Torrent {
        fn piece_count(&self) -> PieceIndex {
            PieceIndex::try_from(self.spans.len()).expect("few pieces")
        }
        fn block_span(&self, piece: PieceIndex) -> Range<BlockIndex> {
            self.spans[piece as usize].clone()
        }
        fn has_block(&self, block: BlockIndex) -> bool {
            self.blocks.contains(&block)
        }
        fn has_piece(&self, piece: PieceIndex) -> bool {
            self.pieces.contains(&piece)
        }
        fn wants_piece(&self, piece: PieceIndex) -> bool {
            self.wanted.contains(&piece)
        }
        fn priority(&self, piece: PieceIndex) -> Priority {
            self.priorities[piece as usize]
        }
        fn replication(&self, piece: PieceIndex) -> usize {
            self.replication[piece as usize]
        }
        fn sequential_from(&self) -> Option<PieceIndex> {
            self.sequential_from
        }
    }

    impl Torrent {
        fn new(spans: &[Range<BlockIndex>]) -> Self {
            let count = spans.len();
            Self {
                spans: spans.to_vec(),
                blocks: HashSet::new(),
                pieces: HashSet::new(),
                wanted: (0..PieceIndex::try_from(count).expect("few pieces")).collect(),
                priorities: vec![Priority::Normal; count],
                replication: vec![1; count],
                sequential_from: None,
            }
        }

        /// Three pieces of 100 blocks.
        fn even() -> Self {
            Self::new(&[0..100, 100..200, 200..300])
        }

        /// Four pieces of 33.3 blocks. Only the last two do not share a block.
        fn uneven() -> Self {
            Self::new(&[0..34, 33..67, 66..100, 100..134])
        }

        fn receive(&mut self, wishlist: &mut Wishlist, blocks: Range<BlockIndex>) {
            for block in blocks {
                self.blocks.insert(block);
                wishlist.on_block_received(block);
            }
        }

        fn complete(&mut self, wishlist: &mut Wishlist, piece: PieceIndex) {
            self.pieces.insert(piece);
            wishlist.on_piece_completed(piece);
        }

        fn spoil(&mut self, wishlist: &mut Wishlist, piece: PieceIndex) {
            for block in self.block_span(piece) {
                self.blocks.remove(&block);
            }
            self.pieces.remove(&piece);
            wishlist.on_bad_piece(self, piece);
        }
    }

    fn all(count: usize, set: impl Fn(PieceIndex) -> bool) -> Bitfield {
        let mut bitfield = Bitfield::new(count);
        for index in (0..PieceIndex::try_from(count).expect("small")).filter(|&index| set(index)) {
            bitfield.set(index as usize);
        }
        bitfield
    }

    /// How many of the next `count` blocks are in each of the three even pieces.
    fn shares(wishlist: &Wishlist, count: usize) -> [usize; 3] {
        let blocks: Vec<_> = wishlist.next(count, |_| true).into_iter().flatten().collect();
        [0..100, 100..200, 200..300]
            .map(|piece| blocks.iter().filter(|block| piece.contains(*block)).count())
    }

    #[test]
    fn only_missing_wanted_and_available_pieces_are_requested() {
        let mut torrent = Torrent::even();
        torrent.wanted = [0].into();
        assert_eq!(Wishlist::new(&torrent).next(1000, |_| true), [0..100]);

        let mut torrent = Torrent::even();
        torrent.pieces = [0, 1].into();
        assert_eq!(Wishlist::new(&torrent).next(1000, |_| true), [200..300]);

        let torrent = Torrent::even();
        assert_eq!(Wishlist::new(&torrent).next(1000, |piece| piece == 1), [100..200]);
        let mut torrent = Torrent::even();
        torrent.replication = vec![1, 0, 1];
        assert_eq!(Wishlist::new(&torrent).next(1000, |_| true), [0..100, 200..300]);
        assert_eq!(shares(&Wishlist::new(&torrent), 10).iter().sum::<usize>(), 10);
    }

    #[test]
    fn requested_and_received_blocks_are_left_out() {
        let mut torrent = Torrent::even();
        let mut wishlist = Wishlist::new(&torrent);
        wishlist.on_requested(0..10);
        assert_eq!(wishlist.next(1000, |_| true), [10..300]);
        torrent.receive(&mut wishlist, 50..60);
        assert_eq!(wishlist.next(1000, |_| true), [10..50, 60..300]);
        wishlist.on_requested(190..210);
        assert_eq!(wishlist.next(1000, |_| true), [10..50, 60..190, 210..300]);
        wishlist.on_request_ended(5);
        assert_eq!(wishlist.next(1000, |_| true), [5..6, 10..50, 60..190, 210..300]);
        (195..205).for_each(|block| wishlist.on_request_ended(block));
        assert_eq!(wishlist.next(1000, |_| true), [5..6, 10..50, 60..190, 195..205, 210..300]);
        torrent.complete(&mut wishlist, 0);
        assert_eq!(wishlist.next(1000, |_| true), [100..190, 195..205, 210..300]);
    }

    #[test]
    fn important_pieces_go_first() {
        for _ in 0..RUNS {
            let mut torrent = Torrent::even();
            torrent.priorities[1] = Priority::High;
            let mut wishlist = Wishlist::new(&torrent);
            assert_eq!(shares(&wishlist, 10), [0, 10, 0]);
            torrent.priorities = vec![Priority::Low, Priority::Low, Priority::Normal];
            wishlist.on_priority_changed(&torrent);
            assert_eq!(shares(&wishlist, 10), [0, 0, 10]);
        }
    }

    #[test]
    fn nearly_complete_pieces_go_first() {
        for _ in 0..RUNS {
            let mut torrent = Torrent::even();
            torrent.blocks = (0..90).chain(100..180).collect();
            let mut wishlist = Wishlist::new(&torrent);
            assert_eq!(shares(&wishlist, 10), [10, 0, 0]);
            assert_eq!(shares(&wishlist, 20), [10, 10, 0]);
            // The order follows requests, blocks and refusals.
            wishlist.on_requested(200..295);
            assert_eq!(shares(&wishlist, 5), [0, 0, 5]);
            (200..300).for_each(|block| wishlist.on_request_ended(block));
            torrent.receive(&mut wishlist, 180..195);
            assert_eq!(shares(&wishlist, 5), [0, 5, 0]);
        }
    }

    #[test]
    fn rare_pieces_go_first() {
        for _ in 0..RUNS {
            let mut torrent = Torrent::even();
            torrent.replication = vec![2, 3, 1];
            let mut wishlist = Wishlist::new(&torrent);
            assert_eq!(shares(&wishlist, 110), [10, 0, 100]);
            for _ in 0..3 {
                wishlist.on_peer_pieces(&all(3, |piece| piece != 1));
            }
            assert_eq!(shares(&wishlist, 110), [0, 100, 10]);
            for _ in 0..2 {
                wishlist.on_peer_got_piece(2);
            }
            assert_eq!(shares(&wishlist, 110), [10, 100, 0]);
            for _ in 0..3 {
                wishlist.on_peer_gone(&all(3, |piece| piece == 0));
            }
            assert_eq!(shares(&wishlist, 110), [100, 10, 0]);
            // A seed changes nothing.
            let mut seed = Bitfield::new(3);
            seed.set_has_all();
            wishlist.on_peer_pieces(&seed);
            assert_eq!(shares(&wishlist, 110), [100, 10, 0]);
        }
    }

    #[test]
    fn pieces_can_be_downloaded_in_order() {
        let mut torrent = Torrent::new(&[0..10, 10..20, 20..30, 30..40, 40..50, 50..55]);
        // Without effect in this mode.
        torrent.blocks = (32..40).collect();
        let order = |torrent: &Torrent, wishlist: &Wishlist| -> Vec<PieceIndex> {
            let count = torrent.piece_count() as usize;
            let mut order: Vec<PieceIndex> = Vec::new();
            for blocks in 1..=55 {
                for block in wishlist.next(blocks, |_| true).into_iter().flatten() {
                    let piece = block / 10;
                    if !order.contains(&piece) {
                        order.push(piece);
                    }
                }
            }
            assert_eq!(order.len(), count);
            order
        };
        torrent.sequential_from = Some(0);
        let mut wishlist = Wishlist::new(&torrent);
        assert_eq!(order(&torrent, &wishlist), [0, 5, 1, 2, 3, 4]);
        torrent.sequential_from = Some(3);
        wishlist.on_sequential_changed(&torrent);
        assert_eq!(order(&torrent, &wishlist), [0, 5, 3, 4, 1, 2]);
        // Rare pieces do not go first.
        wishlist.on_peer_pieces(&all(6, |piece| piece != 2));
        assert_eq!(order(&torrent, &wishlist), [0, 5, 3, 4, 1, 2]);
        torrent.sequential_from = None;
        wishlist.on_sequential_changed(&torrent);
        assert_eq!(order(&torrent, &wishlist)[0], 3);
    }

    #[test]
    fn a_rebuilt_list_follows_the_mode() {
        let mut torrent = Torrent::even();
        torrent.replication = vec![2, 2, 1];
        let mut wishlist = Wishlist::new(&torrent);
        assert_eq!(shares(&wishlist, 100), [0, 0, 100]);
        torrent.sequential_from = Some(0);
        wishlist.on_wanted_changed(&torrent);
        assert_eq!(shares(&wishlist, 100), [100, 0, 0]);
        torrent.pieces = [0, 2].into();
        torrent.sequential_from = None;
        wishlist.on_wanted_changed(&torrent);
        assert_eq!(shares(&wishlist, 100), [0, 100, 0]);
    }

    #[test]
    fn a_bad_piece_is_requested_again() {
        for bad in 0..3 {
            let mut torrent = Torrent::even();
            let mut wishlist = Wishlist::new(&torrent);
            for piece in 0..3 {
                wishlist.on_requested(piece * 100..piece * 100 + 50);
            }
            wishlist.on_requested(bad * 100 + 50..bad * 100 + 100);
            torrent.spoil(&mut wishlist, bad);
            // It has the most missing blocks, so it comes last.
            assert_eq!(shares(&wishlist, 101)[bad as usize], 1);
        }
    }

    #[test]
    fn files_can_be_added_and_removed() {
        let mut torrent = Torrent::even();
        torrent.wanted = [0].into();
        let mut wishlist = Wishlist::new(&torrent);
        wishlist.on_requested(0..10);
        torrent.wanted = [0, 1, 2].into();
        torrent.pieces = [2].into();
        wishlist.on_wanted_changed(&torrent);
        assert_eq!(wishlist.next(1000, |_| true), [10..200]);
        torrent.wanted = [1].into();
        wishlist.on_wanted_changed(&torrent);
        assert_eq!(wishlist.next(1000, |_| true), [100..200]);
    }

    #[test]
    fn shared_blocks_are_requested_once() {
        let mut torrent = Torrent::uneven();
        assert_eq!(Wishlist::new(&torrent).next(134, |_| true), [0..134]);
        torrent.blocks = (33..43).chain(57..67).collect();
        assert_eq!(Wishlist::new(&torrent).next(134, |_| true), [0..33, 43..57, 67..134]);
        torrent.blocks.clear();
        torrent.pieces = [0, 2, 3].into();
        assert_eq!(Wishlist::new(&torrent).next(134, |_| true), [33..67]);
        torrent.pieces.clear();
        torrent.wanted = [0, 2].into();
        assert_eq!(Wishlist::new(&torrent).next(134, |_| true), [0..34, 66..100]);
    }

    #[test]
    fn shared_blocks_follow_the_wanted_files() {
        for (before, after, expected) in [
            (&[0, 1, 2, 3][..], &[0, 2, 3][..], &[0..34, 66..134][..]),
            (&[0, 1, 2, 3], &[0, 3], &[0..34, 100..134]),
            (&[0, 2, 3], &[0, 1, 2, 3], &[0..134]),
            (&[0, 3], &[0, 1, 2, 3], &[0..134]),
        ] {
            let mut torrent = Torrent::uneven();
            torrent.wanted = before.iter().copied().collect();
            let mut wishlist = Wishlist::new(&torrent);
            torrent.wanted = after.iter().copied().collect();
            wishlist.on_wanted_changed(&torrent);
            assert_eq!(wishlist.next(134, |_| true), expected);
        }
    }

    #[test]
    fn shared_blocks_of_bad_pieces_are_requested_again() {
        // The neighbours are not complete.
        let mut torrent = Torrent::uneven();
        let mut wishlist = Wishlist::new(&torrent);
        wishlist.on_requested(0..134);
        torrent.receive(&mut wishlist, 24..77);
        torrent.spoil(&mut wishlist, 1);
        assert_eq!(wishlist.next(134, |_| true), [33..67]);

        // The neighbours are complete, and the last piece is requested.
        let mut torrent = Torrent::uneven();
        let mut wishlist = Wishlist::new(&torrent);
        wishlist.on_requested(0..134);
        torrent.receive(&mut wishlist, 0..120);
        torrent.complete(&mut wishlist, 0);
        torrent.complete(&mut wishlist, 2);
        torrent.spoil(&mut wishlist, 1);
        assert_eq!(wishlist.next(134, |_| true), [33..67]);

        // Two bad pieces share a block, which arrives in between.
        for arrives in [false, true] {
            let mut torrent = Torrent::uneven();
            let mut wishlist = Wishlist::new(&torrent);
            wishlist.on_requested(0..134);
            torrent.receive(&mut wishlist, 0..134);
            for piece in [0, 3, 2] {
                torrent.complete(&mut wishlist, piece);
            }
            torrent.spoil(&mut wishlist, 1);
            if arrives {
                torrent.receive(&mut wishlist, 66..67);
            }
            torrent.spoil(&mut wishlist, 2);
            assert_eq!(wishlist.next(67, |_| true), [33..100]);
        }
    }

    #[test]
    fn pieces_may_be_smaller_than_blocks() {
        let torrent = Torrent::new(&[0..1, 0..1, 0..1, 0..2, 1..2]);
        let mut wishlist = Wishlist::new(&torrent);
        assert_eq!(wishlist.next(10, |_| true), [0..2]);
        wishlist.on_requested(0..2);
        assert!(wishlist.next(10, |_| true).is_empty());
        wishlist.on_request_ended(1);
        assert_eq!(wishlist.next(10, |_| true), [1..2]);
    }
}
