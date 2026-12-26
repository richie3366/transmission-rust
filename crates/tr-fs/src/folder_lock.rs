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
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let file = options.open(folder.join(LOCK_FILE)).ok()?;
        crate::sys::try_lock(&file).ok()?;
        Some(Self { _file: file })
    }
}
