//! Turns answers into text. Scripts read it, so its form must not change.

use std::fmt::Write;

use tr_base::num::{format_percent, format_ratio, ratio};
use tr_base::values::{Memory, Scale, Speed, Storage};
use tr_crypto::encoding::from_base64;
use tr_variant::{Map, Variant};

/// Writing to a string cannot fail.
macro_rules! line {
    ($out:ident, $($arg:tt)*) => {{ let _ = writeln!($out, $($arg)*); }};
}

/// Prints a line with a value, if there is one.
macro_rules! line_if {
    ($out:ident, $value:expr, $text:literal) => {
        if let Some(value) = $value {
            line!($out, $text, value);
        }
    };
}

fn yes_no(value: bool) -> &'static str {
    if value { "Yes" } else { "No" }
}

fn unsigned(value: i64) -> u64 {
    value.try_into().unwrap_or(0)
}

/// Rounds big times to something short.
fn short_time(seconds: i64) -> String {
    const MINUTE: i64 = 60;
    const HOUR: i64 = 60 * MINUTE;
    const DAY: i64 = 24 * HOUR;
    const MONTH: i64 = 30 * DAY;
    const YEAR: i64 = 365 * DAY;
    match seconds {
        ..0 => "Unknown".to_owned(),
        0..MINUTE => format!("{seconds} sec"),
        MINUTE..HOUR => format!("{} min", seconds / MINUTE),
        HOUR..DAY => format!("{} hrs", seconds / HOUR),
        DAY..MONTH => format!("{} days", seconds / DAY),
        // This is less than a year, so the next unit starts with "0 years".
        _ if seconds < 12 * MONTH => format!("{} months", seconds / MONTH),
        _ if seconds < 1000 * YEAR => format!("{} years", seconds / YEAR),
        _ => "∞".to_owned(),
    }
}

/// Such as `2 hours, 5 minutes (7500 seconds)`.
fn long_time(seconds: i64) -> String {
    let total = seconds.max(0);
    let count = |count: i64, one: &str, many: &str| {
        format!("{count} {}", if count == 1 { one } else { many })
    };
    let days = total / 86400;
    let hours = total % 86400 / 3600;
    let minutes = total % 3600 / 60;
    let days_text = count(days, "day", "days");
    let hours_text = count(hours, "hour", "hours");
    let minutes_text = count(minutes, "minute", "minutes");
    let seconds_text = count(total % 60, "seconds", "seconds");
    // The second unit only matters if the first is small.
    let join = |amount: i64, first: String, next: i64, second: String| {
        if amount >= 4 || next == 0 { first } else { format!("{first}, {second}") }
    };
    let text = if days > 0 {
        join(days, days_text, hours, hours_text)
    } else if hours > 0 {
        join(hours, hours_text, minutes, minutes_text)
    } else if minutes > 0 {
        join(minutes, minutes_text, total % 60, seconds_text)
    } else {
        seconds_text
    };
    format!("{text} ({total} seconds)")
}

fn size(bytes: i64) -> String {
    match bytes {
        ..0 => "Unknown".to_owned(),
        0 => "None".to_owned(),
        _ => Storage::from_base(unsigned(bytes)).to_string(),
    }
}

fn ratio_text(ratio: f64) -> String {
    format_ratio(ratio, "None", "Inf")
}

/// The part of something that has a size, in percent. Nothing is complete from the start.
#[expect(clippy::cast_precision_loss, reason = "only a few digits are shown")]
fn percent(part: i64, whole: i64) -> String {
    format_percent(if whole == 0 { 100.0 } else { 100.0 * part as f64 / whole as f64 })
}

fn kilobytes(bytes: i64) -> f64 {
    Speed::from_base(unsigned(bytes)).count(Scale::Kilo)
}

fn kilo_speed(kilobytes: i64) -> String {
    Speed::new(unsigned(kilobytes), Scale::Kilo).to_string()
}

fn date(seconds: i64) -> String {
    let time = jiff::Timestamp::from_second(seconds).unwrap_or_default();
    time.to_zoned(jiff::tz::TimeZone::system()).strftime("%a %b %d %H:%M:%S %Y").to_string()
}

/// The text of `key`, unless it is empty.
fn text<'a>(map: &'a Map, key: &str) -> Option<&'a str> {
    map.str(key).filter(|text| !text.is_empty())
}

