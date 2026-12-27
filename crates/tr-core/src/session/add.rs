//! Adding torrents.

use std::path::{Path, PathBuf};

use tr_base::error_text::describe;
use tr_base::types::{Direction, FileIndex, LimitMode, PeerFrom, Priority, Script, TorrentId};
use tr_metainfo::{Magnet, Metainfo};
use tr_peer::handshake;
use tr_peer::swarm::Swarm;

use super::{Notification, Session};
use crate::groups::Limit;
use crate::resume::{self, Overrides};
use crate::settings::VerifyAdded;
use crate::shared::{Entry, Shared, unix_time};
use crate::torrent::{Problem, Torrent, VerifyState};

/// Where a torrent comes from.
#[derive(Clone, Debug)]
pub struct Source {
    meta: Metainfo,
    /// The torrent file. A magnet link has none.
    contents: Option<Vec<u8>>,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum AddError {
    #[error("{0}")]
    Invalid(String),
    #[error("the torrent is there already")]
    Duplicate(TorrentId),
}

impl Source {
    pub fn from_contents(contents: Vec<u8>) -> Result<Self, AddError> {
        let meta =
            Metainfo::parse(&contents).map_err(|error| AddError::Invalid(error.to_string()))?;
        // Version 3 saved magnet links in torrent files.
        let contents = meta.has_files().then_some(contents);
        Ok(Self { meta, contents })
    }

    pub fn from_file(path: &Path) -> Result<Self, AddError> {
        let contents = std::fs::read(path).map_err(|error| {
            AddError::Invalid(format!("Couldn't read '{}': {}", path.display(), describe(&error)))
        })?;
        Self::from_contents(contents)
    }

    /// Takes a magnet link, or an info-hash.
    pub fn from_magnet(link: &str) -> Result<Self, AddError> {
        let magnet = Magnet::parse(link).map_err(|error| AddError::Invalid(error.to_string()))?;
        Ok(Self { meta: magnet.into(), contents: None })
    }

    #[must_use]
    pub fn meta(&self) -> &Metainfo {
        &self.meta
    }
}

/// The user's choices for a new torrent.
#[derive(Clone, Debug, Default)]
pub struct AddOptions {
    /// These win over the saved state of a torrent that was here before.
    pub forced: Overrides,
    /// These apply if there is no saved state. The settings of the session come last.
    pub fallback: Overrides,
    /// Replaces the folder for incomplete torrents, if such a folder is used at all.
    pub incomplete_dir: Option<PathBuf>,
    pub labels: Vec<String>,
    pub priority: Option<Priority>,
    pub unwanted_files: Vec<FileIndex>,
    pub wanted_files: Vec<FileIndex>,
    pub low_files: Vec<FileIndex>,
    pub normal_files: Vec<FileIndex>,
    pub high_files: Vec<FileIndex>,
}

/// Fills gaps with the settings of the session.
fn fallback(options: &AddOptions, shared: &Shared) -> Overrides {
    let settings = &shared.settings;
    let given = options.fallback.clone();
    Overrides {
        is_paused: given.is_paused.or(Some(!settings.start_added_torrents)),
        peer_limit: given
            .peer_limit
            .or_else(|| Some(settings.peer_limit_per_torrent.try_into().unwrap_or(u16::MAX))),
        download_dir: given.download_dir.or_else(|| Some(settings.download_dir.clone().into())),
        is_sequential: given.is_sequential.or(Some(settings.sequential_download)),
        sequential_from: given.sequential_from,
    }
}

impl Session {
    /// Adds a torrent. Its saved state is used if there is any.
    pub fn add(&mut self, source: Source, options: &AddOptions) -> Result<TorrentId, AddError> {
        let info_hash = source.meta.info_hash;
        if let Some(id) = self.find(&info_hash) {
            return Err(AddError::Duplicate(id));
        }
        self.last_id += 1;
        let id = self.last_id;
        let now = unix_time();
        let settings = self.core.shared.settings.clone();
        let fallback = fallback(options, &self.core.shared);

        // Files are looked for while the state is loaded, so the folders come first.
        let folder = options.forced.download_dir.clone().or(fallback.download_dir.clone());
        let mut torrent = Torrent::new(id, source.meta, folder.clone().unwrap_or_default(), now);
        if settings.incomplete_dir_enabled {
            let incomplete = options.incomplete_dir.clone();
            let incomplete = incomplete.unwrap_or_else(|| settings.incomplete_dir.clone().into());
            torrent.set_folders(folder.unwrap_or_default(), Some(incomplete));
        }
        torrent.set_labels(options.labels.iter().cloned());
        torrent.priority = options.priority.unwrap_or(Priority::Normal);

        let folders = &self.core.shared.folders;
        let loaded = resume::load(&mut torrent, &folders.resume, &options.forced, &fallback);
        resume::files::migrate(&folders.torrents, torrent.meta(), "torrent");
        torrent.set_dirty(false);
        // Adding a torrent counts as a change by the user.
        torrent.dates.edited = now;
        torrent.update_completeness();

        torrent.set_file_priorities(&options.low_files, Priority::Low);
        torrent.set_file_priorities(&options.normal_files, Priority::Normal);
        torrent.set_file_priorities(&options.high_files, Priority::High);
        if !options.unwanted_files.is_empty() || !options.wanted_files.is_empty() {
            torrent.set_files_wanted(&options.unwanted_files, false);
            torrent.set_files_wanted(&options.wanted_files, true);
        }
        torrent.update_current_dir();
        if !loaded.has_speed_limits {
            for &direction in Direction::ALL {
                let speed = settings.speed_limit(direction);
                torrent.limits[direction as usize] = Limit { is_enabled: false, speed };
            }
            torrent.honors_session_limits = true;
        }
        if !loaded.has_ratio_limit {
            torrent.ratio_mode = LimitMode::Global;
            torrent.ratio_limit = settings.seed_ratio_limit;
        }
        if !loaded.has_idle_limit {
            torrent.idle_mode = LimitMode::Global;
            torrent.idle_limit_minutes = settings.idle_seeding_limit.0;
        }

        let is_new = self.save_source(&mut torrent, source.contents.as_deref());
        let has_metainfo = torrent.has_metainfo();
        self.insert(torrent);
        self.with_peers(id, |swarm, cx| swarm.add_peers(&loaded.peers, PeerFrom::Resume, cx));
        self.notify(Notification::Added(id));

        if is_new && has_metainfo {
            self.on_first_described(id);
        } else if self.torrent(id).is_some_and(|torrent| torrent.starts_when_stable) {
            // Magnet links do not wait, as they only need little data at first.
            self.try_start(id, !has_metainfo);
        } else {
            self.report_missing_files(id);
        }
        if let Some(torrent) = self.torrent_mut(id)
            && torrent.is_done()
            && torrent.dates.done == 0
        {
            torrent.dates.done = now;
        }
        Ok(id)
    }

