//! `torrent_set`: changes torrents.

use tr_base::strings::strip;
use tr_base::types::{Direction, FileIndex, LimitMode, Priority, TorrentId, TrackerId};
use tr_base::values::{Scale, Speed};
use tr_core::session::Session;
use tr_core::torrent::Torrent;
use tr_metainfo::AnnounceList;
use tr_variant::json_rpc::ErrorCode;
use tr_variant::{Map, Variant};

use crate::dispatch::{Failure, Hook, HookEvent, Outcome, find_torrents};

/// Reads labels, which must have a certain form.
pub(crate) fn parse_labels(labels: &[Variant]) -> Result<Vec<String>, Failure> {
    let parse = |label: &str| {
        let label = strip(label);
        let problem = if label.is_empty() {
            "labels cannot be empty"
        } else if label.contains(',') {
            // Scripts get all labels in one text.
            "labels cannot contain comma (,) character"
        } else {
            return Ok(label.to_owned());
        };
        Err(Failure::new(ErrorCode::InvalidParams, problem))
    };
    labels.iter().filter_map(Variant::as_str).map(parse).collect()
}

/// Reads file numbers. An empty list stands for all files.
fn parse_files(torrent: &Torrent, files: &[Variant]) -> Result<Vec<FileIndex>, Failure> {
    let count = torrent.meta().files.len();
    if files.is_empty() {
        return Ok((0..count).collect());
    }
    let parse = |file: i64| {
        let file = FileIndex::try_from(file).ok().filter(|file| *file < count);
        file.ok_or_else(|| ErrorCode::FileIndexOutOfRange.into())
    };
    files.iter().filter_map(Variant::as_i64).map(parse).collect()
}

/// Clients send numbers without knowing our limits.
fn to_u16(value: i64) -> u16 {
    value.clamp(0, u16::MAX.into()).try_into().unwrap_or(u16::MAX)
}

pub(crate) fn run(session: &mut Session, hook: &Hook, params: &Map) -> Outcome {
    let mut result = Ok(());
    for id in find_torrents(session, params) {
        set_plain_values(session, id, params);
        // The first problem is reported. What does not depend on it is still changed.
        let problems = [
            set_labels(session, id, params),
            set_files(session, id, params),
            set_sequential(session, id, params),
            set_trackers(session, id, params),
        ];
        result = problems.into_iter().fold(result, Result::and);
        hook.call(HookEvent::TorrentChanged(id));
    }
    result.map(|()| Map::new())
}

fn set_plain_values(session: &mut Session, id: TorrentId, params: &Map) {
    if let Some(priority) = params.value("bandwidth_priority").and_then(Priority::from_i64) {
        session.set_priority(id, priority);
    }
    if let Some(group) = params.str("group") {
        session.set_group(id, group);
    }
    if let Some(limit) = params.value("peer_limit") {
        session.set_peer_limit(id, to_u16(limit));
    }
    if let Some(honors) = params.value("honors_session_limits") {
        session.set_honors_session_limits(id, honors);
    }
    for (direction, limit_key, enabled_key) in [
        (Direction::Up, "upload_limit", "upload_limited"),
        (Direction::Down, "download_limit", "download_limited"),
    ] {
        let Some(old) = session.torrent(id).map(|torrent| torrent.limit(direction)) else {
            return;
        };
        let mut new = old;
        if let Some(speed) = params.value(limit_key) {
            new.speed = Speed::new(speed, Scale::Kilo);
        }
        new.is_enabled = params.value(enabled_key).unwrap_or(old.is_enabled);
        if new != old {
            session.set_speed_limit(id, direction, new);
        }
    }
    let Some((idle, ratio)) =
        session.torrent(id).map(|torrent| (torrent.idle_limit(), torrent.ratio_limit()))
    else {
        return;
    };
    let mode = |key| params.value(key).and_then(LimitMode::from_i64);
    let new_idle = (
        mode("seed_idle_mode").unwrap_or(idle.0),
        params.value("seed_idle_limit").map_or(idle.1, to_u16),
    );
    if new_idle != idle {
        session.set_idle_limit(id, new_idle.0, new_idle.1);
    }
    let new_ratio = (
        mode("seed_ratio_mode").unwrap_or(ratio.0),
        params.value("seed_ratio_limit").unwrap_or(ratio.1),
    );
    if new_ratio != ratio {
        session.set_ratio_limit(id, new_ratio.0, new_ratio.1);
    }
    if let Some(position) = params.value::<i64>("queue_position") {
        // Negative numbers mean the end, like any large number.
        let position = usize::try_from(position).unwrap_or(usize::MAX);
        session.change_queue(|queue| queue.set_position(id, position));
    }
}

