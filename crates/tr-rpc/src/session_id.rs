//! A random text that clients must repeat with each request.
//!
//! Web pages of others can make a browser send requests to us, but cannot read the answers. So they
//! never learn this text (CSRF).

use std::path::PathBuf;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use tr_crypto::random;
use tr_fs::folder_lock::FolderLock;
use tr_fs::platform::session_id_dir;

const LEN: usize = 48;
const LIFETIME: Duration = Duration::from_secs(60 * 60);

/// One text, with a file that proves that it comes from this computer.
struct Entry {
    id: String,
    path: PathBuf,
    /// Held as long as the text is valid.
    _lock: Option<FolderLock>,
}

impl Entry {
    fn new() -> Self {
        const CHARACTERS: &[u8; 62] =
            b"0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";
        let character = |_| char::from(CHARACTERS[random::below(CHARACTERS.len())]);
        let id: String = (0..LEN).map(character).collect();
        let path = path(&id);
        let lock = FolderLock::acquire_file(&path, 0o644);
        if lock.is_none() {
            log::warn!("Couldn't create '{}'", path.display());
        }
        Self { id, path, _lock: lock }
    }
}

impl Drop for Entry {
    fn drop(&mut self) {
        // It may not exist.
        let _ = std::fs::remove_file(&self.path);
    }
}

fn path(id: &str) -> PathBuf {
    session_id_dir().join(format!("tr_session_id_{id}"))
}

/// The current text. It changes every hour.
#[derive(Default)]
pub struct SessionId {
    current: Option<(Entry, Instant)>,
}

/// All servers of a program use the same text.
static CURRENT: Mutex<SessionId> = Mutex::new(SessionId { current: None });

impl SessionId {
    fn get(&mut self, now: Instant) -> String {
        match &self.current {
            Some((entry, created_at)) if now.duration_since(*created_at) < LIFETIME => {
                entry.id.clone()
            }
            _ => {
                let entry = Entry::new();
                let id = entry.id.clone();
                self.current = Some((entry, now));
                id
            }
        }
    }

    /// Whether a text comes from a program on this computer.
    #[must_use]
    pub fn is_local(id: &str) -> bool {
        // Anything else could name another file.
        if id.is_empty() || !id.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
            return false;
        }
        let path = path(id);
        // The program that has created the file holds its lock.
        path.exists() && FolderLock::acquire_file(&path, 0o644).is_none()
    }
}

pub(crate) fn current() -> String {
    CURRENT.lock().unwrap_or_else(PoisonError::into_inner).get(Instant::now())
}

/// Removes the file. Call this when the program ends.
pub(crate) fn forget() {
    CURRENT.lock().unwrap_or_else(PoisonError::into_inner).current = None;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_change_and_are_recognized() {
        let mut ids = SessionId::default();
        let now = Instant::now();
        let first = ids.get(now);
        assert_eq!(first.len(), LEN);
        assert_eq!(ids.get(now + LIFETIME / 2), first);
        assert!(SessionId::is_local(&first));
        let second = ids.get(now + LIFETIME);
        assert_ne!(second, first);
        assert!(!SessionId::is_local(&first));
        drop(ids);
        assert!(!path(&second).exists());
        assert!(!SessionId::is_local(&second));
        assert!(!SessionId::is_local("../../etc/passwd"));
        assert!(!SessionId::is_local(""));
    }
}
