#![allow(clippy::unwrap_used)]

use std::fs;
use std::path::Path;
use std::time::{Duration, SystemTime};

use tr_base::types::FilePreallocation::{self, Full, None as NoPreallocation, Sparse};
use tr_fs::file::{
    copy, modified_time, move_file, open_sequential, read_exact_at, save, write_all_at,
};
use tr_fs::folder_lock::FolderLock;
use tr_fs::open_files::{OpenFiles, OpenRequest};

#[test]
fn saves_files() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("file.txt");
    for contents in ["first", "second, longer", ""] {
        save(&path, contents.as_bytes()).unwrap();
        assert_eq!(contents, fs::read_to_string(&path).unwrap());
    }
    assert_eq!(1, fs::read_dir(folder.path()).unwrap().count(), "no temporary files are left");
    assert!(save(Path::new("/this/path/does/not/exist/foo.txt"), b"x").is_err());

    // replacing a folder fails, and cleans up
    let blocked = folder.path().join("folder");
    fs::create_dir(&blocked).unwrap();
    assert!(save(&blocked, b"x").is_err());
    assert_eq!(2, fs::read_dir(folder.path()).unwrap().count());
}

#[cfg(unix)]
#[test]
fn saving_follows_links_and_the_umask() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let folder = tempfile::tempdir().unwrap();
    let (target, link) = (folder.path().join("target"), folder.path().join("link"));
    fs::write(&target, "old").unwrap();
    symlink(&target, &link).unwrap();
    save(&link, b"new").unwrap();
    assert_eq!("new", fs::read_to_string(&target).unwrap());
    assert!(link.symlink_metadata().unwrap().is_symlink());

    // the same permissions as any other new file
    let plain = folder.path().join("plain");
    fs::write(&plain, "").unwrap();
    let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode();
    assert_eq!(mode(&plain), mode(&target));
}

#[test]
fn moves_files() {
    let folder = tempfile::tempdir().unwrap();
    let (old, new) = (folder.path().join("old"), folder.path().join("a/b/new"));
    fs::write(&old, "data").unwrap();
    move_file(&old, &new, false).unwrap();
    assert!(!old.exists());
    assert_eq!("data", fs::read_to_string(&new).unwrap());

    let error = move_file(&old, &new, true).unwrap_err().to_string();
    assert!(error.starts_with("Unable to get information on old file: "), "{error}");
    let error = move_file(folder.path(), &new, true).unwrap_err().to_string();
    assert_eq!("Old path does not point to a file.", error);
}

#[test]
fn copies_keep_the_modification_time() {
    let folder = tempfile::tempdir().unwrap();
    let (old, new) = (folder.path().join("old"), folder.path().join("new"));
    let contents: Vec<u8> = (0..3_000_000_u32).map(|i| (i % 251) as u8).collect();
    fs::write(&old, &contents).unwrap();
    let time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_500_000_000);
    fs::File::options().write(true).open(&old).unwrap().set_modified(time).unwrap();

    copy(&old, &new).unwrap();
    assert_eq!(contents, fs::read(&new).unwrap());
    assert_eq!(1_500_000_000, modified_time(&fs::metadata(&new).unwrap()));
}

#[test]
fn reads_and_writes_at_positions() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("file");
    let file = fs::File::options().read(true).write(true).create_new(true).open(&path).unwrap();
    write_all_at(&file, b"world", 6).unwrap();
    write_all_at(&file, b"hello ", 0).unwrap();
    let mut buffer = [0; 5];
    read_exact_at(&file, &mut buffer, 4).unwrap();
    assert_eq!(b"o wor", &buffer);
    assert!(read_exact_at(&file, &mut buffer, 8).is_err(), "a short file is an error");
    assert!(open_sequential(&path).is_ok());
}

#[test]
fn folder_lock() {
    let folder = tempfile::tempdir().unwrap();
    let held = FolderLock::acquire(folder.path()).unwrap();
    // closing the file of a failed attempt must not release the lock
    assert!(FolderLock::acquire(folder.path()).is_none());
    assert!(FolderLock::acquire(folder.path()).is_none());

    let other = tempfile::tempdir().unwrap();
    assert!(FolderLock::acquire(other.path()).is_some());
    assert!(FolderLock::acquire(&folder.path().join("missing")).is_none());

    drop(held);
    assert!(FolderLock::acquire(folder.path()).is_some());
}

