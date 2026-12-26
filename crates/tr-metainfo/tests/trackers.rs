#![allow(clippy::unwrap_used)]

use tr_metainfo::raw::RawTorrent;
use tr_metainfo::trackers::{AnnounceList, announce_to_scrape};
use tr_metainfo::{Metainfo, TorrentFiles};

fn list(trackers: &[(&str, u32)]) -> AnnounceList {
    let mut list = AnnounceList::new();
    for (announce, tier) in trackers {
        list.add_to_tier(announce, *tier);
    }
    list
}

fn entries(list: &AnnounceList) -> Vec<(&str, u32)> {
    list.iter()
        .map(|tracker| (tracker.announce.as_str(), tracker.tier))
        .collect()
}

#[test]
fn adds_trackers() {
    let list = list(&[("https://example.org/announce", 2)]);
    let tracker = list.get(0).unwrap();
    assert_eq!("https://example.org/announce", tracker.announce);
    assert_eq!(
        Some("https://example.org/scrape"),
        tracker.scrape.as_deref()
    );
    assert_eq!(2, tracker.tier);
    assert_eq!("example.org", tracker.url().host);
    assert_eq!("example.org", tracker.url().authority);
    assert_eq!(443, tracker.url().port);
}

#[test]
fn groups_siblings_into_one_tier() {
    let list = list(&[
        ("https://example.org/announce", 1),
        ("http://example.org/announce", 2),
        ("udp://example.org:999/announce", 3),
    ]);
    let expected = [
        ("https://example.org/announce", 1),
        ("http://example.org/announce", 1),
        ("udp://example.org:999/announce", 1),
    ];
    assert_eq!(expected[..], entries(&list));
}

#[test]
fn derives_scrape_urls() {
    let tests = [
        (
            "https://www.example.com/announce",
            Some("https://www.example.com/scrape"),
        ),
        (
            "https://www.example.com/announce.php?k=1",
            Some("https://www.example.com/scrape.php?k=1"),
        ),
        ("https://www.example.com/foo", None),
        ("https://www.example.com/announce/foo", None),
        (
            "udp://www.example.com:999/",
            Some("udp://www.example.com:999/"),
        ),
        (
            "udp://www.example.com:999/announce",
            Some("udp://www.example.com:999/scrape"),
        ),
    ];
    for (announce, expected) in tests {
        assert_eq!(expected, announce_to_scrape(announce).as_deref());
    }
}

#[test]
fn rejects_duplicates_and_invalid_urls() {
    let mut list = AnnounceList::new();
    assert!(list.add("https://example.org/announce"));
    assert!(!list.add("https://example.org/announce"));
    assert!(!list.add("https://example.org:443/announce"));
    assert!(!list.add("telnet://example.org/announce"));
    assert_eq!(1, list.len());
}

#[test]
fn sorts_by_tier() {
    let list = list(&[
        ("https://www.backup-a.com/announce", 0),
        ("https://www.backup-b.com/announce", 1),
        ("https://www.backup-c.com/announce", 2),
        ("https://www.primary-a.com/announce", 0),
        ("https://www.primary-b.com/announce", 1),
        ("https://www.primary-c.com/announce", 2),
    ]);
    let expected = [
        ("https://www.backup-a.com/announce", 0),
        ("https://www.primary-a.com/announce", 0),
        ("https://www.backup-b.com/announce", 1),
        ("https://www.primary-b.com/announce", 1),
        ("https://www.backup-c.com/announce", 2),
        ("https://www.primary-c.com/announce", 2),
    ];
    assert_eq!(expected[..], entries(&list));

    let ids: std::collections::HashSet<_> = list.iter().map(|tracker| tracker.id).collect();
    assert_eq!(list.len(), ids.len());
}

#[test]
fn removes_trackers() {
    let announce = "https://www.example.com/announce";
    let mut list = list(&[(announce, 1)]);
    let id = list.get(0).unwrap().id;
    assert!(!list.remove_id(id.wrapping_add(1_000_000)));
    assert!(!list.remove("https://www.not-example.com/announce"));
    assert_eq!(1, list.len());
    assert!(list.clone().remove_id(id));
    assert!(list.remove(announce));
    assert!(list.is_empty());
}

#[test]
fn replaces_trackers() {
    let old = "https://www.example.com/1/announce";
    let original = list(&[(old, 1)]);
    let id = original.get(0).unwrap().id;

    for new in [
        "https://www.example.com/2/announce",
        "https://www.example.com/2/announce?pass=1999",
    ] {
        let mut list = original.clone();
        assert!(list.replace(id, new));
        assert_eq!([(new, 1)][..], entries(&list));
        assert!(!list.replace(id, old), "the ID changes with the URL");
    }

    let mut list = original.clone();
    assert!(!list.replace(id, "telnet://www.example.com/2/announce"));
    assert!(!list.replace(id, old));
    assert_eq!(original, list);
}

