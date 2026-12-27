use std::path::Path;

use tempfile::TempDir;
use tr_base::types::{Completeness, defaults};

use super::*;
use crate::torrent::tests::{create, download, folders, rename, torrent};

const NOW: Timestamp = 5_000_000_000;

fn write(folder: &Path, torrent: &Torrent, map: Map) {
    let path = files::path(folder, torrent.meta(), "resume");
    fs::write(path, benc::to_bytes(&map.into())).expect("written");
}

fn overrides() -> (Overrides, Overrides) {
    (Overrides::default(), Overrides::default())
}

/// Another torrent like this one, which knows nothing yet.
fn fresh(torrent: &Torrent) -> Torrent {
    Torrent::new(2, torrent.meta().clone(), PathBuf::from("/nowhere"), NOW)
}

#[test]
fn everything_is_restored() {
    let (source, downloads) = folders();
    let config = tempfile::tempdir().expect("a temporary folder");
    let mut original = torrent(&source, &downloads);
    download(&mut original, &source, 0..6);
    original.set_folders(downloads.path().to_owned(), Some(PathBuf::from("/incomplete")));
    original.uploaded.add(10);
    original.downloaded.add(20);
    original.corrupt.add(30);
    original.dates.added = 100;
    original.dates.done = 200;
    original.dates.active = 300;
    original.seconds_seeding = 40;
    original.seconds_downloading = 50;
    original.priority = Priority::High;
    original.peer_limit = 7;
    original.starts_when_stable = true;
    original.is_sequential = true;
    original.sequential_from = 3;
    original.set_labels(["a", "", "b", "a"].map(str::to_owned));
    original.group = "slow".to_owned();
    original.limits[0] = Limit { is_enabled: true, speed: Speed::from_base(1234) };
    original.honors_session_limits = false;
    original.ratio_limit = 1.5;
    original.ratio_mode = LimitMode::Single;
    original.idle_limit_minutes = 60;
    original.idle_mode = LimitMode::Unlimited;
    original.set_files_wanted(&[1], false);
    original.set_file_priorities(&[4], Priority::High);
    rename(&mut original, "test/g", "renamed").expect("possible");
    let peers = ["1.2.3.4:5", "[2001:db8::1]:6"]
        .map(|text| Pex { socket_address: SocketAddress::parse(text).expect("valid"), flags: 3 });
    save(&original, config.path(), &peers, NOW).expect("saved");

    let mut copy = fresh(&original);
    copy.meta_mut().files.set_path(4, "test/g");
    let (forced, fallback) = overrides();
    let loaded = load(&mut copy, config.path(), &forced, &fallback);
    assert_eq!(loaded.peers, peers);
    assert_eq!(loaded.peers[1].flags, 3);
    assert!(loaded.has_progress && loaded.has_speed_limits);
    assert!(loaded.has_ratio_limit && loaded.has_idle_limit);
    let without_progress = |torrent: &Torrent| {
        let mut map = to_map(torrent, &peers, NOW);
        map.remove("progress");
        map
    };
    assert_eq!(without_progress(&copy), without_progress(&original));
    assert_eq!(copy.completion().blocks(), original.completion().blocks());
    // The third piece has a part of a file that is not complete.
    assert_eq!(copy.checked_pieces().to_bytes(), [0b1100_0000]);
    assert_eq!(copy.labels(), ["a", "b"]);
    assert_eq!(copy.completion().size_now(), 6 * 16 * 1024);
}

#[test]
fn changed_files_are_checked_again() {
    let (source, downloads) = folders();
    let config = tempfile::tempdir().expect("a temporary folder");
    let mut original = torrent(&source, &downloads);
    let count = original.block_info().block_count();
    download(&mut original, &source, 0..count);
    save(&original, config.path(), &[], NOW).expect("saved");

    // The file `b/c` has the pieces 0 to 2.
    let changed = fs::File::options().append(true).open(downloads.path().join("test/b/c"));
    changed.expect("exists").set_modified(std::time::SystemTime::UNIX_EPOCH).expect("changed");
    let mut copy = fresh(&original);
    let (forced, fallback) = overrides();
    load(&mut copy, config.path(), &forced, &fallback);
    assert_eq!(copy.completion().completeness(|_| true), Completeness::Seed);
    let checked: Vec<_> = (0..7).map(|piece| copy.checked_pieces().test(piece)).collect();
    assert_eq!(checked, [false, false, false, true, true, true, false]);
}

