//! Runs requests.

use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tr_base::error_text::text;
use tr_base::net::AddressFamily;
use tr_base::strings::strip;
use tr_base::types::{Direction, Timestamp, TorrentId};
use tr_base::values::{Scale, Speed};
use tr_core::queue::Queue;
use tr_core::session::Session;
use tr_core::shared::unix_time;
use tr_core::stats::Totals;
use tr_core::torrent::Activity;
use tr_net::web;
use tr_variant::json_rpc::{self, ErrorCode};
use tr_variant::{Map, Variant, api_compat, json};

use crate::{session_fields, torrent_add, torrent_fields, torrent_set};

/// Torrents that have changed in this many seconds are "recently active".
const RECENT_SECONDS: Timestamp = 60;
const PORT_TEST_TIMEOUT: Duration = Duration::from_secs(20);

/// Gets the response, or `None` if the client does not want one.
pub type Responder = Box<dyn FnOnce(Option<Variant>) + Send>;

/// Something that a client has asked for. Programs with a window can react to it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HookEvent {
    TorrentAdded(TorrentId),
    TorrentStarted(TorrentId),
    TorrentStopped(TorrentId),
    TorrentChanged(TorrentId),
    TorrentMoved(TorrentId),
    /// The files are deleted if the last value is true.
    TorrentRemoving(TorrentId, bool),
    SessionChanged,
    QueueChanged,
    /// The program should end.
    SessionClose,
}

/// What a program does with [`HookEvent`]s.
#[derive(Clone)]
pub struct Hook(Arc<dyn Fn(HookEvent) -> bool + Send + Sync>);

impl Hook {
    /// `action` runs in the session's thread. It returns true if it removes the torrent of a
    /// [`HookEvent::TorrentRemoving`] itself.
    pub fn new(action: impl Fn(HookEvent) -> bool + Send + Sync + 'static) -> Self {
        Self(Arc::new(action))
    }

    pub(crate) fn call(&self, event: HookEvent) -> bool {
        (self.0)(event)
    }
}

impl Default for Hook {
    fn default() -> Self {
        Self::new(|_| false)
    }
}

/// Why a method has failed.
#[derive(Debug)]
pub(crate) struct Failure {
    pub code: ErrorCode,
    /// More than the code says. Empty if there is nothing to add.
    pub message: String,
    /// What was found out before.
    pub result: Map,
}

impl Failure {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self { code, message: message.into(), result: Map::new() }
    }
}

impl From<ErrorCode> for Failure {
    fn from(code: ErrorCode) -> Self {
        Self::new(code, "")
    }
}

pub(crate) type Outcome = Result<Map, Failure>;

/// Sends the response to one request.
pub(crate) struct Reply {
    id: Option<Variant>,
    is_json_rpc: bool,
    respond: Responder,
}

fn error_response(id: Variant, failure: Failure) -> Map {
    let mut data = Map::new();
    if !failure.message.is_empty() {
        data.insert("error_string", failure.message);
    }
    if !failure.result.is_empty() {
        data.insert("result", failure.result);
    }
    let mut error = Map::new();
    error.insert("code", failure.code.code());
    error.insert("message", failure.code.message());
    if !data.is_empty() {
        error.insert("data", data);
    }
    let mut response = Map::new();
    response.insert("jsonrpc", json_rpc::VERSION);
    response.insert("error", error);
    response.insert("id", id);
    response
}

impl Reply {
    pub fn send(self, outcome: Outcome) {
        if self.is_json_rpc && self.id.is_none() {
            // This was a notification.
            (self.respond)(None);
            return;
        }
        let id = self.id.unwrap_or(Variant::Null);
        let response = match outcome {
            Ok(result) => {
                let mut response = Map::new();
                response.insert("jsonrpc", json_rpc::VERSION);
                response.insert("result", result);
                response.insert("id", id);
                response
            }
            Err(failure) => error_response(id, failure),
        };
        let mut response = response.into();
        if !self.is_json_rpc {
            api_compat::convert(&mut response, api_compat::Style::Tr4);
        }
        (self.respond)(Some(response));
    }
}

fn invalid_request(respond: Responder, message: &str) {
    let failure = Failure::new(ErrorCode::InvalidRequest, message);
    respond(Some(error_response(Variant::Null, failure).into()));
}

