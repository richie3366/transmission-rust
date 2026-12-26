#![allow(clippy::unwrap_used)]

use tr_crypto::encoding::{from_base64, to_hex};
use tr_metainfo::files::{NameRules, is_path_sanitized, sanitize_path};
use tr_metainfo::metainfo::Error;
use tr_metainfo::{Magnet, Metainfo};

fn asset(name: &str) -> Vec<u8> {
    std::fs::read(format!("../../tests/assets/{name}")).unwrap()
}

#[test]
fn magnet_round_trip() {
    let link = "magnet:?xt=urn:btih:14ffe5dd23188fd5cb53a1d47f1289db70abf31e\
                &dn=ubuntu_12_04_1_desktop_32_bit\
                &tr=http%3A%2F%2Ftracker.publicbt.com%2Fannounce\
                &tr=udp%3A%2F%2Ftracker.publicbt.com%3A80\
                &ws=http%3A%2F%2Ftransmissionbt.com";
    let magnet = Magnet::parse(link).unwrap();
    assert_eq!(2, magnet.trackers.len());
    assert_eq!(link, magnet.link());
    assert!(!Metainfo::from(magnet).has_files());
}

#[test]
fn magnet_spellings() {
    let hex = "d2354010a3ca4ade5b7427bb093a62a3899ff381";
    let base32 = "2I2UAEFDZJFN4W3UE65QSOTCUOEZ744B";
    let a = "tr=http%3A%2F%2Ftracker.openbittorrent.com%2Fannounce";
    let b = "http%3A%2F%2Ftracker.opentracker.org%2Fannounce";
    let ws = "ws=http%3A%2F%2Fserver.webseed.org%2Fpath%2Fto%2Ffile";
    for link in [
        format!("magnet:?xt=urn:btih:{hex}&dn=Display%20Name&{a}&tr={b}&{ws}"),
        format!("magnet:?xt=urn:btih:{hex}&empty&dn=Display%20Name&{a}&tr={b}&{ws}"),
        format!("magnet:?xt=urn:btih:{hex}&e&f&dn=Display%20Name&{a}&f&=&{ws}&tr={b}"),
        format!("magnet:?xt=urn:btih:{base32}&dn=Display%20Name&{a}&{ws}&tr.1={b}"),
        format!("magnet:///?xt=urn:btih:{hex}&dn=Display%20Name&{a}&tr={b}&{ws}"),
        format!("magnet:?xt=urn:btih:junk&xt=urn:btih:{hex}&dn=Display%20Name&{a}&tr={b}&{ws}"),
    ] {
        let magnet = Magnet::parse(&link).unwrap();
        assert_eq!(hex, magnet.info_hash_string());
        assert_eq!("Display Name", magnet.name);
        assert_eq!(
            ["http://server.webseed.org/path/to/file"],
            magnet.webseeds[..]
        );
        let trackers: Vec<_> = magnet
            .trackers
            .iter()
            .map(|t| (t.tier, t.announce.as_str(), t.scrape.as_deref().unwrap()))
            .collect();
        let expected = [
            (
                0,
                "http://tracker.openbittorrent.com/announce",
                "http://tracker.openbittorrent.com/scrape",
            ),
            (
                1,
                "http://tracker.opentracker.org/announce",
                "http://tracker.opentracker.org/scrape",
            ),
        ];
        assert_eq!(expected[..], trackers);
    }

    for text in [hex, base32] {
        let magnet = Magnet::parse(text).unwrap();
        assert_eq!(hex, magnet.info_hash_string());
        assert_eq!(hex, magnet.name);
        assert!(magnet.trackers.is_empty());
        assert!(magnet.webseeds.is_empty());
    }

    let v2 = "11".repeat(32);
    let link = format!("magnet:?xt=urn:btih:{hex}&xt=urn:btmh:1220{v2}");
    assert_eq!(
        v2,
        to_hex(&Magnet::parse(&link).unwrap().info_hash_v2.unwrap())
    );

    for bad in [
        "",
        "magnet:?dn=x",
        "magnet:?xt=urn:btih:xyz",
        "http://example.com/",
    ] {
        assert!(Magnet::parse(bad).is_err(), "{bad}");
    }
}