/// The number of `key`, unless it is zero.
fn number(map: &Map, key: &str) -> Option<i64> {
    map.value(key).filter(|number| *number != 0)
}

fn torrents(result: &Map) -> impl Iterator<Item = &Map> {
    result.list("torrents").into_iter().flatten().filter_map(Variant::as_map)
}

/// Prints each torrent, with an empty line after all but the last.
fn for_each_torrent(result: &Map, print: impl Fn(&Map) -> Option<String>) -> String {
    let torrents = result.list("torrents").unwrap_or_default();
    let mut out = String::new();
    for (index, torrent) in torrents.iter().enumerate() {
        if let Some(text) = torrent.as_map().and_then(&print) {
            out += &text;
            if index + 1 < torrents.len() {
                out.push('\n');
            }
        }
    }
    out
}

pub fn status(torrent: &Map) -> String {
    let checked = |text: &str| match torrent.value::<f64>("recheck_progress") {
        Some(progress) => format!("{text} ({:.0}%)", (progress * 100.0).floor()),
        None => text.to_owned(),
    };
    let count = |key: &str| torrent.value::<i64>(key).unwrap_or(0);
    let text = match torrent.value::<i64>("status") {
        None => "",
        Some(0) if torrent.value("is_finished") == Some(true) => "Finished",
        Some(0) => "Stopped",
        Some(1) => return checked("Will Verify"),
        Some(2) => return checked("Verifying"),
        Some(3 | 5) => "Queued",
        Some(4 | 6) => {
            let is_uploading = count("peers_getting_from_us") != 0;
            let is_downloading = count("peers_sending_to_us") != 0;
            match (is_uploading, is_downloading) {
                (true, true) => "Up & Down",
                (false, true) => "Downloading",
                (false, false) => "Idle",
                (true, false) if count("left_until_done") > 0 => "Uploading",
                (true, false) => "Seeding",
            }
        }
        Some(_) => "Unknown",
    };
    text.to_owned()
}

pub fn details(result: &Map) -> String {
    let mut out = String::new();
    for torrent in torrents(result) {
        line!(out, "NAME");
        line_if!(out, torrent.value::<i64>("id"), "  Id: {}");
        line_if!(out, torrent.str("name"), "  Name: {}");
        line_if!(out, torrent.str("hash_string"), "  Hash: {}");
        line_if!(out, torrent.str("magnet_link"), "  Magnet: {}");
        if let Some(labels) = torrent.list("labels") {
            let labels: Vec<_> = labels.iter().filter_map(Variant::as_str).collect();
            line!(out, "  Labels: {}", labels.join(", "));
        }
        line_if!(out, text(torrent, "group"), "  Bandwidth group: {}");
        line!(out, "");
        print_transfer(&mut out, torrent);
        line!(out, "");
        print_history(&mut out, torrent);
        line!(out, "");
        print_origins(&mut out, torrent);
        line!(out, "");
        print_limits(&mut out, torrent);
        line!(out, "");
    }
    out
}