fn set_labels(session: &mut Session, id: TorrentId, params: &Map) -> Result<(), Failure> {
    if let Some(labels) = params.list("labels") {
        session.set_labels(id, parse_labels(labels)?);
    }
    Ok(())
}

fn set_files(session: &mut Session, id: TorrentId, params: &Map) -> Result<(), Failure> {
    let files = |session: &Session, key: &str| {
        let files = params.list(key).zip(session.torrent(id));
        files.map(|(files, torrent)| parse_files(torrent, files)).transpose()
    };
    for (key, is_wanted) in [("files_unwanted", false), ("files_wanted", true)] {
        if let Some(files) = files(session, key)? {
            session.set_files_wanted(id, &files, is_wanted);
        }
    }
    for (key, priority) in [
        ("priority_high", Priority::High),
        ("priority_low", Priority::Low),
        ("priority_normal", Priority::Normal),
    ] {
        if let Some(files) = files(session, key)? {
            session.set_file_priorities(id, &files, priority);
        }
    }
    Ok(())
}

fn set_sequential(session: &mut Session, id: TorrentId, params: &Map) -> Result<(), Failure> {
    let Some(torrent) = session.torrent(id) else {
        return Ok(());
    };
    let (old, old_from) = (torrent.is_sequential(), torrent.sequential_from());
    let piece_count = torrent.block_info().piece_count();
    let is_sequential = params.value("sequential_download").unwrap_or(old);
    let from = params.value::<i64>("sequential_download_from_piece").map(|piece| {
        let piece = piece.try_into().ok().filter(|piece| *piece < piece_count);
        piece.ok_or_else(|| {
            let message = "piece to sequentially download from is outside pieces range";
            Failure::new(ErrorCode::PieceIndexOutOfRange, message)
        })
    });
    let new_from = from.as_ref().and_then(|from| from.as_ref().ok()).copied().unwrap_or(old_from);
    if (is_sequential, new_from) != (old, old_from) {
        session.set_sequential(id, is_sequential, new_from);
    }
    from.transpose().map(|_| ())
}

fn set_trackers(session: &mut Session, id: TorrentId, params: &Map) -> Result<(), Failure> {
    let mut result = Ok(());
    let mut change = |key: &str, apply: &dyn Fn(&mut AnnounceList, &[Variant])| {
        let current = session.torrent(id).map(|torrent| torrent.meta().trackers.clone());
        let (Some(items), Some(current)) = (params.list(key), current) else {
            return;
        };
        let mut new = current.clone();
        apply(&mut new, items);
        if new == current {
            result = Err(ErrorCode::SetAnnounceList.into());
        } else {
            // The torrent shows it if the change could not be saved.
            let _ = session.set_trackers(id, new);
        }
    };
    let tracker_id = |value: &Variant| value.as_i64().and_then(|id| TrackerId::try_from(id).ok());
    change("tracker_add", &|trackers, urls| {
        for url in urls.iter().filter_map(Variant::as_str) {
            trackers.add(url);
        }
    });
    change("tracker_remove", &|trackers, ids| {
        for id in ids.iter().filter_map(tracker_id) {
            trackers.remove_id(id);
        }
    });
    change("tracker_replace", &|trackers, items| {
        // Numbers and addresses take turns.
        for [id, url] in items.as_chunks().0 {
            if let (Some(id), Some(url)) = (tracker_id(id), url.as_str()) {
                trackers.replace(id, url);
            }
        }
    });
    if let Some(text) = params.str("tracker_list") {
        let is_ok = AnnounceList::parse(text)
            .is_some_and(|trackers| session.set_trackers(id, trackers).is_ok());
        if !is_ok {
            result = Err(ErrorCode::InvalidTrackerList.into());
        }
    }
    result
}
