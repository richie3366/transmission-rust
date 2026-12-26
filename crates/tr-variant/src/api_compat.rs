//! Converts between the key styles of Transmission 4 and 5, in files and in RPC messages.
//!
//! Version 5 uses `snake_case` everywhere. Version 4 mixes `kebab-case` and `camelCase`, with
//! exceptions, so the conversion is driven by tables.

use std::collections::HashMap;
use std::sync::LazyLock;

use tr_base::types::EncryptionMode;

use crate::api_keys::{RPC_KEYS, SESSION_KEYS};
use crate::json_rpc::{self, ErrorCode};
use crate::{Key, Map, Variant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Style {
    Tr4,
    Tr5,
}

impl Style {
    /// The style for writing files: version 4, unless `TR_SAVE_VERSION_FORMAT` is `5`.
    ///
    /// Version 4 output lets users go back to an older release.
    #[must_use]
    pub fn for_output() -> Self {
        static STYLE: LazyLock<Style> =
            LazyLock::new(
                || match std::env::var("TR_SAVE_VERSION_FORMAT").as_deref() {
                    Ok("5") => Style::Tr5,
                    _ => Style::Tr4,
                },
            );
        *STYLE
    }
}

type Table = HashMap<&'static str, &'static str>;

static TO_CURRENT: LazyLock<Table> = LazyLock::new(|| {
    let pairs = RPC_KEYS.iter().chain(&SESSION_KEYS);
    pairs.map(|(current, legacy)| (*legacy, *current)).collect()
});

static TO_LEGACY_RPC: LazyLock<Table> = LazyLock::new(|| RPC_KEYS.into_iter().collect());

static TO_LEGACY_FILE: LazyLock<Table> = LazyLock::new(|| SESSION_KEYS.into_iter().collect());

const METHOD_NOT_FOUND_LEGACY: &str = "no method name";

const SORT_MODES: [(&str, &str); 10] = [
    ("sort_by_activity", "sort-by-activity"),
    ("sort_by_age", "sort-by-age"),
    ("sort_by_eta", "sort-by-eta"),
    ("sort_by_id", "sort-by-id"),
    ("sort_by_name", "sort-by-name"),
    ("sort_by_progress", "sort-by-progress"),
    ("sort_by_queue", "sort-by-queue"),
    ("sort_by_ratio", "sort-by-ratio"),
    ("sort_by_size", "sort-by-size"),
    ("sort_by_state", "sort-by-state"),
];

const FILTER_MODES: [(&str, &str); 8] = [
    ("show_active", "show-active"),
    ("show_all", "show-all"),
    ("show_downloading", "show-downloading"),
    ("show_error", "show-error"),
    ("show_finished", "show-finished"),
    ("show_paused", "show-paused"),
    ("show_seeding", "show-seeding"),
    ("show_verifying", "show-verifying"),
];

const STATUSBAR_STATS: [(&str, &str); 4] = [
    ("total_ratio", "total-ratio"),
    ("total_transfer", "total-transfer"),
    ("session_ratio", "session-ratio"),
    ("session_transfer", "session-transfer"),
];

/// Finds the error code for a message from a version 4 server, which sends no codes.
fn guess_error_code(message: &str) -> ErrorCode {
    const PHRASES: [(&str, ErrorCode); 14] = [
        ("absolute", ErrorCode::PathNotAbsolute),
        ("couldn't fetch blocklist", ErrorCode::HttpError),
        ("couldn't save", ErrorCode::SystemError),
        ("couldn't test port", ErrorCode::HttpError),
        ("file index out of range", ErrorCode::FileIndexOutOfRange),
        ("invalid ip protocol", ErrorCode::InvalidParams),
        ("invalid or corrupt torrent", ErrorCode::CorruptTorrent),
        ("invalid tracker list", ErrorCode::InvalidTrackerList),
        ("labels cannot", ErrorCode::InvalidParams),
        (
            "no filename or metainfo specified",
            ErrorCode::InvalidParams,
        ),
        ("no location", ErrorCode::InvalidParams),
        (
            "torrent-rename-path requires 1 torrent",
            ErrorCode::InvalidParams,
        ),
        ("unrecognized info", ErrorCode::UnrecognizedInfo),
        (METHOD_NOT_FOUND_LEGACY, ErrorCode::MethodNotFound),
    ];

    let message = message.to_ascii_lowercase();
    PHRASES
        .iter()
        .find(|(phrase, _)| message.contains(phrase))
        .map_or(ErrorCode::Success, |(_, code)| *code)
}

/// What kind of document is being converted, and to what.
struct Context {
    style: Style,
    is_request: bool,
    is_response: bool,
    is_success: bool,
    is_torrent: bool,
    is_free_space_response: bool,
    was_json_rpc: bool,
}

impl Context {
    fn new(top: &Map, style: Style) -> Self {
        let is_request = top.contains("method");
        let was_json_rpc = top.contains("jsonrpc");
        let is_response = top.contains("result") || (was_json_rpc && top.contains("error"));
        let is_success = is_response
            && if was_json_rpc {
                top.contains("result")
            } else {
                top.str("result") == Some("success")
            };

        let mut is_torrent = matches!(
            top.str("method"),
            Some("torrent_get" | "torrent-get" | "torrent_set" | "torrent-set")
        );
        let mut is_free_space_response = false;
        if is_response {
            let (arguments, size) = if was_json_rpc {
                ("result", "size_bytes")
            } else {
                ("arguments", "size-bytes")
            };
            if let Some(arguments) = top.map(arguments) {
                is_free_space_response = arguments.contains("path") && arguments.contains(size);
                is_torrent = arguments.contains("torrents");
            }
        }

        Self {
            style,
            is_request,
            is_response,
            is_success,
            is_torrent,
            is_free_space_response,
            was_json_rpc,
        }
    }

    fn is_rpc(&self) -> bool {
        self.is_request || self.is_response
    }

    /// Returns the new form of `key`, or `None` if it stays the same.
    fn convert_key(&self, key: &str) -> Option<&'static str> {
        let converted = match (key, self.style) {
            // Version 4 spells this one differently in torrents and in the session.
            ("downloadDir" | "download-dir" | "download_dir", style) if self.is_rpc() => {
                match style {
                    Style::Tr5 => "download_dir",
                    Style::Tr4 if self.is_torrent => "downloadDir",
                    Style::Tr4 => "download-dir",
                }
            }
            // Version 4 uses `totalSize` for torrents, but not for free space.
            ("total_size" | "totalSize", _) if self.is_free_space_response => "total_size",
            // Accepted when reading, but never written.
            ("ratio_limit", Style::Tr5) if !self.is_rpc() => "seed_ratio_limit",
            ("ratio_limit_enabled", Style::Tr5) if !self.is_rpc() => "seed_ratio_limited",
            (_, Style::Tr5) => TO_CURRENT.get(key)?,
            (_, Style::Tr4) if self.is_rpc() => TO_LEGACY_RPC.get(key)?,
            (_, Style::Tr4) => TO_LEGACY_FILE.get(key)?,
        };
        (converted != key).then_some(converted)
    }

    /// Converts strings that are really keys or enum values. `parent` is the key they are under.
    fn convert_string(&self, parent: &str, text: &str) -> Option<&'static str> {
        if self.is_rpc() {
            return match parent {
                "method" | "fields" | "ids" | "torrents" => self.convert_key(text),
                _ => None,
            };
        }

        let table = match parent {
            "sort_mode" | "sort-mode" => &SORT_MODES[..],
            "filter_mode" | "filter-mode" => &FILTER_MODES[..],
            "statusbar_stats" | "statusbar-stats" => &STATUSBAR_STATS[..],
            _ => return None,
        };
        let (current, legacy) = table
            .iter()
            .find(|(current, legacy)| text == *current || text == *legacy)?;
        Some(match self.style {
            Style::Tr5 => current,
            Style::Tr4 => legacy,
        })
    }

    fn convert_keys(&self, parent: &str, value: &mut Variant) {
        match value {
            Variant::Bytes(_) => {
                if let Some(text) = value
                    .as_str()
                    .and_then(|text| self.convert_string(parent, text))
                {
                    *value = text.into();
                }
            }
            Variant::List(list) => {
                for item in list {
                    self.convert_keys(parent, item);
                }
            }
            Variant::Map(map) => {
                for i in 0..map.len() {
                    let key = map.entry_mut(i).0.clone();
                    let new_key = self.convert_key(&key).map_or(key.clone(), Key::Borrowed);
                    if new_key != key {
                        map.rename(&key, new_key.clone());
                    }
                    self.convert_keys(&new_key, &mut map.entry_mut(i).1);
                }
            }
            _ => {}
        }
    }

    /// Settings files store the encryption mode as a number in version 4 and a word in version 5.
    fn convert_settings_encryption(&self, top: &mut Map) {
        const WORDS: [(EncryptionMode, &str); 3] = [
            (EncryptionMode::ClearPreferred, "allowed"),
            (EncryptionMode::EncryptionPreferred, "preferred"),
            (EncryptionMode::EncryptionRequired, "required"),
        ];

        let Some(old) = top.get("encryption") else {
            return;
        };
        let new: Option<Variant> = match self.style {
            Style::Tr4 => {
                let word = old.as_str();
                WORDS
                    .iter()
                    .find(|(_, text)| word == Some(text))
                    .map(|(mode, _)| Variant::from(*mode as u8))
            }
            Style::Tr5 => match old {
                Variant::Int(value) => WORDS
                    .iter()
                    .find(|(mode, _)| i64::from(*mode as u8) == *value)
                    .map(|(_, text)| Variant::from(*text)),
                _ => None,
            },
        };
        if let Some(new) = new {
            top.insert("encryption", new);
        }
    }

    /// Version 4 says "tolerated" where version 5 says "allowed".
    fn convert_rpc_encryption(&self, arguments: Option<&mut Variant>) {
        let (old, new) = match self.style {
            Style::Tr5 => ("tolerated", "allowed"),
            Style::Tr4 => ("allowed", "tolerated"),
        };
        if let Some(value) = arguments
            .and_then(Variant::as_map_mut)
            .and_then(|map| map.get_mut("encryption"))
            && value.as_str() == Some(old)
        {
            *value = new.into();
        }
    }

    /// Version 4 sends 0 and 1 for wanted files where version 5 sends booleans.
    fn convert_wanted(&self, value: Option<&mut Variant>) {
        let Some(list) = value.and_then(Variant::as_list_mut) else {
            return;
        };
        let converted: Option<Vec<Variant>> = list
            .iter()
            .map(|item| match self.style {
                Style::Tr5 => item.as_bool().map(Variant::from),
                Style::Tr4 => item
                    .as_i64()
                    .filter(|i| matches!(i, 0 | 1))
                    .map(Variant::from),
            })
            .collect();
        if let Some(converted) = converted {
            *list = converted;
        }
    }

    fn convert_wanted_in_response(&self, arguments: Option<&mut Variant>) {
        let Some(torrents) = arguments
            .and_then(Variant::as_map_mut)
            .and_then(|map| map.get_mut("torrents"))
            .and_then(Variant::as_list_mut)
        else {
            return;
        };

        match torrents.split_first_mut() {
            // Table format: the first row holds the field names.
            Some((Variant::List(names), rows)) => {
                if let Some(i) = names
                    .iter()
                    .position(|name| name.as_str() == Some("wanted"))
                {
                    for row in rows.iter_mut().filter_map(Variant::as_list_mut) {
                        self.convert_wanted(row.get_mut(i));
                    }
                }
            }
            Some((Variant::Map(_), _)) => {
                for torrent in torrents.iter_mut().filter_map(Variant::as_map_mut) {
                    self.convert_wanted(torrent.get_mut("wanted"));
                }
            }
            _ => {}
        }
    }

    /// Converts the envelope between JSON-RPC 2.0 and the version 4 protocol.
    fn convert_envelope(&self, top: &mut Map) {
        match self.style {
            Style::Tr5 => {
                top.try_insert("jsonrpc", json_rpc::VERSION);
                if !self.was_json_rpc && top.value::<i64>("tag").is_none() {
                    top.remove("tag");
                }
                top.rename("tag", "id");
            }
            Style::Tr4 => {
                top.remove("jsonrpc");
                top.rename("id", "tag");
                if self.was_json_rpc && !matches!(top.get("tag"), Some(Variant::Int(_))) {
                    top.remove("tag");
                }
            }
        }

        if self.is_response {
            match (self.style, self.is_success, self.was_json_rpc) {
                (Style::Tr4, true, true) => {
                    top.rename("result", "arguments");
                    top.try_insert("result", "success");
                    self.convert_wanted_in_response(top.get_mut("arguments"));
                    self.convert_rpc_encryption(top.get_mut("arguments"));
                }
                (Style::Tr5, true, false) => {
                    top.remove("result");
                    top.rename("arguments", "result");
                    self.convert_wanted_in_response(top.get_mut("result"));
                    self.convert_rpc_encryption(top.get_mut("result"));
                }
                (Style::Tr4, false, _) => error_to_legacy(top),
                (Style::Tr5, false, false) => error_to_json_rpc(top),
                _ => {}
            }
        }

        if self.is_request {
            let (old, new) = match self.style {
                Style::Tr5 => ("arguments", "params"),
                Style::Tr4 => ("params", "arguments"),
            };
            top.rename(old, new);
            self.convert_rpc_encryption(top.get_mut(new));
        }
    }
}