/// Runs a request that is still text.
pub fn execute_text(session: &mut Session, hook: &Hook, request: &[u8], respond: Responder) {
    match json::parse(request) {
        Ok(request) => execute(session, hook, request, respond),
        Err(error) => {
            let failure = Failure::new(ErrorCode::ParseError, error.to_string());
            respond(Some(error_response(Variant::Null, failure).into()));
        }
    }
}

/// Runs a request, or a list of them.
pub fn execute(session: &mut Session, hook: &Hook, request: Variant, respond: Responder) {
    match request {
        Variant::List(requests) => execute_batch(session, hook, requests, respond),
        request => execute_one(session, hook, request, respond, false),
    }
}

/// The responses to a list of requests. They may arrive in any order.
struct Batch {
    responses: Vec<Option<Variant>>,
    missing: usize,
    respond: Option<Responder>,
}

fn execute_batch(session: &mut Session, hook: &Hook, requests: Vec<Variant>, respond: Responder) {
    if requests.is_empty() {
        invalid_request(respond, "the list of requests is empty");
        return;
    }
    let batch = Arc::new(Mutex::new(Batch {
        responses: vec![None; requests.len()],
        missing: requests.len(),
        respond: Some(respond),
    }));
    for (index, request) in requests.into_iter().enumerate() {
        let batch = Arc::clone(&batch);
        let respond = move |response| {
            let mut batch = batch.lock().unwrap_or_else(PoisonError::into_inner);
            batch.responses[index] = response;
            batch.missing -= 1;
            if batch.missing == 0
                && let Some(respond) = batch.respond.take()
            {
                // Notifications have no response.
                let responses: Vec<_> = batch.responses.drain(..).flatten().collect();
                respond((!responses.is_empty()).then_some(Variant::List(responses)));
            }
        };
        execute_one(session, hook, request, Box::new(respond), true);
    }
}

fn execute_one(
    session: &mut Session,
    hook: &Hook,
    mut request: Variant,
    respond: Responder,
    is_batch: bool,
) {
    let Some(map) = request.as_map() else {
        let expected = if is_batch { "an Object" } else { "an Array or Object" };
        invalid_request(respond, &format!("request must be {expected}"));
        return;
    };
    let is_json_rpc = match map.get("jsonrpc").and_then(Variant::as_str) {
        Some(json_rpc::VERSION) => true,
        None if !is_batch => {
            api_compat::convert_incoming(&mut request);
            false
        }
        _ => {
            invalid_request(respond, "JSON-RPC version is not 2.0");
            return;
        }
    };
    let Some(map) = request.as_map() else {
        return;
    };
    let id = map.get("id").cloned();
    if matches!(id, Some(Variant::Bool(_) | Variant::List(_) | Variant::Map(_))) {
        invalid_request(respond, "id type must be String, Number, or Null");
        return;
    }
    let empty = Map::new();
    let params = map.map("params").unwrap_or(&empty);
    let method = map.str("method").unwrap_or_default();
    let is_notification = is_json_rpc && id.is_none();
    let reply = Reply { id, is_json_rpc, respond };
    let only_reads = matches!(
        method,
        "free_space" | "group_get" | "port_test" | "session_get" | "session_stats" | "torrent_get"
    );
    if is_notification && only_reads {
        // Nobody would see the result.
        reply.send(Ok(Map::new()));
        return;
    }
    call(session, hook, method, params, reply);
}

