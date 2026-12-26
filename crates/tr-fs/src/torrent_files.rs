//! Finds, moves and removes the files of a torrent.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs::{self, Metadata};
use std::io;
use std::path::{Path, PathBuf};

use tr_base::error_text::describe;
use tr_base::types::FileIndex;
use tr_metainfo::files::{NameRules, PARTIAL_FILE_SUFFIX, TorrentFiles, sanitize_path};

use crate::file::{create_unique, move_file};

/// A torrent's file on disk.
#[derive(Clone, Debug)]
pub struct FoundFile {
    pub path: PathBuf,
    /// The search folder in which it was found.
    pub folder: PathBuf,
    /// The path inside `folder`, with `.part` if the file is not complete.
    pub subpath: String,
    pub metadata: Metadata,
}

/// Looks for a file in each folder in turn, first by its own name and then with `.part`.
#[must_use]
pub fn find(files: &TorrentFiles, file: FileIndex, folders: &[&Path]) -> Option<FoundFile> {
    let name = files.path(file);
    let partial_name = format!("{name}{PARTIAL_FILE_SUFFIX}");
    folders.iter().find_map(|folder| {
        [name, &partial_name].into_iter().find_map(|subpath| {
            let path = folder.join(subpath);
            let metadata = fs::metadata(&path).ok()?;
            Some(FoundFile {
                path,
                folder: (*folder).to_owned(),
                subpath: subpath.to_owned(),
                metadata,
            })
        })
    })
}

#[must_use]
pub fn has_any_local_data(files: &TorrentFiles, folders: &[&Path]) -> bool {
    (0..files.len()).any(|file| find(files, file, folders).is_some())
}

/// Whether two paths lead to the same file or folder.
#[must_use]
pub fn is_same_path(a: &Path, b: &Path) -> bool {
    matches!((a.canonicalize(), b.canonicalize()), (Ok(a), Ok(b)) if a == b)
}

/// Moves every file that exists, then removes the folders that are left empty.
///
/// `name` is the torrent's name.
pub fn move_files(files: &TorrentFiles, name: &str, old: &Path, new: &Path) -> io::Result<()> {
    if is_same_path(old, new) {
        return Ok(());
    }
    fs::create_dir_all(new)?;

    for file in 0..files.len() {
        if let Some(found) = find(files, file, &[old]) {
            let target = new.join(&found.subpath);
            if !is_same_path(&found.path, &target) {
                move_file(&found.path, &target, true)?;
            }
        }
    }

    // The data is safe by now, so problems with leftover folders are only logged.
    let remove_if_empty = |path: &Path| {
        if is_empty_folder(path)
            && let Err(error) = fs::remove_dir(path)
        {
            log::warn!("Couldn't remove '{}': {}", path.display(), describe(&error));
        }
        Ok(())
    };
    if let Err(error) = remove_files(files, name, old, remove_if_empty) {
        log::warn!("Couldn't clean up '{}': {}", old.display(), describe(&error));
    }
    Ok(())
}

/// Removes the files of a torrent, and nothing that the user added.
///
/// `remove` deletes one file or folder, or moves it to the trash. It is called for whole folders
/// first, so the trash can keep them together. If that fails it is called for each file.
///
/// Folders that end up empty are removed, as are files that systems create on their own.
pub fn remove_files(
    files: &TorrentFiles,
    name: &str,
    folder: &Path,
    mut remove: impl FnMut(&Path) -> io::Result<()>,
) -> io::Result<()> {
    // The folder may be on a disk that is not connected.
    if !folder.exists() {
        return Ok(());
    }

    // Collecting the files in a temporary folder separates them from everything else.
    let name = sanitize_path(name, NameRules::ThisSystem).replace('/', "_");
    let prefix = folder.join(format!("{name}__"));
    let (staging, ()) = create_unique(&prefix, |path| fs::create_dir(path))?;
    let mut result = stage(files, folder, &staging);
    if result.is_ok() {
        let mut leftovers = BTreeSet::new();
        // Joining an empty name gives `folder` itself, which must not be cleaned.
        if !name.is_empty() {
            leftovers.insert(folder.join(&name));
        }
        for path in children(&staging) {
            leftovers.extend(path.file_name().map(|name| folder.join(name)));
        }

        for path in children(&staging) {
            result = remove(&path);
        }
        walk(&staging, &mut |path| {
            if path != staging && path.symlink_metadata().is_ok() {
                result = remove(path);
            }
        });

        for path in leftovers {
            walk(&path, &mut |path| {
                if is_empty_folder(path) {
                    let _ = fs::remove_dir(path);
                } else if is_junk(path) {
                    let _ = fs::remove_file(path);
                }
            });
        }
    }
    let _ = fs::remove_dir(&staging);
    result
}

fn stage(files: &TorrentFiles, folder: &Path, staging: &Path) -> io::Result<()> {
    for file in 0..files.len() {
        if let Some(found) = find(files, file, &[folder]) {
            move_file(&found.path, &staging.join(&found.subpath), false)?;
        }
    }
    Ok(())
}

fn children(folder: &Path) -> Vec<PathBuf> {
    let entries = fs::read_dir(folder).into_iter().flatten();
    entries.filter_map(Result::ok).map(|entry| entry.path()).collect()
}

/// Visits everything below `path` and then `path` itself. Links are not followed.
fn walk(path: &Path, visit: &mut impl FnMut(&Path)) {
    if path.symlink_metadata().is_ok_and(|metadata| metadata.is_dir()) {
        for child in children(path) {
            walk(&child, visit);
        }
    }
    visit(path);
}

fn is_empty_folder(path: &Path) -> bool {
    path.symlink_metadata().is_ok_and(|metadata| metadata.is_dir())
        && fs::read_dir(path).is_ok_and(|mut entries| entries.next().is_none())
}

/// Files that systems create by themselves in any folder.
fn is_junk(path: &Path) -> bool {
    let name = path.file_name().and_then(OsStr::to_str).unwrap_or_default();
    matches!(name, ".DS_Store" | "Thumbs.db" | "desktop.ini")
        || (cfg!(target_os = "macos") && name.starts_with("._"))
}
