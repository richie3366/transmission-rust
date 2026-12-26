//! Describes a torrent in one line.

use tr_base::num::truncate_float;
use tr_base::types::{RATIO_INF, RATIO_NA};
use tr_core::session::TorrentStat;
use tr_core::torrent::Activity;

fn ratio(ratio: f64) -> String {
    match ratio.trunc() {
        RATIO_NA => "None".to_owned(),
        RATIO_INF => "Inf".to_owned(),
        _ if ratio < 10.0 => format!("{ratio:.2}"),
        _ if ratio < 100.0 => format!("{ratio:.1}"),
        _ => format!("{ratio:.0}"),
    }
}

/// The part in percent. It is never rounded up, so 100 means that everything is there.
fn percent(part: f64, decimals: usize) -> String {
    format!("{:.decimals$}", truncate_float(100.0 * part, decimals))
}

/// Empty while the torrent waits for others.
pub fn describe(stat: &TorrentStat) -> String {
    match stat.activity {
        Activity::CheckWaiting => "Waiting to verify local files".to_owned(),
        Activity::Checking => format!(
            "Verifying local files ({}%, {}% valid)",
            percent(stat.verify_progress.into(), 2),
            percent(stat.percent_done, 2)
        ),
        Activity::Downloading => format!(
            "Progress: {}%, dl from {} of {} peers ({}), ul to {} ({}) [{}]",
            percent(stat.percent_done, 1),
            stat.peers_sending_to_us,
            stat.peers_connected,
            stat.download_speed,
            stat.peers_getting_from_us,
            stat.upload_speed,
            ratio(stat.upload_ratio)
        ),
        Activity::Seeding => format!(
            "Seeding, uploading to {} of {} peer(s), {} [{}]",
            stat.peers_getting_from_us,
            stat.peers_connected,
            stat.upload_speed,
            ratio(stat.upload_ratio)
        ),
        Activity::Stopped | Activity::DownloadWaiting | Activity::SeedWaiting => String::new(),
    }
}

/// What is wrong with the torrent, if anything.
pub fn problem(stat: &TorrentStat) -> Option<String> {
    let kind = match stat.error_code {
        1 => "Tracker gave a warning",
        2 => "Tracker gave an error",
        3 => "Error",
        _ => return None,
    };
    Some(format!("{kind}: {}", stat.error_text))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_are_short() {
        assert_eq!(ratio(RATIO_NA), "None");
        assert_eq!(ratio(1.234), "1.23");
        assert_eq!(ratio(12.34), "12.3");
        assert_eq!(ratio(123.4), "123");
        assert_eq!(percent(0.99999, 1), "99.9");
        assert_eq!(percent(1.0, 1), "100.0");
    }
}