fn print_transfer(out: &mut String, torrent: &Map) {
    let number = |key: &str| torrent.value::<i64>(key);
    line!(out, "TRANSFER");
    line!(out, "  State: {}", status(torrent));
    line_if!(out, torrent.str("download_dir"), "  Location: {}");
    if let Some(is_sequential) = torrent.value("sequential_download") {
        line!(out, "  Sequential Download: {}", yes_no(is_sequential));
        let piece = number("sequential_download_from_piece");
        line_if!(out, piece, "  Sequential Download from piece: {}");
    }
    let done = torrent.value::<f64>("percent_done").map(|done| format_percent(100.0 * done));
    line_if!(out, done, "  Percent Done: {}%");
    line_if!(out, number("eta").map(long_time), "  ETA: {}");
    let speed = |key: &str| number(key).map(|speed| Speed::from_base(unsigned(speed)));
    line_if!(out, speed("rate_download"), "  Download Speed: {}");
    line_if!(out, speed("rate_upload"), "  Upload Speed: {}");
    if let (Some(unchecked), Some(valid)) = (number("have_unchecked"), number("have_valid")) {
        let all = size(unchecked.saturating_add(valid));
        line!(out, "  Have: {all} ({} verified)", size(valid));
    }

    let wanted = number("size_when_done");
    if let Some(wanted) = wanted {
        let (available, left) = (number("desired_available"), number("left_until_done"));
        if wanted < 1 {
            line!(out, "  Availability: None");
        } else if let (Some(available), Some(left)) = (available, left) {
            let available = available.saturating_add(wanted).saturating_sub(left);
            line!(out, "  Availability: {}%", percent(available, wanted));
        }
        if let Some(total) = number("total_size") {
            line!(out, "  Total size: {} ({} wanted)", size(total), size(wanted));
        }
    }
    if let Some(downloaded) = number("downloaded_ever").map(size) {
        match number("corrupt_ever").filter(|corrupt| *corrupt != 0).map(size) {
            Some(corrupt) => {
                line!(
                    out,
                    "  Downloaded: {downloaded} (+{corrupt} discarded after failed checksum)"
                );
            }
            None => line!(out, "  Downloaded: {downloaded}"),
        }
    }
    if let Some(uploaded) = number("uploaded_ever") {
        line!(out, "  Uploaded: {}", size(uploaded));
        let ratio = wanted.map(|wanted| ratio(unsigned(uploaded), unsigned(wanted)));
        line_if!(out, ratio.map(ratio_text), "  Ratio: {}");
    }
    if let Some(error) = text(torrent, "error_string") {
        match number("error") {
            Some(1) => line!(out, "  Tracker gave a warning: {error}"),
            Some(2) => line!(out, "  Tracker gave an error: {error}"),
            Some(3) => line!(out, "  Error: {error}"),
            _ => {}
        }
    }
    if let (Some(all), Some(up), Some(down)) =
        (number("peers_connected"), number("peers_getting_from_us"), number("peers_sending_to_us"))
    {
        line!(out, "  Peers: connected to {all}, uploading to {up}, downloading from {down}");
    }
    let webseeds = torrent.list("webseeds").map_or(0, <[Variant]>::len);
    if webseeds > 0
        && let Some(active) = number("webseeds_sending_to_us")
    {
        line!(out, "  Web Seeds: downloading from {active} of {webseeds} web seeds");
    }
}

fn print_history(out: &mut String, torrent: &Map) {
    let date = |key: &str| number(torrent, key).map(date);
    let time = |key: &str| number(torrent, key).filter(|time| *time > 0).map(long_time);
    line!(out, "HISTORY");
    line_if!(out, date("added_date"), "  Date added:       {}");
    line_if!(out, date("done_date"), "  Date finished:    {}");
    line_if!(out, date("start_date"), "  Date started:     {}");
    line_if!(out, date("activity_date"), "  Latest activity:  {}");
    line_if!(out, time("seconds_downloading"), "  Downloading Time: {}");
    line_if!(out, time("seconds_seeding"), "  Seeding Time:     {}");
}

fn print_origins(out: &mut String, torrent: &Map) {
    line!(out, "ORIGINS");
    line_if!(out, number(torrent, "date_created").map(date), "  Date created: {}");
    let is_public = torrent.value("is_private").map(|is_private: bool| yes_no(!is_private));
    line_if!(out, is_public, "  Public torrent: {}");
    line_if!(out, text(torrent, "comment"), "  Comment: {}");
    line_if!(out, text(torrent, "creator"), "  Creator: {}");
    line_if!(out, text(torrent, "source"), "  Source: {}");
    line_if!(out, torrent.value::<i64>("piece_count"), "  Piece Count: {}");
    let piece_size = torrent.value("piece_size").map(|size| Memory::from_base(unsigned(size)));
    line_if!(out, piece_size, "  Piece Size: {}");
}

fn print_limits(out: &mut String, torrent: &Map) {
    let number = |key: &str| torrent.value::<i64>(key);
    let limit = |is_on: &str, limit: &str| {
        let (is_on, limit) = (torrent.value(is_on)?, number(limit)?);
        Some(if is_on { kilo_speed(limit) } else { "Unlimited".to_owned() })
    };
    // Whether a torrent has a limit of its own, or none at all.
    let mode = |key: &str, own: Option<String>| match number(key)? {
        0 => Some("Default".to_owned()),
        1 => own,
        2 => Some("Unlimited".to_owned()),
        _ => None,
    };
    line!(out, "LIMITS & BANDWIDTH");
    let down = limit("download_limited", "download_limit");
    line_if!(out, down, "  Download Limit: {}");
    line_if!(out, limit("upload_limited", "upload_limit"), "  Upload Limit: {}");
    let ratio = mode("seed_ratio_mode", torrent.value("seed_ratio_limit").map(ratio_text));
    line_if!(out, ratio, "  Ratio Limit: {}");
    let minutes = number("seed_idle_limit").map(|minutes| format!("{minutes} minutes"));
    line_if!(out, mode("seed_idle_mode", minutes), "  Idle Limit: {}");
    let honors = torrent.value("honors_session_limits").map(yes_no);
    line_if!(out, honors, "  Honors Session Limits: {}");
    line_if!(out, number("peer_limit"), "  Peer limit: {}");
    let priority = number("bandwidth_priority").map(|priority| match priority {
        -1 => "Low",
        0 => "Normal",
        1 => "High",
        _ => "Invalid",
    });
    line_if!(out, priority, "  Bandwidth Priority: {}");
}

