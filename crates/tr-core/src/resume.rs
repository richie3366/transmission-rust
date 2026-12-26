//! The state of a torrent that survives a restart, saved in `.resume` files.

use std::fs;
use std::path::{Path, PathBuf};

use tr_base::bitfield::Bitfield;
use tr_base::net::{Pex, SocketAddress};
use tr_base::strings::strip;
use tr_base::types::{Direction, FileIndex, LimitMode, PieceIndex, Priority, Timestamp};
use tr_base::values::{Scale, Speed};
use tr_metainfo::Metainfo;
use tr_variant::{FromVariant, Map, Variant, api_compat, benc};

use crate::groups::Limit;
use crate::torrent::{Counter, Torrent};

/// How many peers to remember.
pub const MAX_PEERS: usize = 200;

/// The files that belong to a torrent in the configuration folder.
pub mod files {
    use super::{Metainfo, Path, PathBuf, fs};

    #[must_use]
    pub fn path(folder: &Path, meta: &Metainfo, extension: &str) -> PathBuf {
        folder.join(format!("{}.{extension}", meta.info_hash_string()))
    }

    /// The name that version 3 and older used.
    fn old_path(folder: &Path, meta: &Metainfo, extension: &str) -> PathBuf {
        let name = meta.name.replace(if cfg!(windows) { &['/', '\\'][..] } else { &['/'] }, "_");
        let hash = meta.info_hash_string();
        folder.join(format!("{name}.{}.{extension}", &hash[..16]))
    }

    /// Gives a file from an old version its current name.
    pub fn migrate(folder: &Path, meta: &Metainfo, extension: &str) {
        let (old, new) = (old_path(folder, meta, extension), path(folder, meta, extension));
        if !old.exists() {
            return;
        }
        let result = if new.exists() { fs::remove_file(&old) } else { fs::rename(&old, &new) };
        if let Err(error) = result {
            log::error!("Couldn't move '{}' to '{}': {error}", old.display(), new.display());
        }
    }

    pub fn remove(folder: &Path, meta: &Metainfo, extension: &str) {
        for path in [old_path(folder, meta, extension), path(folder, meta, extension)] {
            // Usually only one of them exists.
            let _ = fs::remove_file(path);
        }
    }
}

/// Settings for a torrent that is added.
#[derive(Clone, Debug, Default)]
pub struct Overrides {
    pub is_paused: Option<bool>,
    pub peer_limit: Option<u16>,
    pub download_dir: Option<PathBuf>,
    pub is_sequential: Option<bool>,
    pub sequential_from: Option<PieceIndex>,
}

impl Overrides {
    /// Applies those that `is_set` does not have.
    fn apply(&self, torrent: &mut Torrent, is_set: &mut Overrides) {
        if let (Some(is_paused), None) = (self.is_paused, is_set.is_paused) {
            torrent.starts_when_stable = !is_paused;
            is_set.is_paused = self.is_paused;
        }
        if let (Some(limit), None) = (self.peer_limit, is_set.peer_limit) {
            torrent.peer_limit = limit;
            is_set.peer_limit = self.peer_limit;
        }
        if let (Some(folder), None) = (&self.download_dir, &is_set.download_dir) {
            let incomplete = torrent.incomplete_dir().map(Path::to_owned);
            torrent.set_folders(folder.clone(), incomplete);
            is_set.download_dir.clone_from(&self.download_dir);
        }
        if let (Some(is_sequential), None) = (self.is_sequential, is_set.is_sequential) {
            torrent.is_sequential = is_sequential;
            is_set.is_sequential = self.is_sequential;
        }
        if let (Some(piece), None) = (self.sequential_from, is_set.sequential_from) {
            if piece < torrent.block_info().piece_count() {
                torrent.sequential_from = piece;
            }
            is_set.sequential_from = self.sequential_from;
        }
    }
}

/// What a file contained, apart from the state of the torrent itself.
#[derive(Clone, Debug, Default)]
#[expect(clippy::struct_excessive_bools, reason = "each tells about one part of the file")]
pub struct Loaded {
    pub has_progress: bool,
    pub has_speed_limits: bool,
    pub has_ratio_limit: bool,
    pub has_idle_limit: bool,
    pub peers: Vec<Pex>,
}

fn read(path: &Path) -> Option<Map> {
    let mut value = benc::parse(&fs::read(path).ok()?)
        .inspect_err(|error| log::debug!("Couldn't read '{}': {error}", path.display()))
        .ok()?;
    api_compat::convert_incoming(&mut value);
    match value {
        Variant::Map(map) => Some(map),
        _ => None,
    }
}

