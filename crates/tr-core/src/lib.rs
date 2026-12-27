//! Torrents, their saved state, and the session that runs them.

pub mod alt_speeds;
pub mod completion;
mod disk;
pub mod groups;
pub mod handle;
pub mod queue;
pub mod resume;
pub mod session;
pub mod settings;
pub mod shared;
pub mod stats;
pub mod storage;
pub mod torrent;
pub mod verify;

use std::io;
use std::path::Path;

use tr_variant::{Variant, api_compat, json};

/// Reads a JSON file from the configuration folder. Keys are converted to the current style.
fn read_json(path: &Path) -> Option<Variant> {
    let contents = std::fs::read(path)
        .inspect_err(|error| {
            if error.kind() != io::ErrorKind::NotFound {
                log::error!("Couldn't read '{}': {error}", path.display());
            }
        })
        .ok()?;
    let mut value = json::parse(&contents)
        .inspect_err(|error| log::error!("Couldn't parse '{}': {error}", path.display()))
        .ok()?;
    api_compat::convert_incoming(&mut value);
    Some(value)
}

/// Writes a JSON file to the configuration folder, in the style that older versions can read.
fn write_json(path: &Path, mut value: Variant) {
    api_compat::convert_outgoing(&mut value);
    if let Err(error) = tr_fs::file::save(path, &json::to_pretty(&value)) {
        log::error!("Couldn't save '{}': {error}", path.display());
    }
}