/// Moves the most specific message in `error` to `result`.
fn error_to_legacy(top: &mut Map) {
    if let Some(Variant::Map(_)) = top.get("error")
        && let Some(Variant::Map(mut error)) = top.remove("error")
    {
        if error.value("code") == Some(ErrorCode::MethodNotFound.code()) {
            top.try_insert("result", METHOD_NOT_FOUND_LEGACY);
        }
        if let Some(Variant::Map(mut data)) = error.remove("data") {
            // Keys were converted before this, so it has its version 4 spelling.
            if let Some(message) = data.str("errorString") {
                top.try_insert("result", message);
            }
            if let Some(result) = data.remove("result") {
                top.try_insert("arguments", result);
            }
        }
        if let Some(message) = error.str("message") {
            top.try_insert("result", message);
        }
    }
    top.try_insert("arguments", Map::new());
}

/// Builds an `error` object from the message in `result`.
fn error_to_json_rpc(top: &mut Map) {
    let result = top.remove("result");
    let message = result
        .as_ref()
        .and_then(Variant::as_str)
        .unwrap_or("unknown error");
    let code = guess_error_code(message);

    let mut data = Map::new();
    if message != code.message() && message != METHOD_NOT_FOUND_LEGACY {
        data.insert("error_string", message);
    }
    if let Some(Variant::Map(arguments)) = top.remove("arguments")
        && !arguments.is_empty()
    {
        data.insert("result", arguments);
    }

    let mut error = Map::new();
    error.insert("code", code.code());
    error.insert("message", code.message());
    if !data.is_empty() {
        error.insert("data", data);
    }
    top.try_insert("error", error);
}

/// Converts a whole document. Anything that is not a map is left alone.
pub fn convert(value: &mut Variant, style: Style) {
    let Variant::Map(top) = value else { return };
    let context = Context::new(top, style);
    context.convert_keys("", value);

    let Variant::Map(top) = value else { return };
    if context.is_rpc() {
        context.convert_envelope(top);
    } else {
        context.convert_settings_encryption(top);
    }
}

/// Converts data read from a file or a client to version 5 keys.
pub fn convert_incoming(value: &mut Variant) {
    convert(value, Style::Tr5);
}

/// Converts data to the style used for writing files.
pub fn convert_outgoing(value: &mut Variant) {
    convert(value, Style::for_output());
}