/// Restores a torrent. `forced` wins over the saved state, and `fallback` fills its gaps.
pub fn load(
    torrent: &mut Torrent,
    folder: &Path,
    forced: &Overrides,
    fallback: &Overrides,
) -> Loaded {
    let mut is_set = Overrides::default();
    forced.apply(torrent, &mut is_set);
    files::migrate(folder, torrent.meta(), "resume");
    let saved = read(&files::path(folder, torrent.meta(), "resume"));
    let loaded = saved.map(|map| load_map(torrent, &map, &mut is_set)).unwrap_or_default();
    fallback.apply(torrent, &mut is_set);
    loaded
}

fn load_map(torrent: &mut Torrent, map: &Map, is_set: &mut Overrides) -> Loaded {
    let mut loaded = Loaded::default();
    let path = |key| map.str(key).filter(|path| !path.is_empty()).map(PathBuf::from);
    let saved = Overrides {
        is_paused: map.value("paused"),
        peer_limit: map.value("max_peers"),
        download_dir: path("destination"),
        is_sequential: map.value("sequential_download"),
        sequential_from: map.value("sequential_download_from_piece"),
    };
    if let Some(incomplete) = path("incomplete_dir") {
        torrent.set_folders(torrent.download_dir().to_owned(), Some(incomplete));
    }
    saved.apply(torrent, is_set);

    for (key, counter) in [
        ("corrupt", &mut torrent.corrupt),
        ("downloaded", &mut torrent.downloaded),
        ("uploaded", &mut torrent.uploaded),
    ] {
        if let Some(count) = map.value::<u64>(key) {
            *counter = Counter::restored(count);
        }
    }
    for (key, time) in [
        ("added_date", &mut torrent.dates.added),
        ("done_date", &mut torrent.dates.done),
        ("activity_date", &mut torrent.dates.active),
        ("seeding_time_seconds", &mut torrent.seconds_seeding),
        ("downloading_time_seconds", &mut torrent.seconds_downloading),
    ] {
        if let Some(saved) = map.value::<Timestamp>(key) {
            *time = saved;
        }
    }
    torrent.dates.changed = torrent.dates.changed.max(torrent.dates.active);
    if let Some(priority) = map.value("bandwidth_priority").and_then(Priority::from_i64) {
        torrent.priority = priority;
    }
    for key in ["peers2", "peers2_6"] {
        let peers = map.list(key).unwrap_or_default().iter().take(MAX_PEERS);
        loaded.peers.extend(peers.filter_map(load_peer));
    }

    // The names tell where to look for the files, so they come before the progress.
    let names = map.list("files").unwrap_or_default().iter().take(torrent.meta().files.len());
    for (file, name) in names.enumerate() {
        if let Some(name) = name.as_str().filter(|name| !name.is_empty()) {
            torrent.meta_mut().files.set_path(file, name);
        }
    }
    if let Some(progress) = map.map("progress") {
        load_progress(torrent, progress);
        loaded.has_progress = true;
    }
    load_wishes(torrent, map);

    for (key, direction) in
        [("speed_limit_up", Direction::Up), ("speed_limit_down", Direction::Down)]
    {
        if let Some(limit) = map.map(key) {
            load_speed_limit(torrent, limit, direction);
            loaded.has_speed_limits = true;
        }
    }
    if let Some(limit) = map.map("seed_ratio_limit") {
        torrent.ratio_limit = limit.value("seed_ratio_limit").unwrap_or(torrent.ratio_limit);
        torrent.ratio_mode = load_mode(limit, "ratio_mode").unwrap_or(torrent.ratio_mode);
        loaded.has_ratio_limit = true;
    }
    if let Some(limit) = map.map("idle_limit") {
        let minutes = limit.value("idle_limit").filter(|minutes| *minutes > 0);
        torrent.idle_limit_minutes = minutes.unwrap_or(torrent.idle_limit_minutes);
        torrent.idle_mode = load_mode(limit, "idle_mode").unwrap_or(torrent.idle_mode);
        loaded.has_idle_limit = true;
    }
    if let Some(name) = map.str("name").map(strip).filter(|name| !name.is_empty()) {
        name.clone_into(&mut torrent.meta_mut().name);
    }
    if let Some(labels) = map.list("labels") {
        torrent.set_labels(labels.iter().filter_map(String::from_variant));
    }
    if let Some(group) = map.str("group") {
        strip(group).clone_into(&mut torrent.group);
    }
    loaded
}

fn load_mode(map: &Map, key: &str) -> Option<LimitMode> {
    map.value(key).and_then(LimitMode::from_i64)
}

