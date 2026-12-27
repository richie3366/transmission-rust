use std::fs;

use tempfile::TempDir;
use tr_metainfo::builder::{Builder, Progress};

use tr_base::types::FilePreallocation;
use tr_fs::open_files::OpenFiles;

use super::*;
use crate::storage::FileOptions;

const OPTIONS: FileOptions =
    FileOptions { preallocation: FilePreallocation::Sparse, marks_partial_files: true };
const NOW: Timestamp = 5_000_000_000;

/// The files of a test torrent. Some pieces span several files, and one file is empty.
pub const FILES: [(&str, usize); 5] =
    [("a", 10), ("b/c", 70_000), ("b/d/e", 0), ("b/d/f", 20_000), ("g", 100_000)];

fn contents(index: usize, size: usize) -> Vec<u8> {
    (0..size).map(|i| u8::try_from((i * 3 + index) % 253).expect("a byte")).collect()
}

/// Writes the files below `folder` and describes them.
pub fn create(folder: &Path, name: &str, files: &[(&str, usize)]) -> Metainfo {
    for (index, (path, size)) in files.iter().enumerate() {
        let path = folder.join(name).join(path);
        fs::create_dir_all(path.parent().expect("a folder")).expect("created");
        fs::write(path, contents(index, *size)).expect("written");
    }
    let mut builder = Builder::new(&folder.join(name));
    assert!(builder.set_piece_size(32 * 1024));
    builder.hash_pieces(&Progress::default()).expect("readable");
    Metainfo::parse(&builder.to_bytes()).expect("valid")
}

/// A torrent whose files exist in `source` but not in the download folder.
pub fn torrent(source: &TempDir, downloads: &TempDir) -> Torrent {
    let meta = create(source.path(), "test", &FILES);
    let mut torrent = Torrent::new(1, meta, downloads.path().to_owned(), NOW);
    torrent.update_current_dir();
    torrent
}

pub fn folders() -> (TempDir, TempDir) {
    let folder = || tempfile::tempdir().expect("a temporary folder");
    (folder(), folder())
}

/// Copies some blocks from the complete files, like a download does. Returns the results.
pub fn download(
    torrent: &mut Torrent,
    source: &TempDir,
    blocks: impl IntoIterator<Item = BlockIndex>,
) -> Vec<(PieceIndex, bool)> {
    let complete = Torrent::new(9, torrent.meta().clone(), source.path().to_owned(), 0);
    let (from, to) = (OpenFiles::new(), OpenFiles::new());
    let mut results = Vec::new();
    for block in blocks {
        let span = torrent.block_info().byte_span_for_block(block);
        let mut data = vec![0; usize::try_from(span.end - span.start).expect("small")];
        complete.storage().read(span.start, &mut data, &from, OPTIONS).expect("readable");
        results.extend(store(torrent, block, &data, &to));
    }
    results
}

/// Does everything that a session does with a block, but at once.
fn store(
    torrent: &mut Torrent,
    block: BlockIndex,
    data: &[u8],
    files: &OpenFiles,
) -> Vec<(PieceIndex, bool)> {
    let storage = torrent.storage();
    let pieces = torrent.begin_storing(block);
    assert!(torrent.is_block_pending(block) && !torrent.completion().has_block(block));
    let start = torrent.block_info().block_loc(block).byte;
    storage.write(start, data, files, OPTIONS).expect("writable");
    let check = |piece| (piece, storage.check_piece(piece, files, OPTIONS));
    let checked: Vec<_> = pieces.into_iter().map(check).collect();
    let mut times = Vec::new();
    for file in torrent.on_block_stored(block, &checked) {
        files.close_file(torrent.id(), file);
        storage.update_file_name(file, true, OPTIONS);
        times.push((file, storage.time_of(file)));
    }
    torrent.on_files_completed(&times);
    assert!(!torrent.is_block_pending(block));
    checked
}

pub fn rename(torrent: &mut Torrent, path: &str, name: &str) -> io::Result<()> {
    let renaming = torrent.plan_renaming(path, name)?;
    renaming.run()?;
    torrent.on_renamed(&renaming);
    Ok(())
}

fn list(folder: &Path) -> Vec<String> {
    let mut found = Vec::new();
    let mut waiting = vec![folder.to_owned()];
    while let Some(next) = waiting.pop() {
        for entry in fs::read_dir(next).expect("readable") {
            let path = entry.expect("readable").path();
            if path.is_dir() {
                waiting.push(path);
            } else {
                let path = path.strip_prefix(folder).expect("below").to_string_lossy();
                found.push(path.replace('\\', "/"));
            }
        }
    }
    found.sort();
    found
}

