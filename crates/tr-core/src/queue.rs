//! The order in which waiting torrents are started.

use std::collections::HashMap;
use std::path::Path;

use tr_base::types::TorrentId;
use tr_variant::Variant;

const FILE_NAME: &str = "queue.json";

#[derive(Debug, Default)]
pub struct Queue {
    order: Vec<TorrentId>,
    /// The inverse of `order`.
    positions: HashMap<TorrentId, usize>,
    is_dirty: bool,
}

impl Queue {
    fn update_positions(&mut self) {
        self.positions = self.order.iter().enumerate().map(|(index, id)| (*id, index)).collect();
        self.is_dirty = true;
    }

    /// Adds a torrent at the end.
    pub fn add(&mut self, id: TorrentId) {
        if !self.positions.contains_key(&id) {
            self.positions.insert(id, self.order.len());
            self.order.push(id);
            self.is_dirty = true;
        }
    }

    pub fn remove(&mut self, id: TorrentId) {
        self.order.retain(|other| *other != id);
        self.update_positions();
    }

    /// Torrents that are not in the queue come last.
    #[must_use]
    pub fn position(&self, id: TorrentId) -> usize {
        self.positions.get(&id).copied().unwrap_or(usize::MAX)
    }

    /// Moves a torrent. Returns those whose position has changed.
    pub fn set_position(&mut self, id: TorrentId, position: usize) -> Vec<TorrentId> {
        let Some(&old) = self.positions.get(&id) else {
            return Vec::new();
        };
        let new = position.min(self.order.len() - 1);
        if old == new {
            return Vec::new();
        }
        self.order.remove(old);
        self.order.insert(new, id);
        self.update_positions();
        self.order[old.min(new)..=old.max(new)].to_vec()
    }

    fn sorted(&self, ids: &[TorrentId]) -> Vec<TorrentId> {
        let mut ids: Vec<_> =
            ids.iter().filter(|id| self.positions.contains_key(id)).copied().collect();
        ids.sort_unstable_by_key(|id| self.position(*id));
        ids.dedup();
        ids
    }

    // --- Moving several torrents. They keep their order among each other.

    pub fn move_to_top(&mut self, ids: &[TorrentId]) -> Vec<TorrentId> {
        let ids = self.sorted(ids);
        ids.into_iter().rev().flat_map(|id| self.set_position(id, 0)).collect()
    }

    pub fn move_to_bottom(&mut self, ids: &[TorrentId]) -> Vec<TorrentId> {
        let ids = self.sorted(ids);
        ids.into_iter().flat_map(|id| self.set_position(id, usize::MAX)).collect()
    }

    pub fn move_up(&mut self, ids: &[TorrentId]) -> Vec<TorrentId> {
        let mut changed = Vec::new();
        // Torrents at the top cannot move, and block those behind them.
        let mut limit = 0;
        for id in self.sorted(ids) {
            let position = self.position(id);
            if position == limit {
                limit += 1;
            } else {
                changed.extend(self.set_position(id, position - 1));
            }
        }
        changed
    }

    pub fn move_down(&mut self, ids: &[TorrentId]) -> Vec<TorrentId> {
        let mut changed = Vec::new();
        let mut limit = self.order.len();
        for id in self.sorted(ids).into_iter().rev() {
            let position = self.position(id);
            if position + 1 == limit {
                limit -= 1;
            } else {
                changed.extend(self.set_position(id, position + 1));
            }
        }
        changed
    }

    // --- Saving

    /// Saves the order. `file_name` tells the name of a torrent's file, which identifies it.
    pub fn save_if_changed(
        &mut self,
        config_dir: &Path,
        file_name: impl Fn(TorrentId) -> Option<String>,
    ) {
        if std::mem::take(&mut self.is_dirty) {
            let names: Vec<_> = self.order.iter().filter_map(|id| file_name(*id)).collect();
            crate::write_json(&config_dir.join(FILE_NAME), names.into());
        }
    }
}

/// Reads the saved order, as names of torrent files.
#[must_use]
pub fn load(config_dir: &Path) -> Vec<String> {
    let saved = crate::read_json(&config_dir.join(FILE_NAME));
    let names = saved.as_ref().and_then(Variant::as_list).unwrap_or_default();
    names.iter().filter_map(|name| name.as_str().map(str::to_owned)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn queue(count: TorrentId) -> Queue {
        let mut queue = Queue::default();
        (1..=count).for_each(|id| queue.add(id));
        queue
    }

    #[test]
    fn torrents_can_be_removed() {
        let mut queue = queue(4);
        queue.remove(2);
        queue.remove(3);
        assert_eq!((queue.position(1), queue.position(4)), (0, 1));
        assert_eq!(queue.position(2), usize::MAX);
        assert!(queue.set_position(2, 0).is_empty());
    }

    #[test]
    fn moving_tells_who_has_changed() {
        let mut queue = queue(4);
        for (id, position, expected) in
            [(1, 1, vec![1, 2]), (2, 3, vec![1, 2, 3, 4]), (3, 0, vec![1, 3]), (4, 2, vec![])]
        {
            let mut changed = queue.set_position(id, position);
            changed.sort_unstable();
            assert_eq!(changed, expected);
        }
        assert_eq!(queue.order, [3, 1, 4, 2]);
    }

    #[test]
    fn groups_keep_their_order() {
        type Move = fn(&mut Queue, &[TorrentId]) -> Vec<TorrentId>;
        for (action, ids, expected) in [
            (Queue::move_to_top as Move, vec![5, 3], [3, 5, 1, 2, 4]),
            (Queue::move_to_bottom, vec![3, 1], [2, 4, 5, 1, 3]),
            (Queue::move_up, vec![2, 1, 4], [1, 2, 4, 3, 5]),
            (Queue::move_down, vec![5, 1, 4], [2, 1, 3, 4, 5]),
            (Queue::move_up, vec![9], [1, 2, 3, 4, 5]),
        ] {
            let mut queue = queue(5);
            action(&mut queue, &ids);
            assert_eq!(queue.order, expected, "{ids:?}");
        }
    }

    #[test]
    fn the_order_is_saved() {
        let folder = tempfile::tempdir().expect("a temporary folder");
        assert!(load(folder.path()).is_empty());
        let mut queue = queue(3);
        queue.set_position(3, 0);
        queue.save_if_changed(folder.path(), |id| (id != 1).then(|| format!("{id}.torrent")));
        assert_eq!(load(folder.path()), ["3.torrent", "2.torrent"]);
    }
}