fn request(
    path: &Path,
    writable: bool,
    preallocation: FilePreallocation,
    size: u64,
) -> OpenRequest<'_> {
    OpenRequest { path, writable, preallocation, size }
}

#[test]
fn open_files_are_reused() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("file");
    fs::write(&path, "Hello, World!\n").unwrap();
    let pool = OpenFiles::new();
    assert!(pool.get(0, 0, false).is_none());

    let file = pool.open(0, 0, &request(&path, false, Full, 14)).unwrap();
    let mut buffer = [0; 5];
    read_exact_at(&file, &mut buffer, 0).unwrap();
    assert_eq!(b"Hello", &buffer);
    assert!(write_all_at(&file, b"x", 0).is_err(), "it was opened for reading");
    assert!(pool.get(0, 0, false).is_some());
    assert!(pool.get(0, 0, true).is_none());

    // asking for write access opens it again
    let file = pool.open(0, 0, &request(&path, true, Full, 14)).unwrap();
    write_all_at(&file, b"J", 0).unwrap();
    assert!(pool.get(0, 0, true).is_some());
    assert!(pool.get(0, 0, false).is_some());
    assert_eq!("Jello, World!\n", fs::read_to_string(&path).unwrap());

    pool.close_file(0, 0);
    assert!(pool.get(0, 0, false).is_none());
}

#[test]
fn creates_and_preallocates_files() {
    let folder = tempfile::tempdir().unwrap();
    let pool = OpenFiles::new();
    for (i, (mode, expected)) in
        [(NoPreallocation, 0), (Sparse, 300_000), (Full, 300_000)].into_iter().enumerate()
    {
        let path = folder.path().join(format!("{i}/sub/file"));
        assert!(pool.open(0, i, &request(&path, false, mode, 300_000)).is_err());
        assert!(!path.exists(), "reading does not create files");
        pool.open(0, i, &request(&path, true, mode, 300_000)).unwrap();
        assert_eq!(expected, fs::metadata(&path).unwrap().len(), "{mode:?}");
        assert!(fs::read(&path).unwrap().iter().all(|byte| *byte == 0));
    }
}

#[test]
fn existing_files_are_only_shortened() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("file");
    fs::write(&path, "0123456789").unwrap();
    let pool = OpenFiles::new();
    pool.open(0, 0, &request(&path, true, Full, 20)).unwrap();
    assert_eq!("0123456789", fs::read_to_string(&path).unwrap());
    pool.close_all();
    pool.open(0, 0, &request(&path, false, Full, 4)).unwrap();
    assert_eq!("0123", fs::read_to_string(&path).unwrap());
}

#[test]
fn closes_the_files_of_one_torrent() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("file");
    fs::write(&path, "x").unwrap();
    let pool = OpenFiles::new();
    for (torrent, file) in [(1, 1), (1, 3), (2, 1)] {
        pool.open(torrent, file, &request(&path, false, Full, 1)).unwrap();
    }
    pool.close_torrent(1);
    assert!(pool.get(1, 1, false).is_none());
    assert!(pool.get(1, 3, false).is_none());
    assert!(pool.get(2, 1, false).is_some());
}

#[test]
fn closes_the_least_recently_used_file() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("file");
    fs::write(&path, "x").unwrap();
    let pool = OpenFiles::new();
    for file in 0..100 {
        pool.open(0, file, &request(&path, false, Full, 1)).unwrap();
        assert!(pool.get(0, 0, false).is_some(), "file 0 is used all the time");
    }
    let open: Vec<_> = (0..100).filter(|file| pool.get(0, *file, false).is_some()).collect();
    assert_eq!([0].into_iter().chain(69..100).collect::<Vec<_>>(), open);
}

#[test]
#[cfg(unix)]
fn many_files_can_be_open() {
    tr_fs::platform::raise_open_file_limit();
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("file");
    fs::write(&path, "x").unwrap();
    let open: Result<Vec<_>, _> = (0..3000).map(|_| fs::File::open(&path)).collect();
    assert_eq!(open.unwrap().len(), 3000);
}