#[test]
fn downloads_become_complete_files() {
    let (source, downloads) = folders();
    let mut torrent = torrent(&source, &downloads);
    let count = torrent.block_info().block_count();
    assert_eq!(download(&mut torrent, &source, [0]), []);
    assert_eq!(list(downloads.path()), ["test/a.part", "test/b/c.part"]);
    assert!(!torrent.update_completeness());
    // The first piece contains all of `a`.
    assert_eq!(download(&mut torrent, &source, [1]), [(0, true)]);
    assert_eq!(list(downloads.path()), ["test/a", "test/b/c.part"]);
    assert_eq!(torrent.file_progress(1), 32 * 1024 - 10);

    let results = download(&mut torrent, &source, 2..count);
    assert!(results.iter().all(|(_, is_good)| *is_good));
    assert!(torrent.update_completeness());
    assert!(torrent.is_seed());
    assert_eq!(torrent.left_until_done(), 0);
    torrent.storage().create_empty_files();
    assert_eq!(list(downloads.path()), list(source.path()));
    for (index, (path, size)) in FILES.iter().enumerate() {
        let written = fs::read(downloads.path().join("test").join(path)).expect("readable");
        assert!(written == contents(index, *size), "{path}");
        let is_known = torrent.file_times()[index] == torrent.time_of(index);
        assert!(is_known || *size == 0);
    }
}

#[test]
fn bad_pieces_count_as_missing() {
    let (source, downloads) = folders();
    let mut torrent = torrent(&source, &downloads);
    torrent.downloaded.add(100_000);
    download(&mut torrent, &source, [0]);
    let results = store(&mut torrent, 1, &[0; 16_384], &OpenFiles::new());
    assert_eq!(results, [(0, false)]);
    assert!(!torrent.completion().has_block(0));
    assert_eq!(torrent.corrupt.total(), 32 * 1024);
    assert_eq!(torrent.downloaded.total(), 100_000 - 32 * 1024);
}

#[test]
fn accesses_outside_of_the_torrent_fail() {
    let (source, downloads) = folders();
    let storage = torrent(&source, &downloads).storage();
    let files = OpenFiles::new();
    let end = storage.block_info.total_size();
    for start in [end, end - 5, u64::MAX] {
        let mut buffer = [0; 10];
        assert!(storage.read(start, &mut buffer, &files, OPTIONS).is_err(), "{start}");
        assert!(storage.write(start, &buffer, &files, OPTIONS).is_err());
    }
    let error = storage.read(0, &mut [0; 10], &files, OPTIONS).expect_err("no such file");
    assert!(error.to_string().starts_with("Couldn't read 'test/a': "), "{error}");
}

#[test]
fn a_piece_counts_only_after_its_check() {
    let (source, downloads) = folders();
    let mut torrent = torrent(&source, &downloads);
    // Two blocks that are being stored complete the first piece together.
    assert!(torrent.begin_storing(0).is_empty());
    assert_eq!(torrent.begin_storing(1), [0]);
    assert!(torrent.on_block_stored(0, &[]).is_empty());
    assert!(!torrent.completion().has_piece(0));
    assert_eq!(torrent.on_block_stored(1, &[(0, true)]), [0]);
    assert!(torrent.completion().has_piece(0) && torrent.checked_pieces().test(0));

    // The other block of this piece is missing.
    torrent.begin_storing(2);
    torrent.on_storing_failed(2);
    assert!(torrent.begin_storing(3).is_empty());
}

#[test]
fn complete_files_are_recognized() {
    let (source, _) = folders();
    let meta = create(source.path(), "test", &FILES);
    let storage = Torrent::new(1, meta, source.path().to_owned(), NOW).storage();
    let files = OpenFiles::new();
    assert!(storage.looks_complete(NOW, &files, OPTIONS));
    // A file that is newer than the torrent may still be in use by somebody.
    assert!(!storage.looks_complete(1000, &files, OPTIONS));
    fs::write(source.path().join("test/a"), "0123456789").expect("damaged");
    assert!(!storage.looks_complete(NOW, &OpenFiles::new(), OPTIONS));
    fs::remove_file(source.path().join("test/b/d/e")).expect("removed");
    assert!(!storage.looks_complete(NOW, &files, OPTIONS));
}

#[test]
fn other_threads_get_the_current_places() {
    let (source, downloads) = folders();
    let mut torrent = torrent(&source, &downloads);
    let before = torrent.storage();
    assert!(Arc::ptr_eq(&before, &torrent.storage()));
    torrent.set_files_wanted(&[1], false);
    assert!(!torrent.storage().wanted.file_wanted(1));
    torrent.set_folders(source.path().to_owned(), None);
    assert_eq!(torrent.storage().current_dir, source.path());
    rename(&mut torrent, "test/a", "z").expect("possible");
    assert_eq!(torrent.storage().files.path(0), "test/z");
    assert_eq!(before.files.path(0), "test/a");
}