fn load_peer(value: &Variant) -> Option<Pex> {
    let map = value.as_map()?;
    let address = map.get("socket_address")?.as_bytes()?;
    let socket_address = SocketAddress::from_compact(address)?;
    Some(Pex { socket_address, flags: map.value("flags").unwrap_or(0) })
}

fn load_speed_limit(torrent: &mut Torrent, map: &Map, direction: Direction) {
    let old = torrent.limits[direction as usize];
    let exact = map.value("speed_Bps").map(Speed::from_base);
    // Very old versions only knew kB/s.
    let coarse = || map.value("speed").map(|speed| Speed::new(speed, Scale::Kilo));
    torrent.limits[direction as usize] = Limit {
        is_enabled: map.value("use_speed_limit").unwrap_or(old.is_enabled),
        speed: exact.or_else(coarse).unwrap_or(old.speed),
    };
    torrent.honors_session_limits =
        map.value("use_global_speed_limit").unwrap_or(torrent.honors_session_limits);
}

fn load_wishes(torrent: &mut Torrent, map: &Map) {
    let file_count = torrent.meta().files.len();
    let list = |key| map.list(key).filter(|list| list.len() == file_count);
    // Priorities do not matter for a complete torrent.
    let is_done = torrent.current_completeness() != tr_base::types::Completeness::Leech;
    if let Some(priorities) = list("priority").filter(|_| !is_done) {
        for (file, priority) in priorities.iter().enumerate() {
            if let Some(priority) = priority.as_i64().and_then(Priority::from_i64) {
                torrent.set_file_priorities(&[file], priority);
            }
        }
    }
    if let Some(unwanted) = list("dnd") {
        let is_unwanted = |file: &FileIndex| unwanted[*file].as_bool() == Some(true);
        let (unwanted, wanted): (Vec<_>, Vec<_>) = (0..file_count).partition(is_unwanted);
        torrent.set_files_wanted(&unwanted, false);
        torrent.set_files_wanted(&wanted, true);
    }
}

// --- Progress

/// Reads flags. `None` if there are too many.
fn load_bitfield(bytes: &[u8], len: usize) -> Option<Bitfield> {
    let mut bitfield = Bitfield::new(len);
    match bytes {
        b"" | b"none" => bitfield.set_has_none(),
        b"all" => bitfield.set_has_all(),
        _ if bytes.len() > len.div_ceil(8) => return None,
        _ => {
            // The C++ version leaves out zeros at the end.
            let mut bytes = bytes.to_vec();
            bytes.resize(len.div_ceil(8), 0);
            bitfield.set_from_bytes(&bytes);
        }
    }
    Some(bitfield)
}

fn save_bitfield(bitfield: &Bitfield) -> Variant {
    if bitfield.is_empty() || bitfield.has_none() {
        "none".into()
    } else if bitfield.has_all() {
        "all".into()
    } else {
        Variant::Bytes(bitfield.to_bytes())
    }
}

/// Reads when the pieces of a file were checked, in the format of versions 2.20 to 3.00. This is
/// a time for the whole file, or a list: the first number is a base, and one number for each piece
/// is added to it. Zero means that the piece was not checked.
fn load_old_time(value: &Variant, piece_count: usize) -> Timestamp {
    if let Some(time) = value.as_i64() {
        return time;
    }
    let Some((base, pieces)) = value.as_list().and_then(<[Variant]>::split_first) else {
        return 0;
    };
    let base = base.as_i64().unwrap_or(0);
    let time = |offset: &Variant| match offset.as_i64().unwrap_or(0) {
        0 => 0,
        offset => base.saturating_add(offset),
    };
    pieces.iter().take(piece_count).map(time).min().unwrap_or(0)
}

fn load_progress(torrent: &mut Torrent, map: &Map) {
    let piece_count = torrent.block_info().piece_count() as usize;
    let block_count = torrent.block_info().block_count() as usize;
    let bytes = |key| map.get(key).and_then(Variant::as_bytes);

    let checked = bytes("pieces").and_then(|pieces| load_bitfield(pieces, piece_count));
    let times = map.list("mtimes").unwrap_or_default().iter();
    let mut times: Vec<Timestamp> = times.map_while(Variant::as_i64).collect();
    if let Some(files) = map.list("time_checked") {
        for (file, value) in files.iter().enumerate().take(torrent.meta().files.len()) {
            times.push(load_old_time(value, torrent.map().piece_span_for_file(file).len()));
        }
    }
    torrent.restore_checked_pieces(checked.unwrap_or_else(|| Bitfield::new(piece_count)), &times);

    let blocks = bytes("blocks").or_else(|| bytes("bitfield"));
    match blocks.and_then(|blocks| load_bitfield(blocks, block_count)) {
        Some(blocks) => torrent.completion_mut().set_blocks(blocks),
        None => log::debug!("{}: needs to be verified", torrent.name()),
    }
}

