//! Groups of torrents that share speed limits, saved in `bandwidth-groups.json`.

use std::path::Path;

use tr_base::types::Direction;
use tr_base::values::{Scale, Speed};
use tr_variant::{Map, Variant};

const FILE_NAME: &str = "bandwidth-groups.json";

#[derive(Clone, Debug, PartialEq)]
pub struct Group {
    pub name: String,
    /// Whether the limits of the whole program apply as well.
    pub honors_session_limits: bool,
    /// For uploads and downloads. The value is kept while the limit is off.
    pub limits: [Limit; 2],
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Limit {
    pub is_enabled: bool,
    pub speed: Speed,
}

impl Group {
    #[must_use]
    pub fn new(name: &str) -> Self {
        Self { name: name.to_owned(), honors_session_limits: true, limits: [Limit::default(); 2] }
    }

    /// The limit for a direction, if there is one.
    #[must_use]
    pub fn active_limit(&self, direction: Direction) -> Option<Speed> {
        let limit = self.limits[direction as usize];
        limit.is_enabled.then_some(limit.speed)
    }

    fn load(name: &str, map: &Map) -> Self {
        let limit = |enabled_key, speed_key| Limit {
            is_enabled: map.value(enabled_key).unwrap_or(false),
            speed: Speed::new(map.value(speed_key).unwrap_or(0), Scale::Kilo),
        };
        Self {
            // Keys that look like a setting are changed when the file is written and read.
            name: map.str("name").unwrap_or(name).to_owned(),
            honors_session_limits: map.value("honors_session_limits").unwrap_or(true),
            limits: [
                limit("upload_limited", "upload_limit"),
                limit("download_limited", "download_limit"),
            ],
        }
    }

    fn save(&self) -> Map {
        let [up, down] = self.limits;
        #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "whole kB/s")]
        let kilobytes = |speed: Speed| speed.count(Scale::Kilo) as u64;
        let mut map = Map::new();
        map.insert("download_limit", kilobytes(down.speed));
        map.insert("download_limited", down.is_enabled);
        map.insert("honors_session_limits", self.honors_session_limits);
        map.insert("name", self.name.as_str());
        map.insert("upload_limit", kilobytes(up.speed));
        map.insert("upload_limited", up.is_enabled);
        map
    }
}

#[must_use]
pub fn load(config_dir: &Path) -> Vec<Group> {
    let saved = crate::read_json(&config_dir.join(FILE_NAME));
    let groups = saved.as_ref().and_then(Variant::as_map).into_iter().flat_map(Map::iter);
    groups.filter_map(|(name, group)| Some(Group::load(name, group.as_map()?))).collect()
}

pub fn save<'a>(config_dir: &Path, groups: impl IntoIterator<Item = &'a Group>) {
    let map: Map = groups.into_iter().map(|group| (group.name.clone(), group.save())).collect();
    crate::write_json(&config_dir.join(FILE_NAME), map.into());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn groups_are_saved() {
        let folder = tempfile::tempdir().expect("a temporary folder");
        assert!(load(folder.path()).is_empty());
        let mut slow = Group::new("peer-port");
        slow.honors_session_limits = false;
        slow.limits[0] = Limit { is_enabled: true, speed: Speed::new(10, Scale::Kilo) };
        slow.limits[1].speed = Speed::new(20, Scale::Kilo);
        let groups = [slow, Group::new("other")];
        save(folder.path(), &groups);
        let mut loaded = load(folder.path());
        loaded.sort_by(|a, b| b.name.cmp(&a.name));
        assert_eq!(loaded, groups);
        assert_eq!(loaded[0].active_limit(Direction::Up), Some(Speed::new(10, Scale::Kilo)));
        assert_eq!(loaded[0].active_limit(Direction::Down), None);
    }
}