/// A torrent with two files, where the first has the given encoded path.
fn with_path(path: &str) -> String {
    format!(
        "d10:created by25:Transmission/2.82 (14160)13:creation datei1402280218e8:encoding5:UTF-8\
         4:infod5:filesld6:lengthi2e4:pathl{path}eed6:lengthi2e4:pathl5:b.txteee4:name3:foo\
         12:piece lengthi32768e6:pieces20:aaaaaaaaaaaaaaaaaaaa7:privatei0eee"
    )
}

#[test]
fn unusual_paths() {
    for (path, expected) in [
        ("5:a.txt", "foo/a.txt"),
        ("0:5:a.txt", "foo/a.txt"),
        ("5:a.txt0:", "foo/a.txt"),
        ("1:a0:1:b", "foo/a/b"),
        ("7:a/a.txt", "foo/a/a.txt"),
        ("1:.5:a.txt", "foo/_./a.txt"),
        ("5:a.txt1:.", "foo/a.txt/_."),
        ("2:..5:a.txt", "foo/_../a.txt"),
        ("5:a\nb\tc", "foo/a_b_c"),
    ] {
        let metainfo = Metainfo::parse(with_path(path).as_bytes()).unwrap();
        assert_eq!(expected, metainfo.files.path(0), "{path}");
    }
    let error = Metainfo::parse(with_path("0:0:").as_bytes()).unwrap_err();
    assert_eq!(Error::EmptyPath, error);
}

#[test]
fn rejects_malformed_torrents() {
    let ok = with_path("5:a.txt");
    assert!(Metainfo::parse(ok.as_bytes()).is_ok());
    let tests = [
        ("dhe".to_owned(), None),
        ("d10:longer than 10 characterse".to_owned(), None),
        ("d10:short".to_owned(), None),
        (String::new(), None),
        ("i1e".to_owned(), Some(Error::NotADictionary)),
        ("le".to_owned(), Some(Error::NotADictionary)),
        ("de".to_owned(), Some(Error::MissingInfo)),
        (
            ok.replacen("lengthi2e", "lengthi-2e", 1),
            Some(Error::FileSize(-2)),
        ),
        (ok.replace("i32768e", "i0e"), Some(Error::PieceLength(0))),
        (ok.replace("i32768e", "i-1e"), Some(Error::PieceLength(-1))),
        (
            ok.replace("lengthi2e", "lengthi9223372036854775807e")
                .replace("i32768e", "i1e"),
            Some(Error::PieceCount {
                expected: u64::MAX - 1,
                actual: 1,
            }),
        ),
    ];
    for (text, expected) in tests {
        let error = Metainfo::parse(text.as_bytes()).unwrap_err();
        assert!(expected.is_none_or(|expected| expected == error), "{text}");
    }
}

#[test]
fn error_messages() {
    for (name, expected) in [
        ("missing-pieces-key.torrent", "missing v1 metadata"),
        ("bad-pieces-key.torrent", "missing v1 metadata"),
        ("empty-pieces-key.torrent", "missing v1 metadata"),
        (
            "too-few-pieces.torrent",
            "'pieces' and torrent size mismatch: 7, 6",
        ),
        (
            "too-many-pieces.torrent",
            "'pieces' and torrent size mismatch: 5, 6",
        ),
        ("dup-pieces-key.torrent", "invalid duplicate 'pieces'"),
        (
            "invalid-pieces-length.torrent",
            "invalid 'pieces' size: 119",
        ),
    ] {
        assert_eq!(
            expected,
            Metainfo::parse(&asset(name)).unwrap_err().to_string()
        );
    }
    assert!(Metainfo::parse(&asset("perfect-pieces.torrent")).is_ok());
    let error = Metainfo::parse(&asset("dup-files.torrent")).unwrap_err();
    assert!(matches!(error, Error::DuplicatePath(_)));
}

#[test]
fn info_dictionary_position() {
    let input = asset("Android-x86 8.1 r6 iso.torrent");
    let metainfo = Metainfo::parse(&input).unwrap();
    assert_eq!(336..336 + 26583, metainfo.info_dict);
}

