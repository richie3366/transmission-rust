//! Reads, saves and moves whole files.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use tr_base::types::Timestamp;
use tr_crypto::random;

/// Adds random characters to `prefix` until `create` finds a free name.
pub(crate) fn create_unique<T>(
    prefix: &Path,
    create: impl Fn(&Path) -> io::Result<T>,
) -> io::Result<(PathBuf, T)> {
    const ALPHABET: &[u8; 36] = b"abcdefghijklmnopqrstuvwxyz0123456789";
    const MAX_ATTEMPTS: usize = 100;

    let mut attempts = 0;
    loop {
        let mut path = prefix.as_os_str().to_owned();
        path.push(
            (0..6).map(|_| char::from(ALPHABET[random::below(ALPHABET.len())])).collect::<String>(),
        );
        let path = PathBuf::from(path);
        attempts += 1;
        match create(&path) {
            Err(error)
                if error.kind() == io::ErrorKind::AlreadyExists && attempts < MAX_ATTEMPTS => {}
            result => return result.map(|value| (path, value)),
        }
    }
}

fn append(path: &Path, suffix: &str) -> PathBuf {
    let mut path = path.as_os_str().to_owned();
    path.push(suffix);
    path.into()
}

/// Replaces a file in one step, so a crash or a full disk never leaves half a file.
///
/// Symbolic links are followed, and the file they point to is replaced.
pub fn save(path: &Path, contents: &[u8]) -> io::Result<()> {
    let target = path.canonicalize().unwrap_or_else(|_| path.to_owned());
    let (temporary, mut file) = create_unique(&append(&target, ".tmp."), |path| {
        OpenOptions::new().write(true).create_new(true).open(path)
    })?;
    let result = file.write_all(contents).and_then(|()| {
        drop(file);
        fs::rename(&temporary, &target)
    });
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

fn with_context(error: &io::Error, context: &str) -> io::Error {
    io::Error::new(error.kind(), format!("{context}: {}", tr_base::error_text::describe(error)))
}

/// Moves a file and creates the folders it needs.
///
/// `allow_copy` permits copying when the new path is on another disk.
pub fn move_file(old: &Path, new: &Path, allow_copy: bool) -> io::Result<()> {
    let metadata = fs::metadata(old)
        .map_err(|error| with_context(&error, "Unable to get information on old file"))?;
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Old path does not point to a file.",
        ));
    }
    if let Some(folder) = new.parent() {
        fs::create_dir_all(folder)
            .map_err(|error| with_context(&error, "Unable to create directory for new file"))?;
    }

    match fs::rename(old, new) {
        Ok(()) => return Ok(()),
        Err(error) if !allow_copy => return Err(with_context(&error, "Unable to move file")),
        Err(_) => {}
    }

    copy(old, new).map_err(|error| with_context(&error, "Unable to copy"))?;
    if let Err(error) = fs::remove_file(old) {
        log::error!(
            "Couldn't remove '{}': {}",
            old.display(),
            tr_base::error_text::describe(&error)
        );
    }
    Ok(())
}

/// Copies a file with its modification time.
///
/// Resume data relies on that time to know that a file has not changed.
pub fn copy(old: &Path, new: &Path) -> io::Result<()> {
    fs::copy(old, new)?;
    let modified = fs::metadata(old)?.modified()?;
    // Opening for writing can fail if the original was read-only. The copy is still good.
    if let Ok(file) = OpenOptions::new().write(true).open(new) {
        let _ = file.set_modified(modified);
    }
    Ok(())
}

/// When a file last changed, in whole seconds, as stored in resume data.
#[must_use]
pub fn modified_time(metadata: &fs::Metadata) -> Timestamp {
    metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |time| time.as_secs().cast_signed())
}

/// Opens a file that will be read once from start to end.
pub fn open_sequential(path: &Path) -> io::Result<File> {
    let file = File::open(path)?;
    crate::sys::expect_single_pass(&file);
    Ok(file)
}

/// Fills `buffer` from a position in the file. A file that is too short is an error.
pub fn read_exact_at(file: &File, buffer: &mut [u8], offset: u64) -> io::Result<()> {
    #[cfg(unix)]
    return std::os::unix::fs::FileExt::read_exact_at(file, buffer, offset);
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileExt;
        let mut done = 0;
        while done < buffer.len() {
            match file.seek_read(&mut buffer[done..], offset + done as u64)? {
                0 => return Err(io::ErrorKind::UnexpectedEof.into()),
                len => done += len,
            }
        }
        Ok(())
    }
}

/// Writes all of `buffer` at a position in the file.
pub fn write_all_at(file: &File, buffer: &[u8], offset: u64) -> io::Result<()> {
    #[cfg(unix)]
    return std::os::unix::fs::FileExt::write_all_at(file, buffer, offset);
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileExt;
        let mut done = 0;
        while done < buffer.len() {
            match file.seek_write(&buffer[done..], offset + done as u64)? {
                0 => return Err(io::ErrorKind::WriteZero.into()),
                len => done += len,
            }
        }
        Ok(())
    }
}
