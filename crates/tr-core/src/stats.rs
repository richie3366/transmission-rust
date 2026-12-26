//! Counts what the program has transferred, now and in all its runs.

use std::path::{Path, PathBuf};

use tr_base::num::ratio;
use tr_base::types::Timestamp;
use tr_variant::{Map, Variant, api_compat, benc};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Totals {
    pub uploaded: u64,
    pub downloaded: u64,
    pub files_added: u64,
    pub session_count: u64,
    pub seconds_active: Timestamp,
}

impl Totals {
    #[must_use]
    pub fn ratio(&self) -> f64 {
        ratio(self.uploaded, self.downloaded)
    }

    fn load(map: &Map) -> Self {
        let get = |key| map.value(key).unwrap_or(0);
        Self {
            uploaded: get("uploaded_bytes"),
            downloaded: get("downloaded_bytes"),
            files_added: get("files_added"),
            session_count: get("session_count"),
            seconds_active: map.value("seconds_active").unwrap_or(0),
        }
    }

    fn save(&self) -> Map {
        let mut map = Map::new();
        map.insert("downloaded_bytes", self.downloaded);
        map.insert("files_added", self.files_added);
        map.insert("seconds_active", self.seconds_active);
        map.insert("session_count", self.session_count);
        map.insert("uploaded_bytes", self.uploaded);
        map
    }
}

pub struct Stats {
    file: PathBuf,
    started_at: Timestamp,
    /// This run, without the time.
    current: Totals,
    /// All runs before.
    earlier: Totals,
    is_dirty: bool,
}

/// Version 2 and older used bencoding.
fn read_old_format(config_dir: &Path) -> Option<Variant> {
    let contents = std::fs::read(config_dir.join("stats.benc")).ok()?;
    let mut value = benc::parse(&contents).ok()?;
    api_compat::convert_incoming(&mut value);
    Some(value)
}

impl Stats {
    #[must_use]
    pub fn load(config_dir: &Path, now: Timestamp) -> Self {
        let file = config_dir.join("stats.json");
        let saved =
            if file.exists() { crate::read_json(&file) } else { read_old_format(config_dir) };
        let earlier = saved.as_ref().and_then(Variant::as_map).map(Totals::load);
        Self {
            file,
            started_at: now,
            current: Totals { session_count: 1, ..Totals::default() },
            earlier: earlier.unwrap_or_default(),
            is_dirty: true,
        }
    }

    pub fn add_uploaded(&mut self, bytes: u64) {
        self.current.uploaded += bytes;
        self.is_dirty = true;
    }

    pub fn add_downloaded(&mut self, bytes: u64) {
        self.current.downloaded += bytes;
        self.is_dirty = true;
    }

    pub fn add_file(&mut self) {
        self.current.files_added += 1;
        self.is_dirty = true;
    }

    /// Since the program was started.
    #[must_use]
    pub fn current(&self, now: Timestamp) -> Totals {
        Totals { seconds_active: now - self.started_at, ..self.current }
    }

    /// In all runs.
    #[must_use]
    pub fn cumulative(&self, now: Timestamp) -> Totals {
        let (a, b) = (self.current(now), &self.earlier);
        Totals {
            uploaded: a.uploaded.saturating_add(b.uploaded),
            downloaded: a.downloaded.saturating_add(b.downloaded),
            files_added: a.files_added.saturating_add(b.files_added),
            session_count: a.session_count.saturating_add(b.session_count),
            seconds_active: a.seconds_active.saturating_add(b.seconds_active),
        }
    }

    pub fn clear(&mut self, now: Timestamp) {
        self.current = Totals::default();
        self.earlier = Totals::default();
        self.started_at = now;
        self.is_dirty = true;
    }

    pub fn save(&mut self, now: Timestamp) {
        self.is_dirty = false;
        crate::write_json(&self.file, self.cumulative(now).save().into());
    }

    pub fn save_if_changed(&mut self, now: Timestamp) {
        if self.is_dirty {
            self.save(now);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runs_add_up() {
        let folder = tempfile::tempdir().expect("a temporary folder");
        let mut stats = Stats::load(folder.path(), 1000);
        stats.add_uploaded(10);
        stats.add_downloaded(20);
        stats.add_file();
        assert_eq!(stats.current(1005), stats.cumulative(1005));
        stats.save(1005);

        let mut stats = Stats::load(folder.path(), 2000);
        stats.add_uploaded(30);
        let total = stats.cumulative(2001);
        assert_eq!((total.uploaded, total.downloaded, total.files_added), (40, 20, 1));
        assert_eq!((total.session_count, total.seconds_active), (2, 6));
        assert_eq!(total.ratio(), 2.0);
        assert_eq!(stats.current(2001).uploaded, 30);

        stats.clear(3000);
        assert_eq!(stats.cumulative(3000), Totals::default());
    }

    #[test]
    fn older_files_are_read() {
        let folder = tempfile::tempdir().expect("a temporary folder");
        let old = b"d16:downloaded-bytesi5e11:files-addedi1e14:seconds-activei7e13:session-counti3e14:uploaded-bytesi9ee";
        std::fs::write(folder.path().join("stats.benc"), old).expect("written");
        let total = Stats::load(folder.path(), 0).cumulative(0);
        assert_eq!((total.downloaded, total.uploaded, total.session_count), (5, 9, 4));
    }
}