#[test]
fn parses_text() {
    let url = |name: &str| format!("https://www.example.com/{name}/announce");
    let (a, b, c) = (url("a"), url("b"), url("c"));
    let expected = format!("{a}\n\n{b}\n\n{c}\n");
    for text in [
        format!("{a}\n\n{b}\n\n{c}"),
        expected.clone(),
        format!("{a}\n\n\n\n{b}\n\n\n\n\n\n{c}\n"),
        format!("\n\n{a}  \n\n  \n\n{b}\n\n\n\n  {c}\n"),
        format!("{a}\r\n\r\n{b}\r\n\r\n{c}\r\n"),
    ] {
        let list = AnnounceList::parse(&text).unwrap();
        let expected_entries = [(a.as_str(), 0), (b.as_str(), 1), (c.as_str(), 2)];
        assert_eq!(expected_entries[..], entries(&list));
        assert_eq!(expected, list.to_string());
    }

    let text = format!(
        "{a}\n{b}\n\n{c}\n{}\n{}\n\n{}\n",
        url("d"),
        url("e"),
        url("f")
    );
    let list = AnnounceList::parse(&text).unwrap();
    assert_eq!(
        [0, 0, 1, 1, 1, 2][..],
        list.iter().map(|t| t.tier).collect::<Vec<_>>()
    );
    assert_eq!(text, list.to_string());

    assert_eq!(1, AnnounceList::parse(&a).unwrap().len());
    assert!(AnnounceList::parse("").unwrap().is_empty());
    assert_eq!(None, AnnounceList::parse(&format!("siojfaiojf\n{b}\n")));
    assert_eq!(None, AnnounceList::parse(&format!("{a}\n\r\n{a}")));
}

#[test]
fn extends_with_new_tiers() {
    let parse = |text: &str| AnnounceList::parse(text).unwrap();
    let base = "https://www.foo.com/announce\n\nhttps://www.bar.com/announce\n";
    for added in [
        "https://www.baz.com/announce\n",
        "https://www.baz.com/announce\nhttps://www.qux.com/announce\n",
        "https://www.baz.com/announce\n\nhttps://www.qux.com/announce\n",
    ] {
        let mut list = parse(base);
        list.extend(&parse(added));
        assert_eq!(format!("{base}\n{added}"), list.to_string());
    }
}

fn asset(name: &str) -> Vec<u8> {
    std::fs::read(format!("../../tests/assets/{name}")).unwrap()
}

#[test]
fn edits_torrent_files() {
    let trackers = list(&[
        ("https://www.example.com/a/announce", 0),
        ("https://www.example.com/b/announce", 1),
        ("https://www.example.com/c/announce", 2),
    ]);

    for name in [
        "Android-x86 8.1 r6 iso.torrent",
        "unordered-info-dict.torrent",
    ] {
        let original = asset(name);
        let mut raw = RawTorrent::parse(&original).unwrap();
        raw.set_trackers(&trackers);

        let before = Metainfo::parse(&original).unwrap();
        let after = Metainfo::parse(&raw.to_bytes()).unwrap();
        assert_eq!(trackers, after.trackers);
        assert_eq!(before.info_hash, after.info_hash, "{name}");
        assert_eq!(before.files, after.files);
        assert_eq!(before.date_created, after.date_created);

        let mut raw = RawTorrent::parse(&raw.to_bytes()).unwrap();
        raw.set_trackers(&AnnounceList::new());
        assert!(
            Metainfo::parse(&raw.to_bytes())
                .unwrap()
                .trackers
                .is_empty()
        );
    }

    for bad in ["", "i1e", "le", "3:abc", "d", "d1:ae"] {
        assert!(RawTorrent::parse(bad.as_bytes()).is_err(), "{bad}");
    }
}

#[test]
fn mime_types() {
    let metainfo = Metainfo::parse(&asset("alice_in_wonderland_librivox_archive.torrent")).unwrap();
    assert_eq!("audio/mpeg", metainfo.files.primary_mime_type());

    let mut files = TorrentFiles::new();
    assert_eq!("application/octet-stream", files.primary_mime_type());
    files.add("name/name.mp4", 4_500_000_000);
    files.add("name/name.info", 2048);
    files.add("name/SHA512sum", 139);
    assert_eq!("video/mp4", files.primary_mime_type());
}