    /// Saves the torrent file or magnet link, unless it is there. Returns whether it is new.
    fn save_source(&self, torrent: &mut Torrent, contents: Option<&[u8]>) -> bool {
        let path = self.store_path(torrent);
        if path.exists() {
            return false;
        }
        let link = torrent.meta().link();
        if let Err(error) = tr_fs::file::save(&path, contents.unwrap_or(link.as_bytes())) {
            let error = describe(&error);
            torrent.problem =
                Problem::Local(format!("Couldn't save '{}': {error}", path.display()));
        }
        true
    }

    fn insert(&mut self, torrent: Torrent) {
        let (id, info_hash) = (torrent.id(), torrent.info_hash());
        let root = self.peers.root();
        let swarm = Swarm::new(self.peers.bandwidth.add_torrent(root));
        let (trackers, extra) = (torrent.meta().trackers.clone(), self.extra_trackers(&torrent));
        let (name, now) = (torrent.name().to_owned(), unix_time());
        self.core.shared.announcer.add_torrent(id, info_hash, &name, &trackers, &extra, now);
        self.core.by_hash.insert(info_hash, id);
        self.core.by_obfuscated_hash.insert(handshake::obfuscate(&info_hash), id);
        self.core.entries.insert(id, Entry { swarm, torrent });
        self.queue.add(id);
        self.apply_limits(id);
    }

    /// Continues with a magnet link whose description has arrived from peers.
    pub(super) fn on_described(&mut self, id: TorrentId) {
        self.notify(Notification::Described(id));
        self.edit(id, |_| ());
        self.on_first_described(id);
        self.update_trackers(id);
    }

    /// Completes a magnet link with a torrent file from the user.
    pub fn describe(&mut self, id: TorrentId, source: &Source) -> Result<(), AddError> {
        let Some(torrent) = self.torrent(id).filter(|torrent| !torrent.has_metainfo()) else {
            return Err(AddError::Invalid("the torrent is described already".to_owned()));
        };
        let Some(contents) =
            source.contents.as_ref().filter(|_| source.meta.info_hash == torrent.info_hash())
        else {
            return Err(AddError::Invalid("this is another torrent".to_owned()));
        };
        let path = self.torrent_file(torrent);
        tr_fs::file::save(&path, contents)
            .map_err(|error| AddError::Invalid(describe(&error).to_string()))?;
        resume::files::remove(&self.core.shared.folders.torrents, torrent.meta(), "magnet");
        if let Some(torrent) = self.torrent_mut(id) {
            torrent.set_metainfo(source.meta.clone());
        }
        self.with_peers(id, |swarm, cx| swarm.on_description(cx));
        self.on_described(id);
        Ok(())
    }

    /// Looks at the files of a torrent for the first time.
    fn on_first_described(&mut self, id: TorrentId) {
        if let Some(torrent) = self.torrent_mut(id) {
            torrent.update_current_dir();
        }
        self.run_script(id, Script::OnTorrentAdded);
        if self.core.shared.settings.torrent_added_verify_mode != VerifyAdded::Fast {
            self.verify(id);
            return;
        }
        let options = self.core.shared.file_options();
        let Some(added) = self.torrent(id).map(|torrent| torrent.dates.added) else {
            return;
        };
        self.begin_verify(
            id,
            move |storage, files| storage.looks_complete(added, files, options),
            |session, id, _, is_complete| session.on_first_look(id, is_complete),
        );
    }

    fn on_first_look(&mut self, id: TorrentId, is_complete: bool) {
        self.verify_jobs.remove(&id);
        let Some(torrent) = self.torrent_mut(id) else {
            return;
        };
        torrent.verify_state = VerifyState::None;
        if !is_complete {
            self.verify(id);
            return;
        }
        if let Some(torrent) = self.torrent_mut(id) {
            torrent.on_piece_checked(0, true);
            torrent.completion_mut().set_has_all();
        }
        self.check_completeness(id);
        let Some(torrent) = self.torrent_mut(id) else {
            return;
        };
        // It was complete before it was added.
        torrent.dates.done = torrent.dates.added;
        if torrent.starts_when_stable {
            self.try_start(id, false);
        } else if torrent.is_running {
            self.stop(id);
        }
    }
}