fn save_progress(torrent: &Torrent) -> Map {
    let mut map = Map::new();
    map.insert("mtimes", torrent.file_times().to_vec());
    map.insert("pieces", save_bitfield(torrent.checked_pieces()));
    map.insert("blocks", save_bitfield(torrent.completion().blocks()));
    map
}

// --- Saving

fn save_peers(peers: &[Pex]) -> Variant {
    let save = |peer: &Pex| {
        let mut address = Vec::new();
        peer.socket_address.write_compact(&mut address);
        let mut map = Map::new();
        map.insert("flags", peer.flags);
        map.insert("socket_address", &address[..]);
        map
    };
    Variant::List(peers.iter().map(|peer| save(peer).into()).collect())
}

fn to_map(torrent: &Torrent, peers: &[Pex], now: Timestamp) -> Map {
    let path = |path: &Path| path.to_string_lossy().into_owned();
    let file_indexes = 0..torrent.meta().files.len();
    let mut map = Map::new();
    map.insert("activity_date", torrent.dates.active);
    map.insert("added_date", torrent.dates.added);
    map.insert("bandwidth_priority", torrent.priority as i8);
    map.insert("corrupt", torrent.corrupt.total());
    map.insert("destination", path(torrent.download_dir()));
    map.insert("done_date", torrent.dates.done);
    map.insert("downloaded", torrent.downloaded.total());
    map.insert("downloading_time_seconds", torrent.seconds_downloading(now));
    let names: Vec<_> = torrent.meta().files.iter().map(|(name, _)| name).collect();
    map.insert("files", names);
    map.insert("group", torrent.group.as_str());
    if let Some(incomplete) = torrent.incomplete_dir() {
        map.insert("incomplete_dir", path(incomplete));
    }
    map.insert("labels", torrent.labels.clone());
    map.insert("max_peers", torrent.peer_limit);
    map.insert("name", torrent.name());
    map.insert("paused", !torrent.starts_when_stable);
    let (v4, v6): (Vec<Pex>, Vec<Pex>) =
        peers.iter().partition(|peer| peer.socket_address.address.is_ipv4());
    for (key, peers) in [("peers2", v4), ("peers2_6", v6)] {
        if !peers.is_empty() {
            map.insert(key, save_peers(&peers));
        }
    }
    if torrent.has_metainfo() {
        let priorities = file_indexes.clone().map(|file| torrent.file_priority(file) as i8);
        map.insert("priority", priorities.collect::<Vec<_>>());
        let unwanted = file_indexes.map(|file| !torrent.wants_file(file));
        map.insert("dnd", unwanted.collect::<Vec<_>>());
        map.insert("progress", save_progress(torrent));
    }
    map.insert("seeding_time_seconds", torrent.seconds_seeding(now));
    map.insert("sequential_download", torrent.is_sequential);
    map.insert("sequential_download_from_piece", torrent.sequential_from);
    for (key, direction) in
        [("speed_limit_up", Direction::Up), ("speed_limit_down", Direction::Down)]
    {
        let limit = torrent.limit(direction);
        let mut limits = Map::new();
        limits.insert("speed_Bps", limit.speed.base_quantity());
        limits.insert("use_global_speed_limit", torrent.honors_session_limits);
        limits.insert("use_speed_limit", limit.is_enabled);
        map.insert(key, limits);
    }
    let mut ratio = Map::new();
    ratio.insert("seed_ratio_limit", torrent.ratio_limit);
    ratio.insert("ratio_mode", torrent.ratio_mode as u8);
    map.insert("seed_ratio_limit", ratio);
    let mut idle = Map::new();
    idle.insert("idle_limit", torrent.idle_limit_minutes);
    idle.insert("idle_mode", torrent.idle_mode as u8);
    map.insert("idle_limit", idle);
    map.insert("uploaded", torrent.uploaded.total());
    map
}

/// Saves the state of a torrent, with the best peers.
pub fn save(
    torrent: &Torrent,
    folder: &Path,
    peers: &[Pex],
    now: Timestamp,
) -> std::io::Result<()> {
    let mut value = to_map(torrent, peers, now).into();
    api_compat::convert_outgoing(&mut value);
    tr_fs::file::save(&files::path(folder, torrent.meta(), "resume"), &benc::to_bytes(&value))
}

#[cfg(test)]
pub(crate) mod tests;