fn call(session: &mut Session, hook: &Hook, method: &str, params: &Map, reply: Reply) {
    let outcome = match method {
        // These answer later.
        "blocklist_update" => return update_blocklist(session, reply),
        "port_test" => return test_port(session, params, reply),
        "torrent_add" => return torrent_add::run(session, hook, params, reply),
        "torrent_rename_path" => return rename_path(session, params, reply),

        "free_space" => free_space(params),
        "group_get" => Ok(group_get(session, params)),
        "group_set" => group_set(session, params),
        "queue_move_bottom" => queue_move(session, hook, params, Queue::move_to_bottom),
        "queue_move_down" => queue_move(session, hook, params, Queue::move_down),
        "queue_move_top" => queue_move(session, hook, params, Queue::move_to_top),
        "queue_move_up" => queue_move(session, hook, params, Queue::move_up),
        "session_close" => {
            hook.call(HookEvent::SessionClose);
            Ok(Map::new())
        }
        "session_get" => Ok(session_fields::get(session, params)),
        "session_set" => session_fields::set(session, hook, params),
        "session_stats" => Ok(session_stats(session)),
        "torrent_get" => torrent_fields::get(session, params),
        "torrent_reannounce" => {
            for id in find_torrents(session, params) {
                if session.can_reannounce(id) {
                    session.reannounce(id);
                    hook.call(HookEvent::TorrentChanged(id));
                }
            }
            Ok(Map::new())
        }
        "torrent_remove" => {
            remove_torrents(session, hook, params);
            Ok(Map::new())
        }
        "torrent_set" => torrent_set::run(session, hook, params),
        "torrent_set_location" => set_location(session, hook, params),
        "torrent_start" => Ok(start_torrents(session, hook, params, Session::start)),
        "torrent_start_now" => Ok(start_torrents(session, hook, params, Session::start_now)),
        "torrent_stop" => {
            for id in find_torrents(session, params) {
                let activity = session.torrent(id).map(|torrent| session.activity(torrent));
                if activity.is_some_and(|activity| activity != Activity::Stopped) {
                    session.stop(id);
                    hook.call(HookEvent::TorrentStopped(id));
                }
            }
            Ok(Map::new())
        }
        "torrent_verify" => {
            for id in find_torrents(session, params) {
                session.verify(id);
                hook.call(HookEvent::TorrentChanged(id));
            }
            Ok(Map::new())
        }
        _ => Err(ErrorCode::MethodNotFound.into()),
    };
    reply.send(outcome);
}

// --- Torrents

pub(crate) fn is_recently_active(params: &Map) -> bool {
    params.str("ids") == Some("recently_active")
}

pub(crate) fn recent_cutoff() -> Timestamp {
    unix_time() - RECENT_SECONDS
}

/// Finds the torrents that a request is about. All of them, if it does not say.
pub(crate) fn find_torrents(session: &Session, params: &Map) -> Vec<TorrentId> {
    let all = || session.torrents().map(tr_core::torrent::Torrent::id).collect();
    let find = |value: &Variant| -> Vec<TorrentId> {
        if let Some(id) = value.as_i64() {
            let id = TorrentId::try_from(id).ok();
            return id.filter(|id| session.torrent(*id).is_some()).into_iter().collect();
        }
        match value.as_str() {
            Some("recently_active") => {
                // After a start, everything looks new.
                let cutoff = recent_cutoff().max(session.loaded_at());
                let torrents = session.torrents();
                torrents
                    .filter(|torrent| torrent.dates.changed > cutoff)
                    .map(tr_core::torrent::Torrent::id)
                    .collect()
            }
            Some(hash) => {
                let magnet = tr_metainfo::Magnet::parse(hash).ok();
                magnet.and_then(|magnet| session.find(&magnet.info_hash)).into_iter().collect()
            }
            None => Vec::new(),
        }
    };
    match params.get("ids") {
        None => all(),
        Some(Variant::List(ids)) => ids.iter().flat_map(find).collect(),
        Some(id) => find(id),
    }
}

fn queue_move(
    session: &mut Session,
    hook: &Hook,
    params: &Map,
    action: fn(&mut Queue, &[TorrentId]) -> Vec<TorrentId>,
) -> Outcome {
    let torrents = find_torrents(session, params);
    session.change_queue(|queue| action(queue, &torrents));
    for id in torrents {
        hook.call(HookEvent::TorrentChanged(id));
    }
    hook.call(HookEvent::QueueChanged);
    Ok(Map::new())
}

fn start_torrents(
    session: &mut Session,
    hook: &Hook,
    params: &Map,
    start: fn(&mut Session, TorrentId),
) -> Map {
    let mut torrents = find_torrents(session, params);
    // If not all of them fit in the queue, the first ones win.
    torrents.sort_by_key(|id| session.queue_position(*id));
    for id in torrents {
        if session.torrent(id).is_some_and(|torrent| !torrent.is_running) {
            start(session, id);
            hook.call(HookEvent::TorrentStarted(id));
        }
    }
    Map::new()
}

fn remove_torrents(session: &mut Session, hook: &Hook, params: &Map) {
    let deletes_files = params.value("delete_local_data").unwrap_or(false);
    for id in find_torrents(session, params) {
        if hook.call(HookEvent::TorrentRemoving(id, deletes_files)) {
            continue;
        }
        if deletes_files {
            session.remove_with_files(id, |path| {
                if path.is_dir() {
                    std::fs::remove_dir_all(path)
                } else {
                    std::fs::remove_file(path)
                }
            });
        } else {
            session.remove(id);
        }
    }
}

