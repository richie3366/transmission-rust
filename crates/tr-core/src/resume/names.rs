//! Restores the names of a torrent's files.
//!
//! The saved list has one name for each file, by its position. Some versions of Transmission left
//! out files without contents when they saved it, and did not when they read it. Then every later
//! file has the name of another one, and the last names appear twice. A check would find that all
//! contents are wrong, and the download would overwrite good files with those of others.

use tr_metainfo::files::TorrentFiles;

use crate::torrent::Torrent;

fn root(path: &str) -> &str {
    path.split('/').next().unwrap_or(path)
}

/// Assigns the names by position. Files without a name keep theirs.
fn by_position(files: &TorrentFiles, names: &[Option<&str>]) -> TorrentFiles {
    let mut files = files.clone();
    for (file, name) in names.iter().enumerate().take(files.len()) {
        if let Some(name) = name {
            files.set_path(file, *name);
        }
    }
    files
}

/// Assigns the names only to files with contents.
fn without_empty_files(files: &TorrentFiles, names: &[Option<&str>]) -> TorrentFiles {
    let mut result = files.clone();
    // The user may have renamed the folder that all files are in.
    if let Some(new_root) = names.iter().flatten().next().map(|name| root(name)) {
        for file in 0..files.len() {
            let path = files.path(file);
            result.set_path(file, format!("{new_root}{}", &path[root(path).len()..]));
        }
    }
    let with_contents = (0..files.len()).filter(|file| files.size(*file) > 0);
    for (file, name) in with_contents.zip(names) {
        if let Some(name) = name {
            result.set_path(file, *name);
        }
    }
    result
}

/// Gives the files of a torrent their saved names.
///
/// If the list is damaged, the names that fit the files on disk best are used. This can be the
/// damaged list, if files were already saved under wrong names. See
/// [`Torrent::has_mixed_up_names`].
pub fn restore(torrent: &mut Torrent, names: &[Option<&str>]) {
    let original = &torrent.meta().files;
    let saved = by_position(original, names);
    if saved.is_consistent() {
        torrent.meta_mut().files = saved;
        return;
    }
    let count = |files: &TorrentFiles| torrent.count_files_with_right_size(files);
    let mut best = (count(&saved), saved);
    for files in [original.clone(), without_empty_files(original, names)] {
        let count = count(&files);
        // The last one keeps names that the user has chosen, so it wins if both are equal.
        if files.is_consistent() && count >= best.0 {
            best = (count, files);
        }
    }
    let files = best.1;
    if files.is_consistent() {
        log::warn!("{}: Repaired the saved list of file names", torrent.name());
    } else {
        log::error!("{}: The names of its files are mixed up", torrent.name());
    }
    torrent.meta_mut().files = files;
}
