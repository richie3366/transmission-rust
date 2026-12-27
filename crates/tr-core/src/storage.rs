//! The files of a torrent on disk.

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use tr_base::block_info::BlockInfo;
use tr_base::error_text::describe;
use tr_base::file_piece_map::{FilePieceMap, FilesWanted};
use tr_base::types::{
    ByteIndex, FileIndex, FilePreallocation, PieceIndex, Sha1Digest, Timestamp, TorrentId,
};
use tr_crypto::hash::Sha1;
use tr_fs::file::{modified_time, read_exact_at, write_all_at};
use tr_fs::open_files::{OpenFiles, OpenRequest};
use tr_fs::torrent_files::{self, FoundFile};
use tr_metainfo::TorrentFiles;
use tr_metainfo::files::PARTIAL_FILE_SUFFIX;

/// How to open the files of a torrent.
#[derive(Clone, Copy, Debug)]
pub struct FileOptions {
    pub preallocation: FilePreallocation,
    /// Whether incomplete files get a suffix.
    pub marks_partial_files: bool,
}

/// What is needed to use the files of a torrent, without the torrent itself. This is for other
/// threads. It does not notice when the files are moved or renamed.
pub struct Storage {
    pub torrent: TorrentId,
    pub block_info: BlockInfo,
    pub piece_hashes: Arc<[Sha1Digest]>,
    pub files: TorrentFiles,
    pub map: FilePieceMap,
    pub wanted: FilesWanted,
    /// Where files may be, the best place first.
    pub folders: Vec<PathBuf>,
    /// Where new files go.
    pub current_dir: PathBuf,
}

impl Storage {
    fn find_file(&self, file: FileIndex) -> Option<FoundFile> {
        let folders: Vec<_> = self.folders.iter().map(PathBuf::as_path).collect();
        torrent_files::find(&self.files, file, &folders)
    }

    /// When a file was last changed. Zero if it does not exist.
    #[must_use]
    pub fn time_of(&self, file: FileIndex) -> Timestamp {
        self.find_file(file).map_or(0, |found| modified_time(&found.metadata))
    }

    #[must_use]
    pub fn file_times(&self) -> Vec<Timestamp> {
        (0..self.files.len()).map(|file| self.time_of(file)).collect()
    }

    #[must_use]
    pub fn has_any_file(&self) -> bool {
        (0..self.files.len()).any(|file| self.find_file(file).is_some())
    }

    /// Gives a file the suffix for incomplete files, or removes it.
    pub fn update_file_name(&self, file: FileIndex, is_complete: bool, options: FileOptions) {
        let Some(found) = self.find_file(file) else {
            return;
        };
        let suffix =
            if options.marks_partial_files && !is_complete { PARTIAL_FILE_SUFFIX } else { "" };
        let path = found.folder.join(format!("{}{suffix}", self.files.path(file)));
        if found.path == path || torrent_files::is_same_path(&found.path, &path) {
            return;
        }
        if let Err(error) = std::fs::rename(&found.path, &path) {
            log::error!(
                "Couldn't move '{}' to '{}': {}",
                found.path.display(),
                path.display(),
                describe(&error)
            );
        }
    }

    /// Creates the wanted files that have no contents, because no block will do it.
    pub fn create_empty_files(&self) {
        for (file, (path, size)) in self.files.iter().enumerate() {
            if size != 0 || !self.wanted.file_wanted(file) || self.find_file(file).is_some() {
                continue;
            }
            let path = self.current_dir.join(path);
            let folder = path.parent().map_or(Ok(()), std::fs::create_dir_all);
            let result = folder.and_then(|()| File::create(&path));
            if let Err(error) = result {
                log::error!("Couldn't create '{}': {}", path.display(), describe(&error));
            }
        }
    }

    /// Whether the files of a new torrent look complete already. This only checks the first piece.
    #[must_use]
    pub fn looks_complete(
        &self,
        added: Timestamp,
        files: &OpenFiles,
        options: FileOptions,
    ) -> bool {
        let is_complete = |file| {
            self.find_file(file).is_some_and(|found| {
                !found.path.to_string_lossy().ends_with(PARTIAL_FILE_SUFFIX)
                    && found.metadata.len() == self.files.size(file)
                    // A file that was changed since may be a download of another program.
                    && modified_time(&found.metadata) < added
            })
        };
        !self.files.is_empty()
            && (0..self.files.len()).all(is_complete)
            && self.check_piece(0, files, options)
    }