#[test]
fn the_user_has_the_last_word() {
    let (source, downloads) = folders();
    let config = tempfile::tempdir().expect("a temporary folder");
    let original = torrent(&source, &downloads);
    save(&original, config.path(), &[], NOW).expect("saved");

    let path = |text: &str| Some(PathBuf::from(text));
    let forced =
        Overrides { is_paused: Some(false), download_dir: path("/forced"), ..Overrides::default() };
    let fallback = Overrides {
        is_paused: Some(true),
        peer_limit: Some(3),
        download_dir: path("/fallback"),
        ..Overrides::default()
    };
    let mut copy = fresh(&original);
    load(&mut copy, config.path(), &forced, &fallback);
    assert!(copy.starts_when_stable);
    assert_eq!(copy.download_dir(), Path::new("/forced"));
    assert_eq!(copy.peer_limit, defaults::PEER_LIMIT_TORRENT);

    // Without a file, the second choice counts.
    let empty = tempfile::tempdir().expect("a temporary folder");
    let mut copy = fresh(&original);
    load(&mut copy, empty.path(), &Overrides::default(), &fallback);
    assert!(!copy.starts_when_stable);
    assert_eq!(copy.peer_limit, 3);
    assert_eq!(copy.download_dir(), Path::new("/fallback"));
}

#[test]
fn files_of_old_versions_are_read() {
    let (source, _) = folders();
    let config = tempfile::tempdir().expect("a temporary folder");
    let meta = create(source.path(), "old/name", &[("x", 100_000), ("y", 10)]);
    let mut torrent = Torrent::new(1, meta, source.path().join("old"), NOW);
    let time = fs::metadata(source.path().join("old/name/x"))
        .and_then(|metadata| metadata.modified())
        .expect("a time");
    let time = time.duration_since(std::time::UNIX_EPOCH).expect("later").as_secs();
    let time = Timestamp::try_from(time).expect("small");

    // Offsets from the first number: the last piece was checked at `time`, others later.
    let times = Variant::List(vec![vec![time - 1, 2, 5, 9, 1].into(), Variant::Int(time - 1)]);
    let mut progress = Map::new();
    progress.insert("time-checked", times);
    progress.insert("pieces", "all");
    progress.insert("bitfield", &[0xFE][..]);
    let mut limit = Map::new();
    limit.insert("speed", 5);
    limit.insert("use-speed-limit", 1);
    let mut map = Map::new();
    map.insert("progress", progress);
    map.insert("speed-limit-up", limit);
    map.insert("max-peers", 9);
    let hash = torrent.meta().info_hash_string();
    let name = torrent.name().to_owned();
    let old = config.path().join(format!("{name}.{}.resume", &hash[..16]));
    fs::write(&old, benc::to_bytes(&map.into())).expect("written");

    let (forced, fallback) = overrides();
    let loaded = load(&mut torrent, config.path(), &forced, &fallback);
    assert!(loaded.has_progress && loaded.has_speed_limits);
    assert_eq!(torrent.peer_limit, 9);
    assert_eq!(torrent.active_limit(Direction::Up), Some(Speed::new(5, Scale::Kilo)));
    assert_eq!(torrent.completion().blocks().count(), 7);
    // The second file was changed after its check. It is part of the last piece.
    let checked: Vec<_> = (0..4).map(|piece| torrent.checked_pieces().test(piece)).collect();
    assert_eq!(checked, [true, true, true, false]);
    assert!(!old.exists());
    assert!(files::path(config.path(), torrent.meta(), "resume").exists());
}

#[test]
fn damaged_files_do_no_harm() {
    let (source, downloads) = folders();
    let config = tempfile::tempdir().expect("a temporary folder");
    let mut torrent = torrent(&source, &downloads);
    let path = files::path(config.path(), torrent.meta(), "resume");
    let (forced, fallback) = overrides();
    for contents in [&b""[..], b"garbage", b"i5e", b"d8:progress"] {
        fs::write(&path, contents).expect("written");
        assert!(!load(&mut torrent, config.path(), &forced, &fallback).has_progress);
    }

    let mut progress = Map::new();
    progress.insert("blocks", &[0xFF; 1000][..]);
    progress.insert("pieces", &[0xFF; 9][..]);
    progress.insert("mtimes", vec![Variant::from("x"), Variant::Int(5)]);
    let mut map = Map::new();
    map.insert("progress", progress);
    map.insert("dnd", vec![1, 1]);
    map.insert("priority", vec![1; 500]);
    map.insert("files", vec!["", "../../x", "a", "b", "c", "d", "e"]);
    map.insert("peers2", vec![Variant::Int(1), Map::new().into()]);
    map.insert("bandwidth-priority", 77);
    map.insert("uploaded", -5);
    map.insert("sequential_download_from_piece", 10_000);
    write(config.path(), &torrent, map);
    let loaded = load(&mut torrent, config.path(), &forced, &fallback);
    assert!(loaded.peers.is_empty());
    assert!(torrent.completion().has_none());
    assert_eq!((torrent.priority, torrent.sequential_from), (Priority::Normal, 0));
    assert_eq!(torrent.uploaded.total(), 0);
    assert!(torrent.wants_file(0));
}

