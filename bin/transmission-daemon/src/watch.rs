//! Adds torrents that appear in the watched folder.

use std::ffi::OsString;
use std::fs;
use std::path::Path;

use tr_base::error_text::describe;
use tr_core::handle::SessionHandle;
use tr_core::session::{AddError, AddOptions, Source};
use tr_fs::watch_dir::{Action, Options, WatchDir};

/// Watches until the result is dropped.
pub fn start(session: SessionHandle, folder: &Path, force_polling: bool) -> WatchDir {
    log::info!("Watching '{}' for new torrent files", folder.display());
    let options = Options { force_polling, ..Options::default() };
    WatchDir::new(folder, options, move |path| on_file(&session, path))
}

fn load(path: &Path) -> Option<Source> {
    let extension = path.extension()?.to_string_lossy().to_lowercase();
    let result = if extension == "torrent" {
        Source::from_file(path)
    } else {
        fs::read_to_string(path)
            .map_err(|error| AddError::Invalid(describe(&error)))
            .and_then(|link| Source::from_magnet(link.trim()))
    };
    // This is normal while the file is still being written.
    result.inspect_err(|error| log::debug!("Couldn't load '{}': {error}", path.display())).ok()
}

fn on_file(session: &SessionHandle, path: &Path) -> Action {
    let extension = path.extension().map(|text| text.to_string_lossy().to_lowercase());
    if !matches!(extension.as_deref(), Some("torrent" | "magnet")) {
        return Action::Done;
    }
    let Some(source) = load(path) else {
        return Action::Retry;
    };
    let result = session.call(move |session| {
        let trashes = session.session_settings().trash_original_torrent_files;
        session.add(source, &AddOptions::default()).map(|_| trashes)
    });
    let name = path.file_name().unwrap_or_default().display();
    match result {
        // The program is about to end.
        Err(_) => {}
        Ok(Err(error)) => log::error!("Couldn't add torrent file '{name}': {error}"),
        Ok(Ok(true)) => {
            log::info!("Removing torrent file '{name}'");
            if let Err(error) = fs::remove_file(path) {
                log::error!("Couldn't remove '{name}': {}", describe(&error));
            }
        }
        Ok(Ok(false)) => {
            let mut added = OsString::from(path);
            added.push(".added");
            if let Err(error) = fs::rename(path, &added) {
                log::error!("Couldn't rename '{name}': {}", describe(&error));
            }
        }
    }
    Action::Done
}