#[test]
fn files_are_found_in_both_folders() {
    let (source, downloads) = folders();
    let mut torrent = torrent(&source, &downloads);
    let incomplete = tempfile::tempdir().expect("a temporary folder");
    torrent.set_folders(downloads.path().to_owned(), Some(incomplete.path().to_owned()));
    assert_eq!(torrent.current_dir(), incomplete.path());
    download(&mut torrent, &source, [0]);
    assert_eq!(list(incomplete.path()).len(), 2);
    torrent.update_current_dir();
    assert_eq!(torrent.current_dir(), incomplete.path());
    assert!(!torrent.have_files_disappeared());

    fs::create_dir_all(downloads.path().join("test")).expect("created");
    fs::write(downloads.path().join("test/a"), "x").expect("written");
    torrent.update_current_dir();
    assert_eq!(torrent.current_dir(), downloads.path());
    torrent.set_folders(downloads.path().join("elsewhere"), None);
    assert!(torrent.have_files_disappeared());
}

#[test]
fn single_files_can_be_renamed() {
    let (source, downloads) = folders();
    let meta = create(source.path(), "one", &[("hello", 1000)]);
    // A torrent of a single file has no folder.
    let mut single = Builder::new(&source.path().join("one/hello"));
    single.hash_pieces(&Progress::default()).expect("readable");
    let single = Metainfo::parse(&single.to_bytes()).expect("valid");
    assert_ne!(meta.info_hash, single.info_hash);
    let mut torrent = Torrent::new(1, single, downloads.path().to_owned(), NOW);
    fs::write(downloads.path().join("hello.part"), "x").expect("written");

    for (path, name) in
        [("", "x"), ("hello", ""), ("hello", "."), ("hello", ".."), ("hello", "a/b"), ("hell", "x")]
    {
        assert!(rename(&mut torrent, path, name).is_err(), "{path} {name}");
    }
    rename(&mut torrent, "hello", "hello").expect("no change");
    rename(&mut torrent, "hello", "bye").expect("possible");
    assert_eq!((torrent.name(), torrent.meta().files.path(0)), ("bye", "bye"));
    assert_eq!(list(downloads.path()), ["bye.part"]);
}

#[test]
fn folders_can_be_renamed() {
    let (source, downloads) = folders();
    let mut torrent = torrent(&source, &downloads);
    download(&mut torrent, &source, [0, 1]);
    let names = |torrent: &Torrent| -> Vec<String> {
        torrent.meta().files.iter().map(|(path, _)| path.to_owned()).collect()
    };
    rename(&mut torrent, "test/b/d", "x").expect("possible");
    rename(&mut torrent, "test/b/c", "y").expect("possible");
    assert_eq!(torrent.name(), "test");
    rename(&mut torrent, "test", "new").expect("possible");
    assert_eq!(names(&torrent), ["new/a", "new/b/y", "new/b/x/e", "new/b/x/f", "new/g"]);
    assert_eq!(torrent.name(), "new");
    assert_eq!(list(downloads.path()), ["new/a", "new/b/y.part"]);
    // The name is in use.
    assert!(rename(&mut torrent, "new/a", "b").is_err());
    assert!(rename(&mut torrent, "new/a", "g").is_err());
    // This is not a part of the path.
    assert!(rename(&mut torrent, "new/b/", "z").is_err());
}

#[test]
fn times_add_up() {
    let (source, downloads) = folders();
    let mut torrent = torrent(&source, &downloads);
    assert_eq!(torrent.idle_seconds(NOW), None);
    torrent.on_started(1000);
    assert_eq!((torrent.seconds_downloading(1010), torrent.seconds_seeding(1010)), (10, 0));
    assert_eq!(torrent.idle_seconds(1010), Some(10));
    torrent.dates.active = 1008;
    assert_eq!(torrent.idle_seconds(1010), Some(2));
    torrent.dates.done = 1020;
    assert_eq!((torrent.seconds_downloading(1050), torrent.seconds_seeding(1050)), (20, 30));
    torrent.uploaded.add(5);
    torrent.on_stopped(1050);
    torrent.on_started(2000);
    assert_eq!((torrent.seconds_downloading(2001), torrent.seconds_seeding(2001)), (20, 31));
    assert_eq!((torrent.uploaded.current(), torrent.uploaded.total()), (0, 5));
}

#[test]
fn peer_ids_can_be_recognized() {
    let value = |byte: &u8| char::from(*byte).to_digit(36).expect("a digit") as usize;
    for _ in 0..100 {
        let id = new_peer_id();
        assert!(id.starts_with(PEER_ID_PREFIX));
        assert_eq!(id[PEER_ID_PREFIX.len()..].iter().map(value).sum::<usize>() % 36, 0);
    }
}
