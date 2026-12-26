//! `torrent_get`: what clients can ask about torrents.

use tr_base::types::{Direction, PeerFrom, TorrentId};
use tr_core::session::{FileView, Session, TorrentStat};
use tr_core::torrent::Torrent;
use tr_crypto::encoding::to_base64;
use tr_variant::json_rpc::ErrorCode;
use tr_variant::{Map, Variant};

use crate::dispatch::{
    Failure, Outcome, find_torrents, is_recently_active, kilobytes, recent_cutoff,
};

/// Everything about one torrent. Lists are only made if they are asked for.
struct Source<'a> {
    session: &'a mut Session,
    id: TorrentId,
    stat: TorrentStat,
}

type Getter = fn(&mut Source) -> Variant;

impl Source<'_> {
    /// Reads something from the torrent itself.
    fn torrent<R: Default>(&self, read: impl FnOnce(&Torrent) -> R) -> R {
        self.session.torrent(self.id).map(read).unwrap_or_default()
    }

    fn files(&self, read: impl Fn(FileView) -> Variant) -> Variant {
        let files = self.session.torrent(self.id).map(|torrent| {
            let files = 0..torrent.meta().files.len();
            files.map(|file| read(self.session.file_view(torrent, file))).collect()
        });
        Variant::List(files.unwrap_or_default())
    }
}