fn set_location(session: &mut Session, hook: &Hook, params: &Map) -> Outcome {
    let location = params
        .str("location")
        .ok_or_else(|| Failure::new(ErrorCode::InvalidParams, "no location"))?;
    if !Path::new(location).is_absolute() {
        let message = "new location path is not absolute";
        return Err(Failure::new(ErrorCode::PathNotAbsolute, message));
    }
    let moves = params.value("move").unwrap_or(false);
    for id in find_torrents(session, params) {
        // The torrent shows its own problems.
        session.set_location(id, Path::new(location), moves);
        hook.call(HookEvent::TorrentMoved(id));
    }
    Ok(Map::new())
}

fn rename_path(session: &mut Session, params: &Map, reply: Reply) {
    let [id] = find_torrents(session, params)[..] else {
        let message = "torrent_rename_path requires 1 torrent";
        reply.send(Err(Failure::new(ErrorCode::InvalidParams, message)));
        return;
    };
    let path = params.str("path").unwrap_or_default();
    let name = params.str("name").unwrap_or_default();
    let mut result = Map::new();
    result.insert("id", id);
    result.insert("path", path);
    result.insert("name", name);
    session.rename_path(id, path, name, move |_, outcome| {
        reply.send(match outcome {
            Ok(()) => Ok(result),
            Err(error) => {
                let message = text(&error);
                Err(Failure { code: ErrorCode::SystemError, message, result })
            }
        });
    });
}

// --- Session

fn session_stats(session: &Session) -> Map {
    let totals = |totals: Totals| {
        let mut map = Map::new();
        map.insert("downloaded_bytes", totals.downloaded);
        map.insert("files_added", totals.files_added);
        map.insert("seconds_active", totals.seconds_active);
        map.insert("session_count", totals.session_count);
        map.insert("uploaded_bytes", totals.uploaded);
        map
    };
    let now = unix_time();
    let stats = &session.shared().stats;
    let count = session.torrents().count();
    let running = session.torrents().filter(|torrent| torrent.is_running).count();
    let mut result = Map::new();
    result.insert("active_torrent_count", running);
    result.insert("cumulative_stats", totals(stats.cumulative(now)));
    result.insert("current_stats", totals(stats.current(now)));
    result.insert("download_speed", session.piece_speed(Direction::Down).base_quantity());
    result.insert("paused_torrent_count", count - running);
    result.insert("torrent_count", count);
    result.insert("upload_speed", session.piece_speed(Direction::Up).base_quantity());
    result
}

fn free_space(params: &Map) -> Outcome {
    let path = params.str("path").ok_or_else(|| {
        Failure::new(ErrorCode::InvalidParams, "directory path argument is missing")
    })?;
    if !Path::new(path).is_absolute() {
        return Err(Failure::new(ErrorCode::PathNotAbsolute, "directory path is not absolute"));
    }
    let space = tr_fs::platform::disk_space(Path::new(path));
    let size = |size: Option<u64>| size.map_or(Variant::Int(-1), Variant::from);
    let mut result = Map::new();
    result.insert("path", path);
    result.insert("size_bytes", size(space.as_ref().ok().map(|(free, _)| *free)));
    result.insert("total_size", size(space.as_ref().ok().map(|(_, total)| *total)));
    match space {
        Ok(_) => Ok(result),
        Err(error) => {
            let message = text(&error);
            Err(Failure { code: ErrorCode::SystemError, message, result })
        }
    }
}

#[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "whole kB/s")]
pub(crate) fn kilobytes(speed: Speed) -> u64 {
    speed.count(Scale::Kilo) as u64
}

fn group_get(session: &Session, params: &Map) -> Map {
    let names: Vec<&str> = match params.get("name") {
        Some(Variant::List(names)) => names.iter().filter_map(Variant::as_str).collect(),
        Some(name) => name.as_str().into_iter().collect(),
        None => Vec::new(),
    };
    let groups = session.groups();
    let groups = groups.filter(|group| names.is_empty() || names.contains(&group.name.as_str()));
    let groups = groups.map(|group| {
        let [up, down] = group.limits;
        let mut map = Map::new();
        map.insert("honors_session_limits", group.honors_session_limits);
        map.insert("name", group.name.as_str());
        map.insert("speed_limit_down", kilobytes(down.speed));
        map.insert("speed_limit_down_enabled", down.is_enabled);
        map.insert("speed_limit_up", kilobytes(up.speed));
        map.insert("speed_limit_up_enabled", up.is_enabled);
        Variant::from(map)
    });
    let mut result = Map::new();
    result.insert("group", Variant::List(groups.collect()));
    result
}