pub fn files(result: &Map) -> String {
    let mut out = String::new();
    for torrent in torrents(result) {
        let list = |key: &str| torrent.list(key);
        let (Some(name), Some(files), Some(priorities), Some(wanted)) =
            (torrent.str("name"), list("files"), list("priorities"), list("wanted"))
        else {
            continue;
        };
        line!(out, "{name} ({} files):", files.len());
        line!(out, "{:>3}  {:>5} {:>8} {:>3} {:>9}  Name", "#", "Done", "Priority", "Get", "Size");
        for (index, ((file, priority), wanted)) in
            files.iter().zip(priorities).zip(wanted).enumerate()
        {
            let Some(file) = file.as_map() else {
                continue;
            };
            let (Some(have), Some(length), Some(name), Some(priority), Some(wanted)) = (
                file.value::<i64>("bytes_completed"),
                file.value::<i64>("length"),
                file.str("name"),
                priority.as_i64(),
                wanted.as_bool(),
            ) else {
                continue;
            };
            let priority = match priority {
                -1 => "Low",
                1 => "High",
                _ => "Normal",
            };
            line!(
                out,
                "{index:3}: {:>4}% {priority:<8} {:<3} {:9}  {name}",
                percent(have, length),
                yes_no(wanted),
                size(length)
            );
        }
    }
    out
}

pub fn peers(result: &Map) -> String {
    for_each_torrent(result, |torrent| {
        let mut out = String::new();
        let peers = torrent.list("peers")?;
        line!(
            out,
            "{:<40}  {:<12}  {:<5} {:>8}  {:>8}  Client",
            "Address",
            "Flags",
            "Done",
            "Down",
            "Up"
        );
        for peer in peers.iter().filter_map(Variant::as_map) {
            if let (
                Some(address),
                Some(client),
                Some(flags),
                Some(progress),
                Some(down),
                Some(up),
            ) = (
                peer.str("address"),
                peer.str("client_name"),
                peer.str("flag_str"),
                peer.value::<f64>("progress"),
                peer.value("rate_to_client").map(kilobytes),
                peer.value("rate_to_peer").map(kilobytes),
            ) {
                let done = format_percent(progress * 100.0);
                line!(out, "{address:<40}  {flags:<12}  {done:<5} {down:8.1}  {up:8.1}  {client}");
            }
        }
        Some(out)
    })
}

pub fn pieces(result: &Map) -> String {
    const PER_LINE: usize = 64;
    for_each_torrent(result, |torrent| {
        let count: usize = torrent.value::<i64>("piece_count")?.try_into().ok()?;
        let bytes = from_base64(torrent.str("pieces")?.as_bytes());
        let mut out = "  ".to_owned();
        let mut piece = 0;
        for byte in bytes {
            for bit in (0..8).rev().take(count.saturating_sub(piece)) {
                out.push(if byte >> bit & 1 == 1 { '1' } else { '0' });
                piece += 1;
            }
            out.push(' ');
            if piece % PER_LINE == 0 {
                out += "\n  ";
            }
        }
        out.push('\n');
        Some(out)
    })
}

pub fn port_test(result: &Map) -> String {
    let is_open = result.value("port_is_open").map(yes_no);
    is_open.map(|is_open| format!("Port is open: {is_open}\n")).unwrap_or_default()
}

pub fn blocklist(result: &Map) -> String {
    let size = result.value::<i64>("blocklist_size");
    size.map(|size| format!("Blocklist size: {size}\n")).unwrap_or_default()
}

