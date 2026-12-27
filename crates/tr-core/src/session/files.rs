//! The files of torrents: what happens before and after the disk has done its work.

use std::io;
use std::path::{Path, PathBuf};

use tr_base::error_text::describe;
use tr_base::types::{BlockIndex, Completeness, FileIndex, PieceIndex, Timestamp, TorrentId};
use tr_fs::torrent_files;
use tr_peer::messages::BlockRequest;
use tr_peer::swarm::{CheckedPiece, LinkId};

use super::{Notification, Session};
use crate::resume;
use crate::shared::{Folders, unix_time};
use crate::storage::move_files;
use crate::torrent::{Problem, VerifyState};

/// The result of storing a block.
pub(crate) struct Stored {
    /// How many files were created for it.
    pub created: usize,
    /// The pieces that it has completed, and whether they are good.
    pub checked: Vec<(PieceIndex, bool)>,
}

impl Session {
    // --- Results from the disk

    pub(crate) fn on_block_stored(
        &mut self,
        id: TorrentId,
        block: BlockIndex,
        len: usize,
        result: io::Result<Stored>,
    ) {
        self.core.shared.disk.waiting_bytes -= len;
        let Some(torrent) = self.torrent_mut(id) else {
            return;
        };
        let Stored { created, checked } = match result {
            Ok(stored) => stored,
            Err(error) => {
                torrent.on_storing_failed(block);
                // The first error is most likely the reason for all others.
                if !torrent.problem.is_local() {
                    log::error!("{}: {error}", torrent.name());
                    torrent.problem = Problem::Local(error.to_string());
                }
                if torrent.is_running {
                    self.stop(id);
                }
                return;
            }
        };
        let completed = torrent.on_block_stored(block, &checked);
        for _ in 0..created {
            self.core.shared.stats.add_file();
        }
        let pieces: Vec<_> =
            checked.iter().map(|&(piece, is_good)| CheckedPiece { piece, is_good }).collect();
        self.with_peers(id, |swarm, cx| swarm.on_block_stored(&pieces, cx));
        if !completed.is_empty() {
            self.finish_files(id, completed);
        } else if pieces.iter().any(|piece| piece.is_good) {
            self.check_completeness(id);
        }
    }

    /// Gives complete files their final names.
    fn finish_files(&mut self, id: TorrentId, completed: Vec<FileIndex>) {
        let options = self.core.shared.file_options();
        let Some(torrent) = self.torrent_mut(id) else {
            return;
        };
        torrent.pending_files += 1;
        let (storage, info_hash) = (torrent.storage(), torrent.info_hash());
        self.core.shared.disk.run(
            info_hash,
            move |files| {
                let finish = |file| {
                    // It is only read from now on.
                    files.close_file(id, file);
                    storage.update_file_name(file, true, options);
                    (file, storage.time_of(file))
                };
                completed.into_iter().map(finish).collect::<Vec<_>>()
            },
            move |session, times: Vec<(FileIndex, Timestamp)>| {
                if let Some(torrent) = session.torrent_mut(id) {
                    torrent.pending_files -= 1;
                    torrent.on_files_completed(&times);
                    session.check_completeness(id);
                }
            },
        );
    }

    pub(crate) fn on_piece_checked(&mut self, id: TorrentId, piece: PieceIndex, is_good: bool) {
        if let Some(torrent) = self.torrent_mut(id) {
            torrent.on_piece_checked(piece, is_good);
            if !is_good {
                torrent.problem =
                    Problem::Local(format!("Please Verify Local Data! Piece #{piece} is corrupt."));
            }
        }
    }

    pub(crate) fn on_block_read(
        &mut self,
        id: TorrentId,
        link: LinkId,
        request: BlockRequest,
        result: io::Result<Vec<u8>>,
    ) {
        let Some(torrent) = self.torrent_mut(id) else {
            return;
        };
        let data = match result {
            // The check of the piece was done before this.
            Ok(data) => torrent.checked_pieces().test(request.piece as usize).then_some(data),
            Err(error) => {
                // Peers ask for many blocks of the same file, so this is only logged once.
                if !torrent.problem.is_local() {
                    log::error!("{}: {error}", torrent.name());
                    torrent.problem = Problem::Local(error.to_string());
                }
                None
            }
        };
        self.peers.on_block_read(id, link, request, data.as_deref(), &mut self.core);
    }

    /// Closes the files of a torrent after all work with them is done.
    pub(super) fn close_files(&mut self, id: TorrentId) {
        if let Some(info_hash) = self.torrent(id).map(super::Torrent::info_hash) {
            self.core.shared.disk.run(info_hash, move |files| files.close_torrent(id), |_, ()| {});
        }
    }

