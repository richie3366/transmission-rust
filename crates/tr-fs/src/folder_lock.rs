//! Keeps two programs from using one config folder at the same time.

use std::fs::{File, OpenOptions};
use std::path::Path;

/// Every version of Transmission has to agree on this name.
const LOCK_FILE: &str = "lock";

/// Held until dropped. The system releases it if the program crashes.
#[derive(Debug)]
pub struct FolderLock {
    _file: File,
}

impl FolderLock {
    /// `None` if another program holds the lock, or if the lock file cannot be opened.
    #[must_use]
    pub fn acquire(folder: &Path) -> Option<Self> {
        Self::acquire_file(&folder.join(LOCK_FILE), 0o600)
    }

    /// Locks a certain file, which is created with these permissions.
    #[must_use]
    pub fn acquire_file(path: &Path, mode: u32) -> Option<Self> {
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, mode);
        #[cfg(windows)]
        let _ = mode;
        let file = options.open(path).ok()?;
        crate::sys::try_lock(&file).ok()?;
        Some(Self { _file: file })
    }
}