#[test]
fn info_hash_covers_original_bytes() {
    for (name, expected) in [
        (
            "unordered-info-dict.torrent",
            "e44a814ac5ed962f9181638d1136a6aface3f734",
        ),
        (
            "perfect-pieces.torrent",
            "efa7eb3dec5661698f353fde079418543a63e872",
        ),
    ] {
        assert_eq!(
            expected,
            Metainfo::parse(&asset(name)).unwrap().info_hash_string()
        );
    }
}

#[test]
fn legacy_magnet_file() {
    let metainfo = Metainfo::parse(&asset("gimp-2.10.32-1-arm64.dmg.torrent")).unwrap();
    assert!(!metainfo.name.is_empty());
    assert_ne!([0; 20], metainfo.info_hash);
}

#[test]
fn webseeds() {
    let debian = |folder: &str| {
        format!(
            "https://cdimage.debian.org/cdimage/{folder}/11.2.0//srv/cdbuilder.debian.org/dst/\
             deb-cd/weekly-builds/amd64/iso-dvd/debian-11.2.0-amd64-DVD-1.iso"
        )
    };
    for (name, expected) in [
        (
            "debian-11.2.0-amd64-DVD-1.iso.torrent",
            vec![debian("release"), debian("archive")],
        ),
        (
            "webseed-getright-list.torrent",
            vec![
                "http://www.webseed-one.com/".into(),
                "http://webseed-two.com/".into(),
            ],
        ),
        (
            "webseed-getright-string.torrent",
            vec!["http://www.webseed-one.com/".into()],
        ),
    ] {
        assert_eq!(expected, Metainfo::parse(&asset(name)).unwrap().webseeds);
    }
}

#[test]
fn names_that_are_not_utf8() {
    let metainfo = Metainfo::parse(&asset("bad-utf8-path.torrent")).unwrap();
    assert_eq!("bad-utf8-path/πfile.😀😀😀", metainfo.files.path(0));
    if cfg!(not(target_os = "macos")) {
        assert_eq!("bad-utf8-path/file\u{FFFD}.foo", metainfo.files.path(1));
    }
}

#[test]
fn sanitized_paths() {
    // whether the name is kept on Unix, and on every system
    let tests = [
        (".", false, false),
        ("..", false, false),
        ("COM1", true, false),
        ("COM1.txt", true, false),
        ("Com1", true, false),
        ("com1", true, false),
        ("aux.c", true, false),
        ("hell:o.txt", true, false),
        ("hell\to.txt", false, false),
        (".foo", true, true),
        ("com99.txt", true, true),
        ("com0", true, true),
        ("console", true, true),
        ("foo", true, true),
        ("a/b", true, true),
        ("hello#.txt", true, true),
    ];
    for (name, unix, all) in tests {
        assert_eq!(
            all,
            is_path_sanitized(name, NameRules::AllSystems),
            "{name}"
        );
        if cfg!(unix) {
            assert_eq!(
                unix,
                is_path_sanitized(name, NameRules::ThisSystem),
                "{name}"
            );
        }
    }
    for name in ["foo.", "foo..", " foo ", " foo", "foo "] {
        assert_eq!(
            cfg!(not(windows)),
            is_path_sanitized(name, NameRules::ThisSystem),
            "{name}"
        );
    }
    assert_eq!(
        "_COM1/a_b",
        sanitize_path("COM1/a:b", NameRules::AllSystems)
    );
}

#[test]
fn random_bytes_never_panic() {
    // found by fuzzing earlier versions
    let _ = Magnet::parse(&String::from_utf8_lossy(&from_base64(
        b"UICOl7RLjChs/QZZwNH4sSQwuH890UMHuoxoWBmMkr0=",
    )));

    let mut state = 0x9E37_79B9_7F4A_7C15_u64;
    let mut random = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state as usize
    };
    // change a few bytes of a valid torrent, to get past the first checks
    let valid = with_path("5:a.txt").into_bytes();
    for _ in 0..50_000 {
        let mut input = valid.clone();
        for _ in 0..=random() % 4 {
            let i = random() % input.len();
            input[i] = b"0123456789deil:-/."[random() % 18];
        }
        let _ = Metainfo::parse(&input);
    }
}
