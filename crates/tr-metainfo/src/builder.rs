//! Creates torrent files.

use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use tr_base::block_info::{BLOCK_SIZE, BlockInfo};
use tr_base::types::PieceIndex;
use tr_base::version::long_version;
use tr_crypto::hash::Sha1;
use tr_variant::{Map, Variant, benc};

use crate::files::TorrentFiles;
use crate::trackers::AnnounceList;

/// Describes a new torrent. Set the public fields, call [`Self::hash_pieces`], then
/// [`Self::to_bytes`].
#[derive(Debug, Default)]
pub struct Builder {
    /// The last part of the path given to [`Self::new`].
    name: String,
    /// Where each file is on disk, in the same order as `files`.
    sources: Vec<PathBuf>,
    files: TorrentFiles,
    block_info: BlockInfo,
    piece_hashes: Vec<u8>,

    pub trackers: AnnounceList,
    pub webseeds: Vec<String>,
    pub comment: String,
    pub source: String,
    pub is_private: bool,
    /// Leaves out the date and the name of this program.
    pub anonymize: bool,
}

/// Lets another thread follow or stop [`Builder::hash_pieces`].
#[derive(Debug, Default)]
pub struct Progress {
    piece: AtomicU32,
    is_cancelled: AtomicBool,
}

impl Progress {
    /// The piece being read.
    #[must_use]
    pub fn piece(&self) -> PieceIndex {
        self.piece.load(Ordering::Relaxed)
    }

    pub fn cancel(&self) {
        self.is_cancelled.store(true, Ordering::Relaxed);
    }
}

/// Lists every file at or below `path`. Hidden files are skipped, except `path` itself.
fn find_files(path: &Path, name: &str, found: &mut Vec<(String, PathBuf, u64)>) {
    let result = fs::metadata(path).and_then(|metadata| {
        if metadata.is_file() {
            found.push((name.to_owned(), path.to_owned(), metadata.len()));
        } else if metadata.is_dir() {
            for entry in fs::read_dir(path)? {
                let entry = entry?;
                let child = entry.file_name().to_string_lossy().into_owned();
                if !child.starts_with('.') {
                    find_files(&entry.path(), &format!("{name}/{child}"), found);
                }
            }
        }
        Ok(())
    });
    if let Err(error) = result {
        log::warn!("Skipping '{}': {error}", path.display());
    }
}

/// Aims for about 1024 pieces, of 16 KiB to 16 MiB each.
#[must_use]
pub fn default_piece_size(total_size: u64) -> u32 {
    let exponent = if total_size > 0 {
        (total_size as f64).log2() - 10.0
    } else {
        0.0
    };
    1 << exponent.clamp(14.0, 24.0).round() as u32
}

/// Whether `size` is a power of two and at least 16 KiB.
#[must_use]
pub fn is_legal_piece_size(size: u32) -> bool {
    size.is_power_of_two() && size >= BLOCK_SIZE
}

impl Builder {
    /// `path` is a single file, or a folder to be shared with everything in it.
    ///
    /// Files that cannot be read are skipped with a warning.
    #[must_use]
    pub fn new(path: &Path) -> Self {
        // Paths such as `.` have no name of their own.
        let path = match path.file_name() {
            Some(_) => path.to_owned(),
            None => path.canonicalize().unwrap_or_else(|_| path.to_owned()),
        };
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();

        let mut found = Vec::new();
        find_files(&path, &name, &mut found);
        // The exact name comes last, so names that differ only by case have a fixed order.
        found.sort_by_cached_key(|(name, _, _)| (name.to_ascii_lowercase(), name.clone()));

        let mut builder = Self {
            name,
            ..Self::default()
        };
        for (name, path, size) in found {
            builder.files.add(name, size);
            builder.sources.push(path);
        }
        let total_size = builder.files.total_size();
        builder.block_info = BlockInfo::new(total_size, default_piece_size(total_size));
        builder
    }

    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    #[must_use]
    pub fn files(&self) -> &TorrentFiles {
        &self.files
    }

    #[must_use]
    pub fn block_info(&self) -> &BlockInfo {
        &self.block_info
    }

    /// Returns whether the size is legal. If not, nothing changes.
    pub fn set_piece_size(&mut self, size: u32) -> bool {
        let is_legal = is_legal_piece_size(size);
        if is_legal {
            self.block_info = BlockInfo::new(self.files.total_size(), size);
            self.piece_hashes.clear();
        }
        is_legal
    }

    /// Reads and hashes every file. This can take a long time.
    pub fn hash_pieces(&mut self, progress: &Progress) -> io::Result<()> {
        if self.files.total_size() == 0 {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "zero-length torrents are not allowed",
            ));
        }

        let mut hashes = Vec::new();
        let mut hasher = Sha1::new();
        let mut piece = 0;
        let mut left_in_piece = u64::from(self.block_info.piece_size(piece));
        let mut buffer = vec![0; 256 * 1024];

        for (path, (_, size)) in self.sources.iter().zip(self.files.iter()) {
            let mut file = File::open(path)?;
            let mut left_in_file = size;
            while left_in_file > 0 {
                if progress.is_cancelled.load(Ordering::Relaxed) {
                    return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
                }

                let len = left_in_file.min(left_in_piece).min(buffer.len() as u64) as usize;
                file.read_exact(&mut buffer[..len])?;
                hasher.update(&buffer[..len]);
                left_in_file -= len as u64;
                left_in_piece -= len as u64;
                if left_in_piece == 0 {
                    hashes.extend(std::mem::take(&mut hasher).finish());
                    piece += 1;
                    left_in_piece = u64::from(self.block_info.piece_size(piece));
                    progress.piece.store(piece, Ordering::Relaxed);
                }
            }
        }
        self.piece_hashes = hashes;
        Ok(())
    }

    /// Encodes the torrent file. The pieces must have been hashed.
    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut top = Map::new();
        self.trackers.write_to(&mut top);
        if !self.webseeds.is_empty() {
            top.insert("url-list", self.webseeds.clone());
        }
        if !self.comment.is_empty() {
            top.insert("comment", self.comment.as_str());
        }
        if !self.anonymize {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default();
            top.insert("created by", format!("Transmission/{}", long_version()));
            top.insert("creation date", now.as_secs());
        }
        top.insert("encoding", "UTF-8");
        top.insert("info", self.info());
        benc::to_bytes(&top.into())
    }

    fn info(&self) -> Map {
        let mut info = Map::new();
        if self.files.len() == 1 && !self.files.path(0).contains('/') {
            info.insert("length", self.files.size(0));
        } else {
            let files = self.files.iter().map(|(path, size)| {
                let mut file = Map::new();
                file.insert("length", size);
                file.insert("path", path.split('/').skip(1).collect::<Vec<_>>());
                Variant::from(file)
            });
            info.insert("files", Variant::List(files.collect()));
        }
        info.insert("name", self.name.as_str());
        info.insert("piece length", self.block_info.standard_piece_size());
        info.insert("pieces", self.piece_hashes.as_slice());
        if self.is_private {
            info.insert("private", 1);
        }
        if !self.source.is_empty() {
            info.insert("source", self.source.as_str());
        }
        info
    }
}