/// The first two files are empty, so names that leave them out are off by two.
const WITH_EMPTY: [(&str, usize); 5] =
    [("0", 0), ("1", 0), ("a", 100_000), ("b", 50_000), ("c", 70_000)];
/// What some versions saved, and what they made of it later.
const SHORT_LIST: [&str; 3] = ["a", "b", "c"];
const SHIFTED_LIST: [&str; 5] = ["a", "b", "c", "b", "c"];

/// Loads a torrent that counts as complete, with this list of names. The files are in `folder`.
fn load_with_names(folder: &TempDir, meta: Metainfo, names: Vec<String>) -> Torrent {
    let config = tempfile::tempdir().expect("a temporary folder");
    let mut original = Torrent::new(1, meta, folder.path().to_owned(), NOW);
    let block_count = original.block_info().block_count() as usize;
    let mut blocks = Bitfield::new(block_count);
    blocks.set_has_all();
    original.completion_mut().set_blocks(blocks);
    let mut map = to_map(&original, &[], NOW);
    map.insert("files", names);
    write(config.path(), &original, map);
    let mut copy = fresh(&original);
    let (forced, fallback) = overrides();
    load(&mut copy, config.path(), &forced, &fallback);
    copy
}

fn names(torrent: &Torrent) -> Vec<&str> {
    torrent.meta().files.iter().map(|(name, _)| name).collect()
}

fn is_intact(torrent: &Torrent) -> bool {
    let options = crate::storage::FileOptions {
        preallocation: tr_base::types::FilePreallocation::None,
        marks_partial_files: true,
    };
    let files = tr_fs::open_files::OpenFiles::new();
    let pieces = torrent.block_info().piece_count();
    (0..pieces).all(|piece| torrent.storage().check_piece(piece, &files, options))
}

#[test]
fn names_that_leave_out_empty_files_are_repaired() {
    for list in [&SHORT_LIST[..], &SHIFTED_LIST] {
        let folder = tempfile::tempdir().expect("a temporary folder");
        let meta = create(folder.path(), "test", &WITH_EMPTY);
        let list = list.iter().map(|name| format!("test/{name}")).collect();
        let copy = load_with_names(&folder, meta, list);
        assert_eq!(names(&copy), ["test/0", "test/1", "test/a", "test/b", "test/c"]);
        assert!(!copy.has_mixed_up_names() && is_intact(&copy));
        assert_eq!(copy.left_until_done(), 0);
    }
}

#[test]
fn repaired_lists_keep_the_names_of_the_user() {
    let folder = tempfile::tempdir().expect("a temporary folder");
    let meta = create(folder.path(), "test", &WITH_EMPTY);
    fs::rename(folder.path().join("test"), folder.path().join("new")).expect("renamed");
    fs::rename(folder.path().join("new/b"), folder.path().join("new/mine")).expect("renamed");
    // Only the names that were saved had the new folder. The rest came from the torrent file.
    let list = ["new/a", "new/mine", "new/c", "test/b", "test/c"].map(str::to_owned).to_vec();
    let copy = load_with_names(&folder, meta, list);
    assert_eq!(names(&copy), ["new/0", "new/1", "new/a", "new/mine", "new/c"]);
    assert!(is_intact(&copy));
}

#[test]
fn files_with_wrong_names_are_not_touched() {
    let folder = tempfile::tempdir().expect("a temporary folder");
    let meta = create(folder.path(), "test", &WITH_EMPTY);
    // The files were downloaded again with the shifted list, so the contents of `a` are in `c`.
    let path = |name: &str| folder.path().join("test").join(name);
    fs::rename(path("a"), path("c")).expect("renamed");
    fs::remove_file(path("b")).expect("removed");
    let list: Vec<_> = SHIFTED_LIST.iter().map(|name| format!("test/{name}")).collect();
    let copy = load_with_names(&folder, meta, list.clone());
    assert!(copy.has_mixed_up_names());
    assert_eq!(names(&copy), list);
}

#[test]
fn names_that_appear_twice_for_no_reason_are_replaced() {
    let folder = tempfile::tempdir().expect("a temporary folder");
    let meta = create(folder.path(), "test", &[("a", 100_000), ("b", 50_000)]);
    let list = vec!["test/a".to_owned(), "test/a".to_owned()];
    let copy = load_with_names(&folder, meta, list);
    assert_eq!(names(&copy), ["test/a", "test/b"]);
}