fn group_set(session: &mut Session, params: &Map) -> Outcome {
    let name = strip(params.str("name").unwrap_or_default());
    if name.is_empty() {
        return Err(Failure::new(ErrorCode::InvalidParams, "No group name given"));
    }
    session.update_group(name, |group| {
        for (direction, enabled_key, speed_key) in [
            (Direction::Up, "speed_limit_up_enabled", "speed_limit_up"),
            (Direction::Down, "speed_limit_down_enabled", "speed_limit_down"),
        ] {
            let limit = &mut group.limits[direction as usize];
            limit.is_enabled = params.value(enabled_key).unwrap_or(limit.is_enabled);
            if let Some(speed) = params.value(speed_key) {
                limit.speed = Speed::new(speed, Scale::Kilo);
            }
        }
        group.honors_session_limits =
            params.value("honors_session_limits").unwrap_or(group.honors_session_limits);
    });
    Ok(Map::new())
}

// --- Methods that need the network

/// Describes an HTTP status that is not a success. Zero stands for no answer at all.
pub(crate) fn http_failure(what: &str, status: u16) -> Failure {
    let reason = hyper::StatusCode::from_u16(status)
        .ok()
        .and_then(|status| status.canonical_reason())
        .unwrap_or(if status == 0 { "No Response" } else { "Unknown Error" });
    Failure::new(ErrorCode::HttpError, format!("Couldn't {what}: {reason} ({status})"))
}

fn test_port(session: &Session, params: &Map, reply: Reply) {
    let family = match params.str("ip_protocol") {
        None => None,
        Some("ipv4") => Some(AddressFamily::V4),
        Some("ipv6") => Some(AddressFamily::V6),
        Some(_) => {
            let message = "invalid ip protocol string";
            reply.send(Err(Failure::new(ErrorCode::InvalidParams, message)));
            return;
        }
    };
    let url = format!("https://portcheck.transmissionbt.com/{}", session.public_port());
    let request =
        web::Request { family, timeout: PORT_TEST_TIMEOUT, ..web::Request::new(url.as_str()) };
    let web = session.web();
    session.run_after(async move { web.fetch(request).await }, move |_, response| {
        let mut result = Map::new();
        let family = family.or(response
            .server
            .map(|server| if server.is_ipv4() { AddressFamily::V4 } else { AddressFamily::V6 }));
        if let Some(family) = family {
            let name = if family == AddressFamily::V4 { "ipv4" } else { "ipv6" };
            result.insert("ip_protocol", name);
        }
        if response.status != 200 {
            let failure = http_failure("test port", response.status);
            reply.send(Err(Failure { result, ..failure }));
            return;
        }
        result.insert("port_is_open", response.body.starts_with(b"1"));
        reply.send(Ok(result));
    });
}

/// Unpacks data that is compressed. Anything else stays as it is.
fn decompress(body: Vec<u8>) -> Vec<u8> {
    use std::io::Read;
    /// Far more than any blocklist needs.
    const MAX_LEN: u64 = 1 << 29;
    let mut text = Vec::new();
    match flate2::read::GzDecoder::new(&body[..]).take(MAX_LEN).read_to_end(&mut text) {
        Ok(_) => text,
        Err(_) => body,
    }
}

fn update_blocklist(session: &Session, reply: Reply) {
    let request = web::Request::new(session.session_settings().blocklist_url.as_str());
    let web = session.web();
    session.run_after(async move { web.fetch(request).await }, |session, response| {
        if response.status != 200 {
            reply.send(Err(http_failure("fetch blocklist", response.status)));
            return;
        }
        let outcome = match session.update_blocklist(&decompress(response.body)) {
            Some(count) => Ok([("blocklist_size", count)].into_iter().collect()),
            None => Err(ErrorCode::InvalidBlocklistData.into()),
        };
        reply.send(outcome);
    });
}