    /// Transfers bytes that may be in several files. `action` gets the file, the offset in it,
    /// and the range of bytes.
    fn for_each_part(
        &self,
        start: ByteIndex,
        len: usize,
        mut action: impl FnMut(FileIndex, u64, std::ops::Range<usize>) -> io::Result<()>,
    ) -> io::Result<()> {
        let (mut file, mut offset) =
            self.map.file_offset(start).ok_or(io::ErrorKind::InvalidInput)?;
        let mut done = 0;
        while done < len {
            if file >= self.files.len() {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            let left = self.files.size(file).saturating_sub(offset);
            let part = usize::try_from(left).map_or(len - done, |left| left.min(len - done));
            if part > 0 {
                action(file, offset, done..done + part)?;
            }
            done += part;
            file += 1;
            offset = 0;
        }
        Ok(())
    }

    /// Also returns whether the file was created.
    fn open_file(
        &self,
        file: FileIndex,
        writable: bool,
        files: &OpenFiles,
        options: FileOptions,
    ) -> io::Result<(Arc<File>, bool)> {
        if let Some(opened) = files.get(self.torrent, file, writable) {
            return Ok((opened, false));
        }
        let found = self.find_file(file).map(|found| found.path);
        let is_new = found.is_none();
        let path = match found {
            Some(path) => path,
            None if writable => {
                let suffix = if options.marks_partial_files { PARTIAL_FILE_SUFFIX } else { "" };
                self.current_dir.join(format!("{}{suffix}", self.files.path(file)))
            }
            None => return Err(io::ErrorKind::NotFound.into()),
        };
        let preallocation = if writable && self.wanted.file_wanted(file) {
            options.preallocation
        } else {
            FilePreallocation::None
        };
        let size = self.files.size(file);
        let request = OpenRequest { path: &path, writable, preallocation, size };
        Ok((files.open(self.torrent, file, &request)?, is_new))
    }

    fn with_path(&self, file: FileIndex, action: &str, error: &io::Error) -> io::Error {
        let path = self.files.path(file);
        io::Error::new(error.kind(), format!("Couldn't {action} '{path}': {}", describe(error)))
    }

    pub fn read(
        &self,
        start: ByteIndex,
        buffer: &mut [u8],
        files: &OpenFiles,
        options: FileOptions,
    ) -> io::Result<()> {
        self.for_each_part(start, buffer.len(), |file, offset, range| {
            self.open_file(file, false, files, options)
                .and_then(|(opened, _)| read_exact_at(&opened, &mut buffer[range], offset))
                .map_err(|error| self.with_path(file, "read", &error))
        })
    }

    /// Writes a block. Returns how many files were created.
    pub fn write(
        &self,
        start: ByteIndex,
        data: &[u8],
        files: &OpenFiles,
        options: FileOptions,
    ) -> io::Result<usize> {
        let mut created = 0;
        self.for_each_part(start, data.len(), |file, offset, range| {
            self.open_file(file, true, files, options)
                .and_then(|(opened, is_new)| {
                    created += usize::from(is_new);
                    write_all_at(&opened, &data[range], offset)
                })
                .map_err(|error| self.with_path(file, "save", &error))
        })?;
        Ok(created)
    }

    /// Whether a piece on disk has the right contents.
    #[must_use]
    pub fn check_piece(&self, piece: PieceIndex, files: &OpenFiles, options: FileOptions) -> bool {
        const PART_LEN: usize = 256 * 1024;
        let Some(expected) = self.piece_hashes.get(piece as usize) else {
            return false;
        };
        let mut hash = Sha1::new();
        let mut span = self.block_info.byte_span_for_piece(piece);
        let mut buffer = vec![0; PART_LEN.min(self.block_info.piece_size(piece) as usize)];
        while !span.is_empty() {
            let left = usize::try_from(span.end - span.start).unwrap_or(usize::MAX);
            let len = left.min(buffer.len());
            let part = &mut buffer[..len];
            if let Err(error) = self.read(span.start, part, files, options) {
                log::debug!("Couldn't check piece {piece}: {error}");
                return false;
            }
            hash.update(part);
            span.start += part.len() as u64;
        }
        hash.finish() == *expected
    }
}

/// A change of the name of a file or folder, relative to the location of the torrent.
#[derive(Clone, Debug)]
pub struct Renaming {
    pub folder: PathBuf,
    pub old: String,
    pub new: String,
}

impl Renaming {
    /// Renames what exists. The torrent has to learn the new names separately.
    pub fn run(&self) -> io::Result<()> {
        for suffix in ["", PARTIAL_FILE_SUFFIX] {
            let old = self.folder.join(format!("{}{suffix}", self.old));
            if old.exists() {
                let new = self.folder.join(format!("{}{suffix}", self.new));
                // Another file with this name stays as it is.
                return if new.exists() { Ok(()) } else { std::fs::rename(old, new) };
            }
        }
        Ok(())
    }
}

/// Moves the files of a torrent from one folder to another.
pub(crate) fn move_files(
    files: &TorrentFiles,
    name: &str,
    old: &Path,
    new: &Path,
) -> io::Result<()> {
    torrent_files::move_files(files, name, old, new).map_err(|error| {
        let (old, new) = (old.display(), new.display());
        let text = format!("Couldn't move '{old}' to '{new}': {}", describe(&error));
        io::Error::new(error.kind(), text)
    })
}
