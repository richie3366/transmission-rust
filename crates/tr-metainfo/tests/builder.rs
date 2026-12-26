#![allow(clippy::unwrap_used)]

use std::fs;
use std::path::{Path, PathBuf};

use tempfile::TempDir;
use tr_metainfo::builder::{Builder, Progress, default_piece_size, is_legal_piece_size};
use tr_metainfo::{AnnounceList, Metainfo};
use tr_variant::benc;

fn single_file() -> (TempDir, PathBuf) {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("test.bin");
    fs::write(&path, vec![7; 40_000]).unwrap();
    (folder, path)
}

/// Builds the torrent, and checks that parsing it gives back what went in.
fn build(builder: &mut Builder) -> Metainfo {
    builder.hash_pieces(&Progress::default()).unwrap();
    let metainfo = Metainfo::parse(&builder.to_bytes()).unwrap();
    assert_eq!(*builder.files(), metainfo.files);
    assert_eq!(*builder.block_info(), metainfo.block_info);
    assert_eq!(builder.name(), metainfo.name);
    assert_eq!(builder.comment, metainfo.comment);
    assert_eq!(builder.source, metainfo.source);
    assert_eq!(builder.is_private, metainfo.is_private);
    assert_eq!(builder.trackers, metainfo.trackers);
    assert_eq!(builder.webseeds, metainfo.webseeds);
    metainfo
}

#[test]
fn stores_every_field() {
    let (_folder, path) = single_file();
    let mut builder = Builder::new(&path);
    assert_eq!("test.bin", builder.name());
    let plain = build(&mut builder);

    builder.is_private = true;
    let private = build(&mut builder);
    builder.source = "FOO".into();
    let private_with_source = build(&mut builder);
    assert_ne!(plain.info_hash, private.info_hash);
    assert_ne!(private.info_hash, private_with_source.info_hash);

    builder.comment = "This is the comment".into();
    builder.webseeds = vec!["https://www.example.com/linux.iso".into()];
    builder.trackers = AnnounceList::parse("udp://a.com:80\n\nudp://b.com:80").unwrap();
    assert_eq!(private_with_source.info_hash, build(&mut builder).info_hash);
}

#[test]
fn anonymous_torrents() {
    let (_folder, path) = single_file();
    let mut builder = Builder::new(&path);
    let metainfo = build(&mut builder);
    assert!(metainfo.creator.starts_with("Transmission/"));
    assert!(metainfo.date_created > 1_700_000_000);

    builder.anonymize = true;
    let metainfo = build(&mut builder);
    assert_eq!("", metainfo.creator);
    assert_eq!(0, metainfo.date_created);
}

#[test]
fn piece_sizes() {
    let (_folder, path) = single_file();
    let mut builder = Builder::new(&path);
    for size in [16384, 32768, 65536] {
        assert!(builder.set_piece_size(size));
        let metainfo = build(&mut builder);
        assert_eq!(size, metainfo.block_info.standard_piece_size());
        assert_eq!(
            40_000_u32.div_ceil(size) as usize,
            metainfo.piece_hashes.len()
        );
    }
    for size in [0, 1024, 16383, 40_000] {
        assert!(!is_legal_piece_size(size));
        assert!(!builder.set_piece_size(size));
    }

    const KIB: u64 = 1024;
    for (total, expected) in [
        (0, 16 * KIB),
        (16 * KIB * KIB, 16 * KIB),
        (64 * KIB * KIB, 64 * KIB),
        (1 << 34, 16 * KIB * KIB),
        (1 << 44, 16 * KIB * KIB),
    ] {
        assert_eq!(expected, u64::from(default_piece_size(total)), "{total}");
    }
}

#[test]
fn announce_list_only_with_several_trackers() {
    let (_folder, path) = single_file();
    let mut builder = Builder::new(&path);
    for (text, tiers) in [
        ("udp://a.com:80", None),
        ("udp://a.com:80\n\nudp://b.com:80", Some(2)),
    ] {
        builder.trackers = AnnounceList::parse(text).unwrap();
        build(&mut builder);
        let torrent = benc::parse(&builder.to_bytes()).unwrap();
        let torrent = torrent.as_map().unwrap();
        assert_eq!(Some("udp://a.com:80"), torrent.str("announce"));
        assert_eq!(tiers, torrent.list("announce-list").map(<[_]>::len));
    }
}

fn write(folder: &Path, name: &str, contents: &str) {
    let path = folder.join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

#[test]
fn folders() {
    let folder = tempfile::tempdir().unwrap();
    let top = folder.path().join("top");
    for (name, contents) in [
        ("b.txt", "bb"),
        ("A.txt", "a"),
        ("sub/c.txt", "ccc"),
        (".hidden", "x"),
        ("empty", ""),
    ] {
        write(&top, name, contents);
    }

    let mut builder = Builder::new(&top);
    let files: Vec<_> = builder.files().iter().collect();
    let expected = [
        ("top/A.txt", 1),
        ("top/b.txt", 2),
        ("top/empty", 0),
        ("top/sub/c.txt", 3),
    ];
    assert_eq!(expected[..], files);

    let metainfo = build(&mut builder);
    assert_eq!(
        [tr_crypto::hash::sha1(&[b"abbccc"])],
        metainfo.piece_hashes[..]
    );
}

#[test]
fn keeps_names_that_differ_only_by_case() {
    let folder = tempfile::tempdir().unwrap();
    let top = folder.path().join("top");
    write(&top, "A.txt", "upper");
    write(&top, "a.txt", "lower");
    let on_disk = fs::read_dir(&top).unwrap().count();
    assert_eq!(on_disk, Builder::new(&top).files().len());
}

#[test]
fn reports_problems() {
    let folder = tempfile::tempdir().unwrap();
    assert!(
        Builder::new(&folder.path().join("missing"))
            .files()
            .is_empty()
    );

    write(folder.path(), "empty", "");
    let mut builder = Builder::new(&folder.path().join("empty"));
    let error = builder.hash_pieces(&Progress::default()).unwrap_err();
    assert_eq!("zero-length torrents are not allowed", error.to_string());

    // the file shrinks after it was listed
    let (_folder, path) = single_file();
    let mut builder = Builder::new(&path);
    fs::write(&path, "short").unwrap();
    assert!(builder.hash_pieces(&Progress::default()).is_err());

    let (_folder, path) = single_file();
    let progress = Progress::default();
    progress.cancel();
    assert!(Builder::new(&path).hash_pieces(&progress).is_err());
}
