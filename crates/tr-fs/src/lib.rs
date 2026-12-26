//! Files, folders, locks, watch folders and child processes.

pub mod file;
pub mod folder_lock;
pub mod open_files;
pub mod platform;
pub mod subprocess;
mod sys;
pub mod torrent_files;
pub mod watch_dir;