pub fn list(result: &Map) -> String {
    let mut out = String::new();
    line!(
        out,
        "{:>6}   {:>5}  {:>9}  {:<9}  {:>8}  {:>8}  {:<5}  {:<11}  Name",
        "ID",
        "Done",
        "Have",
        "ETA",
        "Up",
        "Down",
        "Ratio",
        "Status"
    );
    let mut sorted: Vec<_> = torrents(result).collect();
    sorted.sort_by_key(|torrent| torrent.value::<i64>("added_date").unwrap_or(i64::MIN));

    let (mut total_have, mut total_up, mut total_down) = (0_i64, 0_i64, 0_i64);
    for torrent in sorted {
        let number = |key: &str| torrent.value::<i64>(key);
        let (
            (Some(id), Some(eta), Some(_), Some(ratio), Some(name)),
            (Some(up), Some(down), Some(wanted), Some(left)),
        ) = (
            (
                number("id"),
                number("eta"),
                number("status"),
                torrent.value("upload_ratio").map(ratio_text),
                torrent.str("name"),
            ),
            (
                number("rate_upload"),
                number("rate_download"),
                number("size_when_done"),
                number("left_until_done"),
            ),
        )
        else {
            continue;
        };
        let have = wanted.saturating_sub(left);
        let eta = if left != 0 || eta != -1 { short_time(eta) } else { "Done".to_owned() };
        let mark = if number("error").unwrap_or(0) == 0 { ' ' } else { '*' };
        let done =
            if wanted == 0 { "n/a".to_owned() } else { format!("{}%", percent(have, wanted)) };
        line!(
            out,
            "{id:>6}{mark}  {done:>5}  {:>9}  {eta:<9}  {:8.1}  {:8.1}  {ratio:>5}  {:<11}  {name}",
            size(have),
            kilobytes(up),
            kilobytes(down),
            status(torrent)
        );
        total_have = total_have.saturating_add(have);
        total_up = total_up.saturating_add(up);
        total_down = total_down.saturating_add(down);
    }
    line!(
        out,
        "Sum:            {:>9}             {:8.1}  {:8.1}",
        size(total_have),
        kilobytes(total_up),
        kilobytes(total_down)
    );
    out
}

/// `now` is the current time.
pub fn trackers(result: &Map, now: i64) -> String {
    for_each_torrent(result, |torrent| {
        let trackers = torrent.list("tracker_stats")?.iter().filter_map(Variant::as_map);
        Some(trackers.filter_map(|stats| tracker(stats, now)).collect())
    })
}

/// `None` if something is missing.
fn tracker(stats: &Map, now: i64) -> Option<String> {
    const INACTIVE: i64 = 0;
    const WAITING: i64 = 1;
    const QUEUED: i64 = 2;
    const ACTIVE: i64 = 3;

    let number = |key: &str| stats.value::<i64>(key);
    let flag = |key: &str| stats.value::<bool>(key);
    let since = |key: &str| number(key).map(|time| long_time(now - time));
    let until = |key: &str| number(key).map(|time| long_time(time - now));
    let tier = number("tier")?;
    let (announce_state, scrape_state) = (number("announce_state")?, number("scrape_state")?);
    let (seeders, leechers) = (number("seeder_count")?, number("leecher_count")?);
    let announced = since("last_announce_time")?;
    let scraped = since("last_scrape_time")?;
    let (is_backup, has_scraped) = (flag("is_backup")?, flag("has_scraped")?);

    let mut out = String::new();
    line!(out, "");
    line!(out, "  Tracker {}: {}", number("id")?, stats.str("host")?);
    if is_backup {
        line!(out, "  Backup on tier {tier}");
        return Some(out);
    }
    line!(out, "  Active in tier {tier}");

    if flag("has_announced")? && announce_state != INACTIVE {
        if flag("last_announce_succeeded")? {
            let count = number("last_announce_peer_count")?;
            line!(out, "  Got a list of {count} peers {announced} ago");
        } else if flag("last_announce_timed_out")? {
            line!(out, "  Peer list request timed out; will retry");
        } else {
            let error = stats.str("last_announce_result")?;
            line!(out, "  Got an error '{error}' {announced} ago");
        }
    }
    match announce_state {
        INACTIVE => line!(out, "  No updates scheduled"),
        WAITING => line!(out, "  Asking for more peers in {}", until("next_announce_time")?),
        QUEUED => line!(out, "  Queued to ask for more peers"),
        ACTIVE => {
            let time = since("last_announce_start_time")?;
            line!(out, "  Asking for more peers now... {time}");
        }
        _ => {}
    }

    if has_scraped {
        if flag("last_scrape_succeeded")? {
            line!(out, "  Tracker had {seeders} seeders and {leechers} leechers {scraped} ago");
        } else if flag("last_scrape_timed_out")? {
            line!(out, "  Tracker scrape timed out; will retry");
        } else {
            let error = stats.str("last_scrape_result")?;
            line!(out, "  Got a scrape error '{error}' {scraped} ago");
        }
    }
    match scrape_state {
        WAITING => line!(out, "  Asking for peer counts in {}", until("next_scrape_time")?),
        QUEUED => line!(out, "  Queued to ask for peer counts"),
        ACTIVE => {
            let time = since("last_scrape_start_time")?;
            line!(out, "  Asking for peer counts now... {time}");
        }
        _ => {}
    }
    Some(out)
}

