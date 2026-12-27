//! A pool of open files, so that reading and writing blocks does not reopen them each time.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use tr_base::error_text::describe;
use tr_base::types::{FileIndex, FilePreallocation, TorrentId};

const MAX_OPEN_FILES: usize = 32;

type Key = (TorrentId, FileIndex);

struct Entry {
    file: Arc<File>,
    writable: bool,
    last_used: u64,
}

/// How to open a file that is not in the pool.
#[derive(Clone, Copy, Debug)]
pub struct OpenRequest<'a> {
    pub path: &'a Path,
    /// Also creates the file, and the folders it needs.
    pub writable: bool,
    /// Applies only to files that did not exist.
    pub preallocation: FilePreallocation,
    /// The size the file should have when complete. Longer files are cut.
    pub size: u64,
}

#[derive(Default)]
struct Pool {
    entries: HashMap<Key, Entry>,
    clock: u64,
}

/// Can be used by several threads, as long as each torrent is only used by one at a time.
///
/// A file stays open until it has left the pool and nobody holds it any more.
#[derive(Default)]
pub struct OpenFiles {
    pool: Mutex<Pool>,
}

impl OpenFiles {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> MutexGuard<'_, Pool> {
        self.pool.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Returns a file that is already open.
    pub fn get(&self, torrent: TorrentId, file: FileIndex, writable: bool) -> Option<Arc<File>> {
        let mut pool = self.lock();
        pool.clock += 1;
        let clock = pool.clock;
        let entry = pool.entries.get_mut(&(torrent, file))?;
        if writable && !entry.writable {
            return None;
        }
        entry.last_used = clock;
        Some(Arc::clone(&entry.file))
    }

    /// Returns an open file, opening it first if needed.
    pub fn open(
        &self,
        torrent: TorrentId,
        file: FileIndex,
        request: &OpenRequest<'_>,
    ) -> io::Result<Arc<File>> {
        if let Some(file) = self.get(torrent, file, request.writable) {
            return Ok(file);
        }
        // This closes a read-only file before it is reopened.
        self.close_file(torrent, file);
        // Opening may take long, so others can use the pool meanwhile.
        let (opened, writable) = open(request)?;
        let opened = Arc::new(opened);
        let mut pool = self.lock();
        pool.make_room();
        pool.clock += 1;
        let entry = Entry { file: Arc::clone(&opened), writable, last_used: pool.clock };
        pool.entries.insert((torrent, file), entry);
        Ok(opened)
    }

    pub fn close_file(&self, torrent: TorrentId, file: FileIndex) {
        self.lock().entries.remove(&(torrent, file));
    }

    pub fn close_torrent(&self, torrent: TorrentId) {
        self.lock().entries.retain(|(id, _), _| *id != torrent);
    }

    pub fn close_all(&self) {
        self.lock().entries.clear();
    }
}

impl Pool {
    fn make_room(&mut self) {
        while self.entries.len() >= MAX_OPEN_FILES {
            let oldest = self.entries.iter().min_by_key(|(_, entry)| entry.last_used);
            let Some(key) = oldest.map(|(key, _)| *key) else {
                return;
            };
            self.entries.remove(&key);
        }
    }
}

/// Also returns whether the file can be written to.
fn open(request: &OpenRequest<'_>) -> io::Result<(File, bool)> {
    let OpenRequest { path, writable, preallocation, size } = *request;
    if writable && let Some(folder) = path.parent() {
        fs::create_dir_all(folder)?;
    }

    // A torrent that was updated can list a file with a smaller size than before.
    let old_size =
        fs::metadata(path).ok().filter(fs::Metadata::is_file).map(|metadata| metadata.len());
    let is_too_long = old_size.is_some_and(|old_size| old_size > size);
    let writable = writable || is_too_long;

    let file = OpenOptions::new().read(true).write(writable).create(writable).open(path)?;
    if writable && old_size.is_none() {
        preallocate(&file, size, preallocation)?;
    }
    if is_too_long {
        file.set_len(size)?;
    }
    Ok((file, writable))
}

fn preallocate(mut file: &File, size: u64, mode: FilePreallocation) -> io::Result<()> {
    if size == 0 || mode == FilePreallocation::None {
        return Ok(());
    }

    let is_disk_full = |error: &io::Error| error.kind() == io::ErrorKind::StorageFull;
    let mut result = crate::sys::preallocate_fast(file, size);
    if mode == FilePreallocation::Full && !matches!(&result, Err(error) if is_disk_full(error)) {
        result = result.or_else(|_| crate::sys::preallocate_full(file, size));
    }
    let Err(error) = result else { return Ok(()) };
    if is_disk_full(&error) {
        return Err(error);
    }

    log::debug!("Preallocation failed, using the fallback: {}", describe(&error));
    if mode == FilePreallocation::Sparse {
        return file.set_len(size);
    }
    let zeros = [0; 64 * 1024];
    let mut left = size;
    while left > 0 {
        let len = left.min(zeros.len() as u64);
        file.write_all(&zeros[..len as usize])?;
        left -= len;
    }
    Ok(())
}