fn map<const N: usize>(entries: [(&'static str, Variant); N]) -> Variant {
    Variant::Map(entries.into_iter().collect())
}

fn list(items: impl IntoIterator<Item = Variant>) -> Variant {
    Variant::List(items.into_iter().collect())
}

/// Trackers may have told a number, or not.
fn count(count: Option<i64>) -> Variant {
    Variant::Int(count.unwrap_or(-1))
}

const FIELDS: [(&str, Getter); 81] = [
    ("activity_date", |t| t.stat.dates.active.into()),
    ("added_date", |t| t.stat.dates.added.into()),
    ("availability", availability),
    ("bandwidth_priority", |t| t.torrent(|torrent| torrent.priority() as i8).into()),
    ("bytes_completed", |t| t.files(|file| file.have.into())),
    ("comment", |t| t.torrent(|torrent| torrent.meta().comment.clone()).into()),
    ("corrupt_ever", |t| t.stat.corrupt.into()),
    ("creator", |t| t.torrent(|torrent| torrent.meta().creator.clone()).into()),
    ("date_created", |t| t.torrent(|torrent| torrent.meta().date_created).into()),
    ("desired_available", |t| t.stat.desired_available.into()),
    ("done_date", |t| t.stat.dates.done.into()),
    ("download_dir", |t| {
        t.torrent(|torrent| torrent.download_dir().to_string_lossy().into_owned()).into()
    }),
    ("download_limit", |t| limit(t, Direction::Down)),
    ("download_limited", |t| t.torrent(|torrent| torrent.limit(Direction::Down).is_enabled).into()),
    ("downloaded_ever", |t| t.stat.downloaded.into()),
    ("edit_date", |t| t.stat.dates.edited.into()),
    ("error", |t| t.stat.error_code.into()),
    ("error_string", |t| t.stat.error_text.as_str().into()),
    ("eta", |t| t.stat.eta.code().into()),
    ("eta_idle", |t| t.stat.eta_idle.code().into()),
    ("file_count", |t| t.torrent(|torrent| torrent.meta().files.len()).into()),
    ("file_stats", |t| {
        t.files(|file| {
            map([
                ("bytes_completed", file.have.into()),
                ("priority", (file.priority as i8).into()),
                ("wanted", file.is_wanted.into()),
            ])
        })
    }),
    ("files", |t| {
        t.files(|file| {
            map([
                ("begin_piece", file.pieces.start.into()),
                ("bytes_completed", file.have.into()),
                ("end_piece", file.pieces.end.into()),
                ("length", file.size.into()),
                ("name", file.name.into()),
            ])
        })
    }),
    ("group", |t| t.torrent(|torrent| torrent.group().to_owned()).into()),
    ("hash_string", |t| t.torrent(|torrent| torrent.meta().info_hash_string()).into()),
    ("have_unchecked", |t| t.stat.have_unchecked.into()),
    ("have_valid", |t| t.stat.have_valid.into()),
    ("honors_session_limits", |t| t.torrent(Torrent::honors_session_limits).into()),
    ("id", |t| t.id.into()),
    ("is_finished", |t| t.stat.is_finished.into()),
    ("is_private", |t| t.torrent(Torrent::is_private).into()),
    ("is_stalled", |t| t.stat.is_stalled.into()),
    ("labels", |t| t.torrent(|torrent| torrent.labels().to_vec()).into()),
    ("left_until_done", |t| t.stat.left_until_done.into()),
    ("magnet_link", |t| t.torrent(|torrent| torrent.meta().link()).into()),
    ("manual_announce_time", |t| {
        // Without a tracker that is in contact with us, there is no such time.
        t.session.next_manual_announce(t.id).unwrap_or(-1).into()
    }),
    ("max_connected_peers", |t| t.torrent(Torrent::peer_limit).into()),
    ("metadata_percent_complete", |t| t.stat.metadata_percent.into()),
    ("name", |t| t.torrent(|torrent| torrent.name().to_owned()).into()),
    ("peer_limit", |t| t.torrent(Torrent::peer_limit).into()),
    ("peers", peers),
    ("peers_connected", |t| t.stat.peers_connected.into()),
    ("peers_from", peers_from),
    ("peers_getting_from_us", |t| t.stat.peers_getting_from_us.into()),
    ("peers_sending_to_us", |t| t.stat.peers_sending_to_us.into()),
    ("percent_complete", |t| t.stat.percent_complete.into()),
    ("percent_done", |t| t.stat.percent_done.into()),
    ("piece_count", |t| t.torrent(|torrent| torrent.block_info().piece_count()).into()),
    ("piece_size", |t| t.torrent(|torrent| torrent.block_info().standard_piece_size()).into()),
    ("pieces", |t| {
        let pieces = |torrent: &Torrent| to_base64(&torrent.completion().pieces().to_bytes());
        t.torrent(pieces).into()
    }),
    ("primary_mime_type", |t| t.torrent(|torrent| torrent.meta().files.primary_mime_type()).into()),
    ("priorities", |t| t.files(|file| (file.priority as i8).into())),
    ("queue_position", |t| t.stat.queue_position.into()),
    ("rate_download", |t| t.stat.download_speed.base_quantity().into()),
    ("rate_upload", |t| t.stat.upload_speed.base_quantity().into()),
    ("recheck_progress", |t| f64::from(t.stat.verify_progress).into()),
    ("seconds_downloading", |t| t.stat.seconds_downloading.into()),
    ("seconds_seeding", |t| t.stat.seconds_seeding.into()),
    ("seed_idle_limit", |t| t.torrent(|torrent| torrent.idle_limit().1).into()),
    ("seed_idle_mode", |t| t.torrent(|torrent| torrent.idle_limit().0 as u8).into()),
    ("seed_ratio_limit", |t| t.torrent(|torrent| torrent.ratio_limit().1).into()),
    ("seed_ratio_mode", |t| t.torrent(|torrent| torrent.ratio_limit().0 as u8).into()),
    ("sequential_download", |t| t.torrent(Torrent::is_sequential).into()),
    ("sequential_download_from_piece", |t| t.torrent(Torrent::sequential_from).into()),
    ("size_when_done", |t| t.stat.size_when_done.into()),
    ("source", |t| t.torrent(|torrent| torrent.meta().source.clone()).into()),
    ("start_date", |t| t.stat.dates.started.into()),
    ("status", |t| (t.stat.activity as u8).into()),
    ("torrent_file", |t| {
        let path = |torrent: &Torrent| t.session.torrent_file(torrent);
        t.torrent(path).to_string_lossy().into_owned().into()
    }),
    ("total_size", |t| t.torrent(|torrent| torrent.block_info().total_size()).into()),
    ("tracker_list", |t| t.torrent(|torrent| torrent.meta().trackers.to_string()).into()),
    ("tracker_stats", tracker_stats),
    ("trackers", trackers),
    ("upload_limit", |t| limit(t, Direction::Up)),
    ("upload_limited", |t| t.torrent(|torrent| torrent.limit(Direction::Up).is_enabled).into()),
    ("upload_ratio", |t| t.stat.upload_ratio.into()),
    ("uploaded_ever", |t| t.stat.uploaded.into()),
    ("wanted", |t| t.files(|file| file.is_wanted.into())),
    ("webseeds", |t| t.torrent(|torrent| torrent.meta().webseeds.clone()).into()),
    ("webseeds_ex", webseeds),
    ("webseeds_sending_to_us", |t| t.stat.webseeds_sending_to_us.into()),
];

fn limit(t: &mut Source, direction: Direction) -> Variant {
    t.torrent(|torrent| kilobytes(torrent.limit(direction).speed)).into()
}

fn availability(t: &mut Source) -> Variant {
    let piece_count = t.torrent(|torrent| torrent.block_info().piece_count()) as usize;
    let bars = t.session.availability(t.id, piece_count);
    list(bars.into_iter().map(|count| match count {
        None => Variant::Int(-1),
        Some(count) => count.into(),
    }))
}

fn peers(t: &mut Source) -> Variant {
    list(t.session.peer_views(t.id).into_iter().map(|peer| {
        map([
            ("address", peer.address.address.to_string().into()),
            ("client_is_choked", peer.we_are_choked.into()),
            ("client_is_interested", peer.we_are_interested.into()),
            ("client_name", peer.client.into()),
            ("peer_id", to_base64(&peer.peer_id).into()),
            ("flag_str", peer.flags.into()),
            ("is_downloading_from", peer.is_downloading_from.into()),
            ("is_encrypted", peer.is_encrypted.into()),
            ("is_incoming", peer.is_incoming.into()),
            ("is_utp", peer.is_utp.into()),
            ("is_uploading_to", peer.is_uploading_to.into()),
            ("supports_holepunch", peer.supports_holepunch.into()),
            ("peer_is_choked", peer.peer_is_choked.into()),
            ("peer_is_interested", peer.peer_is_interested.into()),
            ("port", peer.address.port.into()),
            ("progress", f64::from(peer.progress).into()),
            ("rate_to_client", peer.rate_to_us.base_quantity().into()),
            ("rate_to_peer", peer.rate_to_peer.base_quantity().into()),
            ("bytes_to_peer", peer.bytes_to_peer.into()),
            ("bytes_to_client", peer.bytes_to_us.into()),
        ])
    }))
}

fn peers_from(t: &mut Source) -> Variant {
    let from = |from| t.stat.peers_from.get(&from).copied().unwrap_or(0).into();
    map([
        ("from_cache", from(PeerFrom::Resume)),
        ("from_dht", from(PeerFrom::Dht)),
        ("from_holepunch", from(PeerFrom::Holepunch)),
        ("from_incoming", from(PeerFrom::Incoming)),
        ("from_lpd", from(PeerFrom::Lpd)),
        ("from_ltep", from(PeerFrom::Ltep)),
        ("from_pex", from(PeerFrom::Pex)),
        ("from_tracker", from(PeerFrom::Tracker)),
    ])
}

fn trackers(t: &mut Source) -> Variant {
    let trackers = t.torrent(|torrent| torrent.meta().trackers.clone());
    list(trackers.iter().map(|tracker| {
        map([
            ("announce", tracker.announce.as_str().into()),
            ("id", tracker.id.into()),
            ("scrape", tracker.scrape.as_deref().unwrap_or_default().into()),
            ("sitename", tracker.url().site_name().into()),
            ("tier", tracker.tier.into()),
        ])
    }))
}

fn tracker_stats(t: &mut Source) -> Variant {
    let Some(torrent) = t.session.torrent(t.id) else {
        return list([]);
    };
    list(t.session.trackers(torrent).into_iter().map(|tracker| {
        let announce = tracker.last_announce.as_ref();
        let scrape = tracker.last_scrape.as_ref();
        map([
            ("announce", tracker.announce_url.into()),
            ("announce_state", (tracker.announce_activity as u8).into()),
            ("download_count", count(tracker.downloads)),
            ("downloader_count", count(tracker.downloaders)),
            ("has_announced", announce.is_some().into()),
            ("has_scraped", scrape.is_some().into()),
            ("host", tracker.host_and_port.into()),
            ("id", tracker.id.into()),
            ("is_backup", tracker.is_backup.into()),
            ("last_announce_peer_count", tracker.last_peer_count.into()),
            (
                "last_announce_result",
                announce.map(|contact| contact.result.as_str()).unwrap_or_default().into(),
            ),
            ("last_announce_start_time", tracker.announce_started_at.into()),
            ("last_announce_succeeded", announce.is_some_and(|last| last.has_succeeded).into()),
            ("last_announce_time", announce.map_or(0, |contact| contact.at).into()),
            ("last_announce_timed_out", announce.is_some_and(|last| last.did_time_out).into()),
            (
                "last_scrape_result",
                scrape.map(|contact| contact.result.as_str()).unwrap_or_default().into(),
            ),
            ("last_scrape_start_time", tracker.scrape_started_at.into()),
            ("last_scrape_succeeded", scrape.is_some_and(|last| last.has_succeeded).into()),
            ("last_scrape_time", scrape.map_or(0, |contact| contact.at).into()),
            ("last_scrape_timed_out", scrape.is_some_and(|last| last.did_time_out).into()),
            ("leecher_count", count(tracker.leechers)),
            ("next_announce_time", tracker.next_announce_at.into()),
            ("next_scrape_time", tracker.next_scrape_at.into()),
            ("scrape", tracker.scrape_url.into()),
            ("scrape_state", (tracker.scrape_activity as u8).into()),
            ("seeder_count", count(tracker.seeders)),
            ("sitename", tracker.site_name.into()),
            ("tier", tracker.tier.into()),
        ])
    }))
}

fn webseeds(t: &mut Source) -> Variant {
    list(t.session.webseed_views(t.id).into_iter().map(|webseed| {
        map([
            ("url", webseed.url.into()),
            ("is_downloading", webseed.is_downloading.into()),
            ("download_bytes_per_second", webseed.speed.base_quantity().into()),
        ])
    }))
}

/// Describes a torrent with a few fields.
pub(crate) fn describe(session: &mut Session, id: TorrentId, names: &[&str]) -> Map {
    let Some(stat) = session.stat(id) else {
        return Map::new();
    };
    let mut source = Source { session, id, stat };
    let fields = FIELDS.iter().filter(|(name, _)| names.contains(name));
    fields.map(|(name, get)| (*name, get(&mut source))).collect()
}

pub(crate) fn get(session: &mut Session, params: &Map) -> Outcome {
    let mut result = Map::new();
    if is_recently_active(params) {
        result.insert("removed", session.removed_since(recent_cutoff()));
    }
    let names = params.list("fields").unwrap_or_default().iter().filter_map(Variant::as_str);
    let fields: Vec<_> =
        names.filter_map(|name| FIELDS.iter().find(|(field, _)| *field == name)).copied().collect();
    if fields.is_empty() {
        return Err(Failure::new(ErrorCode::InvalidParams, "no fields specified"));
    }

    // A table does not repeat the names for each torrent.
    let is_table = params.str("format") == Some("table");
    let mut torrents = Vec::new();
    if is_table {
        torrents.push(list(fields.iter().map(|(name, _)| (*name).into())));
    }
    for id in find_torrents(session, params) {
        let Some(stat) = session.stat(id) else {
            continue;
        };
        let mut source = Source { session, id, stat };
        torrents.push(if is_table {
            list(fields.iter().map(|(_, get)| get(&mut source)))
        } else {
            let values = fields.iter().map(|(name, get)| (*name, get(&mut source)));
            Variant::Map(values.collect())
        });
    }
    result.insert("torrents", Variant::List(torrents));
    Ok(result)
}