pub fn session(result: &Map) -> String {
    let mut out = String::new();
    let number = |key: &str| result.value::<i64>(key);
    let flag = |key: &str| result.value(key).map(yes_no);
    line!(out, "VERSION");
    line_if!(out, result.str("version"), "  Daemon version: {}");
    line_if!(out, number("rpc_version"), "  RPC version: {}");
    line_if!(out, number("rpc_version_minimum"), "  RPC minimum version: {}");
    line!(out, "");
    line!(out, "CONFIG");
    line_if!(out, result.str("config_dir"), "  Configuration directory: {}");
    line_if!(out, result.str("download_dir"), "  Download directory: {}");
    line_if!(out, number("peer_port"), "  Listen port: {}");
    line_if!(out, flag("port_forwarding_enabled"), "  Port forwarding enabled: {}");
    let transports = result.list("preferred_transports");
    let transports: Option<Vec<_>> =
        transports.and_then(|names| names.iter().map(Variant::as_str).collect());
    let transports = transports.map(|names| names.join(", "));
    line_if!(out, transports, "  Transport protocol preference: {}");
    line_if!(out, flag("dht_enabled"), "  Distributed hash table enabled: {}");
    line_if!(out, flag("lpd_enabled"), "  Local peer discovery enabled: {}");
    line_if!(out, flag("pex_enabled"), "  Peer exchange allowed: {}");
    line_if!(out, result.str("encryption"), "  Encryption: {}");
    let cache = number("cache_size_mib").map(|size| Memory::new(unsigned(size), Scale::Mega));
    line_if!(out, cache, "  Maximum memory cache size: {}");
    line_if!(out, flag("sequential_download"), "  Sequential download: {}");
    out += &session_limits(result).unwrap_or_default();
    line!(out, "");
    line!(out, "MISC");
    line_if!(out, flag("start_added_torrents"), "  Autostart added torrents: {}");
    let trashes = flag("trash_original_torrent_files");
    line_if!(out, trashes, "  Delete automatically added torrents: {}");
    out
}

/// `None` if something is missing.
fn session_limits(result: &Map) -> Option<String> {
    let number = |key: &str| result.value::<i64>(key);
    let flag = |key: &str| result.value::<bool>(key);
    let is_alt = flag("alt_speed_enabled")?;
    let speed = |limit: &str, is_limited: &str, alt: &str| {
        let (limit, alt) = (kilo_speed(number(limit)?), kilo_speed(number(alt)?));
        let is_limited = flag(is_limited)?;
        let state = |is_on| if is_on { "Enabled" } else { "Disabled" };
        let current = match (is_alt, is_limited) {
            (true, _) => &alt,
            (false, true) => &limit,
            (false, false) => "Unlimited",
        };
        Some(format!(
            "{current} ({} limit: {limit}; {} turtle limit: {alt})",
            state(is_limited),
            state(is_alt)
        ))
    };
    let ratio = result.value("seed_ratio_limit").map(ratio_text)?;
    let ratio = if flag("seed_ratio_limited")? { ratio } else { "Unlimited".to_owned() };
    let idle = number("idle_seeding_limit").map(|minutes| format!("{minutes} minutes"))?;
    let idle = if flag("idle_seeding_limit_enabled")? { idle } else { "Unlimited".to_owned() };
    let up = speed("speed_limit_up", "speed_limit_up_enabled", "alt_speed_up")?;
    let down = speed("speed_limit_down", "speed_limit_down_enabled", "alt_speed_down")?;
    let (begin, end) = (number("alt_speed_time_begin")?, number("alt_speed_time_end")?);
    let days = number("alt_speed_time_day")?;

    let mut out = String::new();
    line!(out, "");
    line!(out, "LIMITS");
    line!(out, "  Peer limit: {}", number("peer_limit_global")?);
    line!(out, "  Default seed ratio limit: {ratio}");
    line!(out, "  Default idle seeding time limit: {idle}");
    line!(out, "  Upload speed limit: {up}");
    line!(out, "  Download speed limit: {down}");
    if flag("alt_speed_time_enabled")? {
        let _ = write!(
            out,
            "  Turtle schedule: {:02}:{:02} - {:02}:{:02}  ",
            begin / 60,
            begin % 60,
            end / 60,
            end % 60
        );
        for (bit, name) in ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"].iter().enumerate() {
            if days >> bit & 1 == 1 {
                let _ = write!(out, "{name} ");
            }
        }
        line!(out, "");
    }
    Some(out)
}

