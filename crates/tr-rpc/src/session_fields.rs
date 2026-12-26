//! `session_get` and `session_set`: the settings, and facts about the program.

use std::path::Path;

use tr_base::values::{Kind, MemoryKind, Scale, SpeedKind, StorageKind, Units};
use tr_base::version::long_version;
use tr_core::session::Session;
use tr_core::settings::SessionSettings;
use tr_variant::json_rpc::ErrorCode;
use tr_variant::{Map, Variant};

use crate::dispatch::{Failure, Hook, HookEvent, Outcome};
use crate::{LEGACY_VERSION, LEGACY_VERSION_MIN, VERSION, session_id};

/// The settings that clients can read. They can change them too, except for the last one.
const SETTINGS: [&str; 53] = [
    "alt_speed_down",
    "alt_speed_enabled",
    "alt_speed_time_begin",
    "alt_speed_time_day",
    "alt_speed_time_enabled",
    "alt_speed_time_end",
    "alt_speed_up",
    "anti_brute_force_enabled",
    "anti_brute_force_threshold",
    "blocklist_enabled",
    "blocklist_url",
    "cache_size_mib",
    "default_trackers",
    "dht_enabled",
    "download_dir",
    "download_queue_enabled",
    "download_queue_size",
    "encryption",
    "idle_seeding_limit",
    "idle_seeding_limit_enabled",
    "incomplete_dir",
    "incomplete_dir_enabled",
    "lpd_enabled",
    "peer_limit_global",
    "peer_limit_per_torrent",
    "peer_port",
    "peer_port_random_on_start",
    "pex_enabled",
    "port_forwarding_enabled",
    "preferred_transports",
    "queue_stalled_enabled",
    "queue_stalled_minutes",
    "rename_partial_files",
    "reqq",
    "script_torrent_added_enabled",
    "script_torrent_added_filename",
    "script_torrent_done_enabled",
    "script_torrent_done_filename",
    "script_torrent_done_seeding_enabled",
    "script_torrent_done_seeding_filename",
    "seed_queue_enabled",
    "seed_queue_size",
    "seed_ratio_limit",
    "seed_ratio_limited",
    "sequential_download",
    "speed_limit_down",
    "speed_limit_down_enabled",
    "speed_limit_up",
    "speed_limit_up_enabled",
    "start_added_torrents",
    "trash_original_torrent_files",
    "utp_enabled",
    READ_ONLY_SETTING,
];

const READ_ONLY_SETTING: &str = "tcp_enabled";

type Getter = fn(&Session) -> Variant;

const FACTS: [(&str, Getter); 9] = [
    ("blocklist_size", |session| session.blocklist_rule_count().into()),
    ("config_dir", |session| session.config_dir().to_string_lossy().into_owned().into()),
    ("download_dir_free_space", |session| {
        let folder = Path::new(&session.session_settings().download_dir);
        let space = tr_fs::platform::disk_space(folder).ok();
        space.map_or(Variant::Int(-1), |(free, _)| free.into())
    }),
    ("rpc_version", |_| LEGACY_VERSION.into()),
    ("rpc_version_minimum", |_| LEGACY_VERSION_MIN.into()),
    ("rpc_version_semver", |_| VERSION.into()),
    ("session_id", |_| session_id::current().into()),
    ("units", |_| units().into()),
    ("version", |_| long_version().into()),
];

fn units() -> Map {
    let mut map = Map::new();
    let mut add = |bytes_key: &'static str, units_key: &'static str, units: &Units| {
        map.insert(bytes_key, units.multiplier(Scale::Kilo));
        map.insert(units_key, units.names.to_vec());
    };
    MemoryKind::with_units(|units| add("memory_bytes", "memory_units", units));
    StorageKind::with_units(|units| add("size_bytes", "size_units", units));
    SpeedKind::with_units(|units| add("speed_bytes", "speed_units", units));
    map
}

pub(crate) fn get(session: &Session, params: &Map) -> Map {
    let fields: Vec<&str> =
        params.list("fields").unwrap_or_default().iter().filter_map(Variant::as_str).collect();
    let is_wanted = |key: &&str| fields.is_empty() || fields.contains(key);
    let settings = session.settings().save();
    let mut result = Map::new();
    for key in SETTINGS.iter().filter(|key| is_wanted(key)) {
        if let Some(value) = settings.get(key) {
            result.insert(*key, value.clone());
        }
    }
    if is_wanted(&"peer_port") {
        // Clients want to know the port that others can connect to.
        result.insert("peer_port", session.public_port());
    }
    for (key, get) in FACTS.iter().filter(|(key, _)| is_wanted(key)) {
        result.insert(*key, get(session));
    }
    result
}

/// Finds out what is wrong with a new value. Values of a wrong type are ignored later.
fn check(key: &str, value: &Variant) -> Result<(), Failure> {
    let is_relative = || value.as_str().is_some_and(|path| !Path::new(path).is_absolute());
    let is_accepted = || SessionSettings::accepts(key, value);
    let (code, message) = match key {
        "download_dir" if is_relative() => {
            (ErrorCode::PathNotAbsolute, "download directory path is not absolute")
        }
        "incomplete_dir" if is_relative() => {
            (ErrorCode::PathNotAbsolute, "incomplete torrents directory path is not absolute")
        }
        "encryption" if !is_accepted() => {
            (ErrorCode::InvalidParams, r#"must be one of "preferred", "required" or "allowed""#)
        }
        "preferred_transports" if !is_accepted() => {
            (ErrorCode::InvalidParams, r#"the list must be unique with the values "utp" or "tcp""#)
        }
        _ => return Ok(()),
    };
    Err(Failure::new(code, message))
}

pub(crate) fn set(session: &mut Session, hook: &Hook, params: &Map) -> Outcome {
    let mut accepted = Map::new();
    let mut result = Ok(Map::new());
    for (key, value) in params.iter() {
        if !SETTINGS.contains(&key.as_ref()) || key == READ_ONLY_SETTING {
            continue;
        }
        if let Err(failure) = check(key, value) {
            // Everything up to here is still changed.
            result = Err(failure);
            break;
        }
        accepted.insert(key.clone(), value.clone());
    }
    session.load_settings(&accepted);
    hook.call(HookEvent::SessionChanged);
    result
}
