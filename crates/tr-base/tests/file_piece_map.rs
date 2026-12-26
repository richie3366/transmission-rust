use tr_base::bitfield::Bitfield;
use tr_base::block_info::{BLOCK_SIZE, BlockInfo};
use tr_base::file_piece_map::{FilePieceMap, FilePriorities, FilesWanted};
use tr_base::types::Priority::{self, High, Low, Normal};

const PIECE: u64 = BLOCK_SIZE as u64;
const TOTAL: u64 = 10 * PIECE;

const FILE_SIZES: [u64; 17] = [
    5 * PIECE, // [0, 5P) begins and ends on a piece boundary
    0,         // [5P] empty files
    0,
    0,
    0,
    PIECE / 2, // [5P, 5.5P) begins on a piece boundary
    PIECE,     // [5.5P, 6.5P) spans two pieces
    10,        // small files all inside piece 6
    9,
    8,
    7,
    6,
    3 * PIECE + PIECE / 2 - 10 - 9 - 8 - 7 - 6, // ends at the end of the torrent
    0,                                          // [10P] empty files at the very end
    0,
    0,
    0,
];

fn map() -> FilePieceMap {
    FilePieceMap::new(&BlockInfo::new(TOTAL, BLOCK_SIZE), &FILE_SIZES)
}

#[test]
fn file_offset() {
    assert_eq!(TOTAL, FILE_SIZES.iter().sum());
    let map = map();
    assert_eq!(Some((0, 0)), map.file_offset(0));
    assert_eq!(
        Some((0, FILE_SIZES[0] - 1)),
        map.file_offset(FILE_SIZES[0] - 1)
    );
    // empty files are skipped
    assert_eq!(Some((5, 0)), map.file_offset(FILE_SIZES[0]));
    assert_eq!(Some((12, FILE_SIZES[12] - 1)), map.file_offset(TOTAL - 1));
    assert_eq!(None, map.file_offset(TOTAL));
}

#[test]
fn piece_span() {
    let expected = [
        0..5,
        5..6,
        5..6,
        5..6,
        5..6,
        5..6,
        5..7,
        6..7,
        6..7,
        6..7,
        6..7,
        6..7,
        6..10,
        9..10,
        9..10,
        9..10,
        9..10,
    ];
    let map = map();
    assert_eq!(expected.len(), map.file_count());
    for (file, span) in expected.into_iter().enumerate() {
        assert_eq!(span, map.piece_span_for_file(file), "file {file}");
    }
    assert_eq!(1..7, map.file_span_for_piece(5));
    assert_eq!(6..13, map.file_span_for_piece(6));
}

struct PriorityTest {
    map: FilePieceMap,
    actual: FilePriorities,
    files: [Priority; 17],
    pieces: [Priority; 10],
}

impl PriorityTest {
    fn new() -> Self {
        Self {
            map: map(),
            actual: FilePriorities::default(),
            files: [Normal; 17],
            pieces: [Normal; 10],
        }
    }

    /// Sets one file, and the pieces expected to follow it.
    fn set(&mut self, file: usize, priority: Priority, pieces: &[usize]) {
        assert!(self.actual.set(&self.map, file, priority));
        self.files[file] = priority;
        pieces
            .iter()
            .for_each(|piece| self.pieces[*piece] = priority);
        self.check();
    }

    fn set_all(&mut self, priority: Priority) {
        let files: Vec<_> = (0..self.files.len()).collect();
        assert!(self.actual.set_many(&self.map, &files, priority));
        self.files = [priority; 17];
        self.pieces = [priority; 10];
        self.check();
    }

    fn check(&mut self) {
        // pieces at the edge of a file are always high priority
        for file in 0..self.files.len() {
            let span = self.map.piece_span_for_file(file);
            self.pieces[span.start as usize] = High;
            self.pieces[span.end as usize - 1] = High;
        }
        for (file, expected) in self.files.iter().enumerate() {
            assert_eq!(*expected, self.actual.file_priority(file), "file {file}");
        }
        for (piece, expected) in self.pieces.iter().enumerate() {
            let actual = self.actual.piece_priority(&self.map, piece as u32);
            assert_eq!(*expected, actual, "piece {piece}");
        }
    }
}