    // --- Moving and renaming

    fn is_moving(&self, id: TorrentId) -> bool {
        self.torrent(id).is_some_and(|torrent| torrent.is_moving)
    }

    /// Does something once the files of a torrent have arrived at their new place.
    fn after_moving(&mut self, id: TorrentId, action: impl FnOnce(&mut Session) + Send + 'static) {
        self.deferred.entry(id).or_default().push(Box::new(action));
    }

    /// Starts a torrent later if its files are being moved. Returns whether this is so.
    pub(super) fn starts_after_moving(&mut self, id: TorrentId, skips_queue: bool) -> bool {
        let is_moving = self.is_moving(id);
        if is_moving {
            self.after_moving(id, move |session| {
                // The user may have stopped it meanwhile.
                if session.torrent(id).is_some_and(|torrent| torrent.starts_when_stable) {
                    session.try_start(id, skips_queue);
                }
            });
        }
        is_moving
    }

    /// Checks a torrent later if its files are being moved. Returns whether this is so.
    pub(super) fn verifies_after_moving(&mut self, id: TorrentId) -> bool {
        let is_moving = self.is_moving(id);
        if is_moving {
            self.after_moving(id, move |session| session.verify(id));
        }
        is_moving
    }

    /// Does `task` while nothing else uses the files of a torrent, and then `then`. A check of
    /// the files begins again afterwards.
    fn change_files<T: Send + 'static>(
        &mut self,
        id: TorrentId,
        task: impl FnOnce() -> T + Send + 'static,
        then: impl FnOnce(&mut Session, T) + Send + 'static,
    ) {
        let was_checking = self.verify_jobs.contains_key(&id);
        self.cancel_verify(id);
        let in_use = self.verifier.in_use();
        let Some(torrent) = self.torrent_mut(id) else {
            return;
        };
        torrent.is_moving = true;
        let info_hash = torrent.info_hash();
        self.core.shared.disk.run(
            info_hash,
            move |files| {
                in_use.wait_for(id);
                // Windows does not move files that are open.
                files.close_torrent(id);
                task()
            },
            move |session, result| {
                if let Some(torrent) = session.torrent_mut(id) {
                    torrent.is_moving = false;
                }
                then(session, result);
                if was_checking {
                    session.verify(id);
                }
                for action in session.deferred.remove(&id).unwrap_or_default() {
                    action(session);
                }
                // Something may have changed that could not be handled during the move.
                session.check_completeness(id);
            },
        );
    }

    /// Changes where the files of a torrent are. `moves` tells whether to move them there, which
    /// happens in the background. If that fails, the torrent shows the problem.
    pub fn set_location(&mut self, id: TorrentId, folder: &Path, moves: bool) {
        let folder = folder.to_owned();
        if self.is_moving(id) {
            self.after_moving(id, move |session| session.set_location(id, &folder, moves));
        } else if moves {
            self.move_to(id, folder, |_| {});
        } else if let Some(torrent) = self.torrent(id) {
            let incomplete = torrent.incomplete_dir().map(Path::to_owned);
            self.set_folders(id, folder, incomplete);
        }
    }

    pub(super) fn move_to(
        &mut self,
        id: TorrentId,
        folder: PathBuf,
        then: impl FnOnce(&mut Session) + Send + 'static,
    ) {
        let Some(torrent) = self.torrent(id) else {
            return;
        };
        let (storage, name) = (torrent.storage(), torrent.name().to_owned());
        let (old, new) = (torrent.current_dir().to_owned(), folder.clone());
        self.change_files(
            id,
            move || move_files(&storage.files, &name, &old, &new),
            move |session, result| {
                match result {
                    Ok(()) => session.set_folders(id, folder, None),
                    Err(error) => {
                        if let Some(torrent) = session.torrent_mut(id) {
                            torrent.problem = Problem::Local(error.to_string());
                            session.stop(id);
                        }
                    }
                }
                then(session);
            },
        );
    }

    fn set_folders(&mut self, id: TorrentId, folder: PathBuf, incomplete: Option<PathBuf>) {
        if let Some(torrent) = self.torrent_mut(id) {
            torrent.set_folders(folder, incomplete);
            torrent.mark_edited(unix_time());
            if torrent.problem.is_local() && !torrent.have_files_disappeared() {
                torrent.problem = Problem::None;
            }
        }
    }

    /// Renames a file or folder of a torrent in the background. `then` gets the result.
    pub fn rename_path(
        &mut self,
        id: TorrentId,
        path: &str,
        name: &str,
        then: impl FnOnce(&mut Session, io::Result<()>) + Send + 'static,
    ) {
        if self.is_moving(id) {
            let (path, name) = (path.to_owned(), name.to_owned());
            self.after_moving(id, move |session| session.rename_path(id, &path, &name, then));
            return;
        }
        let Some(torrent) = self.torrent(id) else {
            then(self, Err(io::ErrorKind::NotFound.into()));
            return;
        };
        let renaming = match torrent.plan_renaming(path, name) {
            Ok(renaming) => renaming,
            Err(error) => {
                then(self, Err(error));
                return;
            }
        };
        let task = {
            let renaming = renaming.clone();
            move || renaming.run()
        };
        self.change_files(id, task, move |session, result| {
            if result.is_ok()
                && let Some(torrent) = session.torrent_mut(id)
            {
                torrent.on_renamed(&renaming);
                torrent.mark_edited(unix_time());
                let name = torrent.name().to_owned();
                session.core.shared.announcer.rename_torrent(id, &name);
            }
            then(session, result);
        });
    }

    // --- Removing

    /// Removes a torrent.
    pub fn remove(&mut self, id: TorrentId) {
        self.remove_with(id, None::<fn(&Path) -> io::Result<()>>);
    }

    /// Removes a torrent and its files. `delete` deletes one file or folder, or moves it to the
    /// trash. This happens in the background, before [`Notification::Removed`].
    pub fn remove_with_files(
        &mut self,
        id: TorrentId,
        delete: impl FnMut(&Path) -> io::Result<()> + Send + 'static,
    ) {
        self.remove_with(id, Some(delete));
    }

    fn remove_with(
        &mut self,
        id: TorrentId,
        delete: Option<impl FnMut(&Path) -> io::Result<()> + Send + 'static>,
    ) {
        if self.is_moving(id) {
            self.after_moving(id, move |session| session.remove_with(id, delete));
            return;
        }
        let Some(torrent) = self.torrent(id) else {
            return;
        };
        log::info!("{}: Removing torrent", torrent.name());
        self.stop_now(id);
        let Some(torrent) = self.torrent(id) else {
            return;
        };
        let Folders { torrents, resume, .. } = &self.core.shared.folders;
        for (folder, extension) in [(torrents, "torrent"), (torrents, "magnet"), (resume, "resume")]
        {
            resume::files::remove(folder, torrent.meta(), extension);
        }
        let (storage, name) = (torrent.storage(), torrent.name().to_owned());
        let info_hash = torrent.info_hash();
        self.forget(id);
        self.removed.push((id, unix_time()));

        let Some(delete) = delete.filter(|_| !storage.files.is_empty()) else {
            self.notify(Notification::Removed(id));
            return;
        };
        let in_use = self.verifier.in_use();
        self.core.shared.disk.run(
            info_hash,
            move |_| {
                in_use.wait_for(id);
                let folder = &storage.current_dir;
                if let Err(error) =
                    torrent_files::remove_files(&storage.files, &name, folder, delete)
                {
                    let error = describe(&error);
                    log::warn!("{name}: Couldn't remove all torrent files: {error}");
                }
            },
            move |session, ()| session.notify(Notification::Removed(id)),
        );
    }

    // --- Completeness

    pub(super) fn check_completeness(&mut self, id: TorrentId) {
        let verifies = self.core.shared.settings.torrent_complete_verify_enabled;
        let Some(torrent) = self.torrent_mut(id) else {
            return;
        };
        let is_checking = torrent.verify_state != VerifyState::None;
        if torrent.pending_files > 0 || torrent.is_moving || is_checking {
            // This function is called again afterwards.
            return;
        }
        let completeness = torrent.current_completeness();
        if completeness == torrent.completeness() {
            return;
        }
        let was_running = torrent.is_running;
        if completeness != Completeness::Leech && was_running && verifies {
            // This function is called again afterwards, when the torrent is not running.
            self.verify(id);
            return;
        }
        torrent.update_completeness();
        let is_done = torrent.is_done();
        let was_downloaded = torrent.downloaded.current() != 0;
        let target = if is_done { self.on_done(id, was_downloaded) } else { None };
        self.with_peers(id, |swarm, cx| swarm.on_wanted_changed(cx));
        let report = move |session: &mut Session| {
            session.report_completeness(id, completeness, was_running);
        };
        match target {
            // Scripts expect the files at their final place.
            Some(folder) => self.move_to(id, folder, report),
            None => report(self),
        }
    }
}