pub fn session_stats(result: &Map) -> String {
    let print = |key: &str, title: &str, has_count: bool| {
        let mut out = String::new();
        let stats = result.map(key)?;
        let number = |key: &str| stats.value::<i64>(key);
        let (up, down) = (number("uploaded_bytes")?, number("downloaded_bytes")?);
        let seconds = number("seconds_active")?;
        line!(out, "\n{title}");
        if has_count {
            line!(out, "  Started {} times", number("session_count")?);
        }
        line!(out, "  Uploaded:   {}", size(up));
        line!(out, "  Downloaded: {}", size(down));
        line!(out, "  Ratio:      {}", ratio_text(ratio(unsigned(up), unsigned(down))));
        line!(out, "  Duration:   {}", long_time(seconds));
        Some(out)
    };
    let current = print("current_stats", "CURRENT SESSION", false);
    let total = print("cumulative_stats", "TOTAL", true);
    current.unwrap_or_default() + &total.unwrap_or_default()
}

pub fn groups(result: &Map) -> String {
    let print = |group: &Map| {
        let speed = |is_on: &str, limit: &str| {
            let (is_on, limit) = (group.value(is_on)?, group.value(limit)?);
            Some(if is_on { kilo_speed(limit) } else { "unlimited".to_owned() })
        };
        let honors = group.value("honors_session_limits")?;
        Some(format!(
            "{}: Upload speed limit: {}, Download speed limit: {}, {} session bandwidth limits\n",
            group.str("name")?,
            speed("upload_limited", "upload_limit")?,
            speed("download_limited", "download_limit")?,
            if honors { "honors" } else { "does not honor" }
        ))
    };
    let groups = result.list("group").into_iter().flatten().filter_map(Variant::as_map);
    groups.filter_map(print).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_are_readable() {
        assert_eq!(short_time(-1), "Unknown");
        assert_eq!(short_time(59), "59 sec");
        assert_eq!(short_time(3600), "1 hrs");
        assert_eq!(short_time(31 * 86400), "1 months");
        assert_eq!(short_time(400 * 86400), "1 years");
        assert_eq!(short_time(i64::MAX), "∞");
        assert_eq!(long_time(-5), "0 seconds (0 seconds)");
        assert_eq!(long_time(61), "1 minute, 1 seconds (61 seconds)");
        assert_eq!(long_time(3 * 3600 + 120), "3 hours, 2 minutes (10920 seconds)");
        assert_eq!(long_time(4 * 3600 + 120), "4 hours (14520 seconds)");
        assert_eq!(long_time(86400), "1 day (86400 seconds)");
    }

    #[test]
    fn answers_without_the_expected_values_print_little() {
        let empty = Map::new();
        for print in [files, peers, pieces, port_test, blocklist, groups, session_stats, details] {
            assert_eq!(print(&empty), "");
        }
        let mut result = Map::new();
        let mut broken = Map::new();
        broken.insert("pieces", "!");
        broken.insert("piece_count", -1);
        broken.insert("tracker_stats", Variant::List(vec![Variant::Map(Map::new())]));
        result.insert("torrents", Variant::List(vec![Variant::Map(broken), 1.into()]));
        assert_eq!(pieces(&result), "");
        assert_eq!(trackers(&result, 0), "\n");
        assert_eq!(list(&result).lines().count(), 2);
    }
}
