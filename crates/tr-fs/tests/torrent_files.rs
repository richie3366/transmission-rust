#![allow(clippy::unwrap_used)]

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::Path;

use tempfile::TempDir;
use tr_fs::torrent_files::{find, has_any_local_data, move_files, remove_files};
use tr_metainfo::TorrentFiles;

fn album() -> TorrentFiles {
    let mut files = TorrentFiles::new();
    for path in ["album/01.mp3", "album/02.mp3", "album/art/front.jpg", "album/art/old/back.jpg"] {
        files.add(path, 5);
    }
    files
}

fn single() -> TorrentFiles {
    let mut files = TorrentFiles::new();
    files.add("ubuntu.iso", 5);
    files
}

fn write(folder: &Path, path: &str) {
    let path = folder.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, "hello").unwrap();
}

fn create(folder: &Path, files: &TorrentFiles) {
    files.iter().for_each(|(path, _)| write(folder, path));
}

/// Every file and folder below `folder`.
fn tree(folder: &Path) -> BTreeSet<String> {
    fn walk(folder: &Path, base: &Path, out: &mut BTreeSet<String>) {
        for entry in fs::read_dir(folder).unwrap() {
            let path = entry.unwrap().path();
            out.insert(path.strip_prefix(base).unwrap().to_str().unwrap().replace('\\', "/"));
            if path.is_dir() {
                walk(&path, base, out);
            }
        }
    }
    let mut out = BTreeSet::new();
    walk(folder, folder, &mut out);
    out
}

fn set(paths: &[&str]) -> BTreeSet<String> {
    paths.iter().map(ToString::to_string).collect()
}

fn delete(path: &Path) -> io::Result<()> {
    if path.is_dir() { fs::remove_dir(path) } else { fs::remove_file(path) }
}

#[test]
fn finds_files_in_several_folders() {
    let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let files = album();
    write(a.path(), "album/01.mp3");
    write(a.path(), "album/02.mp3.part");

    for folders in [[a.path(), b.path()], [b.path(), a.path()]] {
        let found = find(&files, 0, &folders).unwrap();
        assert_eq!("album/01.mp3", found.subpath);
        assert_eq!(a.path(), found.folder);
        assert_eq!(a.path().join("album/01.mp3"), found.path);
        assert_eq!(5, found.metadata.len());
        assert_eq!("album/02.mp3.part", find(&files, 1, &folders).unwrap().subpath);
        assert!(find(&files, 2, &folders).is_none());
        assert!(has_any_local_data(&files, &folders));
    }
    assert!(!has_any_local_data(&files, &[b.path()]));
    assert!(!has_any_local_data(&files, &[]));

    // the complete file is preferred
    write(a.path(), "album/02.mp3");
    assert_eq!("album/02.mp3", find(&files, 1, &[a.path()]).unwrap().subpath);
}

#[test]
fn moves_all_files() {
    let (old, new) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let files = album();
    create(old.path(), &files);
    fs::rename(old.path().join("album/02.mp3"), old.path().join("album/02.mp3.part")).unwrap();
    fs::remove_file(old.path().join("album/art/front.jpg")).unwrap();
    let expected = tree(old.path());

    move_files(&files, "album", old.path(), old.path()).unwrap();
    assert_eq!(expected, tree(old.path()), "moving to the same place does nothing");

    let target = new.path().join("deep/target");
    move_files(&files, "album", old.path(), &target).unwrap();
    assert_eq!(expected, tree(&target));
    assert_eq!(set(&[]), tree(old.path()));
}

#[test]
fn moving_leaves_other_files() {
    let (old, new) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    create(old.path(), &album());
    write(old.path(), "album/notes.txt");
    move_files(&album(), "album", old.path(), new.path()).unwrap();
    assert_eq!(set(&["album", "album/notes.txt"]), tree(old.path()));
}

struct Case {
    files: TorrentFiles,
    extra: &'static [&'static str],
    left: &'static [&'static str],
}

#[test]
fn removes_only_the_torrent() {
    let cases = [
        Case { files: single(), extra: &[], left: &[] },
        Case { files: album(), extra: &[], left: &[] },
        // files that systems create are removed with their folder
        Case { files: album(), extra: &["album/.DS_Store", "album/art/Thumbs.db"], left: &[] },
        // but not next to it
        Case {
            files: album(),
            extra: &[".DS_Store", "passwords.txt"],
            left: &[".DS_Store", "passwords.txt"],
        },
        // and never files of the user
        Case {
            files: album(),
            extra: &["album/passwords.txt"],
            left: &["album", "album/passwords.txt"],
        },
        Case {
            files: single(),
            extra: &["other/ubuntu.iso", "ubuntu.iso.torrent"],
            left: &["other", "other/ubuntu.iso", "ubuntu.iso.torrent"],
        },
    ];
    for case in cases {
        let folder = tempfile::tempdir().unwrap();
        create(folder.path(), &case.files);
        case.extra.iter().for_each(|path| write(folder.path(), path));
        // names come from the network, so they can be anything
        for name in ["album", "../..", "a/b", ""] {
            remove_files(&case.files, name, folder.path(), delete).unwrap();
        }
        assert_eq!(set(case.left), tree(folder.path()), "{:?}", case.extra);
    }
}

#[test]
fn trash_keeps_folders_together() {
    let folder = tempfile::tempdir().unwrap();
    let trash: TempDir = tempfile::tempdir().unwrap();
    create(folder.path(), &album());
    let expected = tree(folder.path());
    remove_files(&album(), "album", folder.path(), |path| {
        fs::rename(path, trash.path().join(path.file_name().unwrap()))
    })
    .unwrap();
    assert_eq!(expected, tree(trash.path()));
    assert_eq!(set(&[]), tree(folder.path()));
}

#[test]
fn missing_folders_are_not_an_error() {
    let folder = tempfile::tempdir().unwrap();
    let missing = folder.path().join("missing");
    remove_files(&album(), "album", &missing, delete).unwrap();
    assert!(!missing.exists());
}