#[test]
fn priorities() {
    let mut test = PriorityTest::new();
    test.check();

    test.set(0, High, &[0, 1, 2, 3, 4]);

    // files 5 and 6 share piece 5: the highest priority wins
    test.set(5, High, &[5]);
    test.set(6, High, &[5, 6]);
    test.set(5, Normal, &[]);

    // files 8 and 9 are inside piece 6
    test.set_all(Low);
    test.set(8, Normal, &[6]);
    test.set(9, High, &[6]);

    // empty files count like any other
    test.set_all(Normal);
    test.set(1, High, &[5]);
    test.set(16, High, &[9]);

    test.set_all(Low);
}

#[test]
fn priority_bounds() {
    // a magnet link has no files before its metadata arrives
    let empty = FilePieceMap::new(&BlockInfo::default(), &[]);
    let mut priorities = FilePriorities::default();
    assert!(!priorities.set(&empty, 0, High));
    assert_eq!(Normal, priorities.file_priority(0));

    let map = map();
    let count = map.file_count();
    let mut priorities = FilePriorities::default();
    assert_eq!(Normal, priorities.file_priority(count));
    assert!(priorities.set(&map, 0, High));
    assert!(!priorities.set(&map, 0, High));
    assert!(!priorities.set(&map, count, Low));
    assert_eq!(High, priorities.file_priority(0));
    assert_eq!(Normal, priorities.file_priority(count));

    assert!(!priorities.set_many(&map, &[1, count], Low));
    assert_eq!(Normal, priorities.file_priority(1));
    assert!(priorities.set_many(&map, &[1, 2], Low));
    assert!(!priorities.set_many(&map, &[1, 2], Low));
    assert_eq!(Low, priorities.file_priority(1));
    assert_eq!(Low, priorities.file_priority(2));
}

struct WantedTest {
    map: FilePieceMap,
    actual: FilesWanted,
    files: Bitfield,
    pieces: Bitfield,
}

impl WantedTest {
    fn set(&mut self, files: &[usize], wanted: bool) {
        self.actual.set_many(files, wanted);
        files
            .iter()
            .for_each(|file| self.files.assign(*file, wanted));
    }

    fn check(&self) {
        for file in 0..FILE_SIZES.len() {
            assert_eq!(
                self.files.test(file),
                self.actual.file_wanted(file),
                "file {file}"
            );
        }
        for piece in 0..10 {
            let actual = self.actual.piece_wanted(&self.map, piece as u32);
            assert_eq!(self.pieces.test(piece), actual, "piece {piece}");
        }
    }
}

#[test]
fn wanted() {
    let map = map();
    let actual = FilesWanted::new(&map);
    let mut test = WantedTest {
        map,
        actual,
        files: Bitfield::new(17),
        pieces: Bitfield::new(10),
    };
    test.files.set_has_all();
    test.pieces.set_has_all();
    test.check();

    test.set(&[0], false);
    test.pieces.unset_range(0..5);
    test.check();

    // files 1 to 6 share piece 5: one wanted file is enough
    test.set(&[5], false);
    test.check();
    test.set(&[1, 2, 3, 4, 6], false);
    test.pieces.unset(5);
    test.check();
    test.set(&[6], true);
    test.pieces.set(5);
    test.check();
    test.set(&[5], true);
    test.set(&[6], false);
    test.check();
    test.set(&[4], true);
    test.set(&[5], false);
    test.check();

    let all: Vec<_> = (0..17).collect();
    test.set(&all, false);
    test.pieces.set_has_none();
    test.check();

    // empty files count like any other
    test.set(&[1], true);
    test.pieces.set(5);
    test.check();
    test.set(&[16], true);
    test.pieces.set(9);
    test.check();

    test.set(&all, true);
    test.pieces.set_has_all();
    test.check();
}

#[test]
fn wanted_bounds() {
    let map = map();
    let mut wanted = FilesWanted::new(&map);
    wanted.set(0, false);
    wanted.set(map.file_count(), true);
    assert!(!wanted.file_wanted(0));
}
