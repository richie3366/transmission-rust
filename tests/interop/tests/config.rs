//! Uses one configuration folder with the C++ daemon and this port in turn.

use std::collections::BTreeMap;
use std::fs;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::path::Path;
use std::time::{Duration, Instant};

use tempfile::TempDir;
use tr_base::types::{LimitMode, Priority, TorrentId};
use tr_core::handle::SessionHandle;
use tr_core::session::{AddOptions, Notification};
use tr_core::settings::load_map;
use tr_core::torrent::Activity;
use tr_crypto::encoding::to_base64;
use tr_fs::folder_lock::FolderLock;
use tr_interop::daemon::Daemon;
use tr_metainfo::Metainfo;
use tr_metainfo::builder::{Builder, Progress};
use tr_variant::{Map, Variant, benc, json};

const TIMEOUT: Duration = Duration::from_secs(20);

/// Fields that must be the same afterwards.
const FIELDS: [&str; 26] = [
    "addedDate",
    "bandwidthPriority",
    "corruptEver",
    "doneDate",
    "downloadDir",
    "downloadLimit",
    "downloadLimited",
    "downloadedEver",
    "errorString",
    "files",
    "group",
    "haveUnchecked",
    "haveValid",
    "honorsSessionLimits",
    "labels",
    "leftUntilDone",
    "name",
    "peer-limit",
    "priorities",
    "queuePosition",
    "seedIdleLimit",
    "seedRatioLimit",
    "sequentialDownload",
    "status",
    "uploadedEver",
    "wanted",
];

/// A torrent with several files, which are complete except for `missing`.
fn create(folder: &Path, name: &str, missing: Option<&str>) -> Vec<u8> {
    for (index, (path, size)) in
        [("a", 90_000), ("b/c", 200_000), ("b/d", 50_000)].iter().enumerate()
    {
        let path = folder.join(name).join(path);
        fs::create_dir_all(path.parent().expect("a folder")).expect("created");
        let salt = name.len() * 17 + index;
        let data: Vec<u8> = (0..*size)
            .map(|i| u8::try_from((i * 5 + i / 77 + salt) % 256).expect("a byte"))
            .collect();
        fs::write(path, data).expect("written");
    }
    let mut builder = Builder::new(&folder.join(name));
    builder.set_piece_size(32 * 1024);
    builder.hash_pieces(&Progress::default()).expect("readable");
    if let Some(missing) = missing {
        fs::remove_file(folder.join(name).join(missing)).expect("removed");
    }
    builder.to_bytes()
}

fn map<const N: usize>(entries: [(&'static str, Variant); N]) -> Map {
    entries.into_iter().collect()
}

/// The torrents by name, as the daemon describes them.
fn describe(daemon: &Daemon) -> BTreeMap<String, Map> {
    let fields = FIELDS.map(Variant::from).to_vec();
    let answer = daemon.rpc("torrent-get", map([("fields", Variant::List(fields))]));
    let torrents = answer.list("torrents").expect("a list");
    torrents
        .iter()
        .map(|torrent| torrent.as_map().expect("a map").clone())
        .map(|torrent| (torrent.str("name").expect("a name").to_owned(), torrent))
        .collect()
}

fn wait_until_checked(daemon: &Daemon) {
    let start = Instant::now();
    let is_checking = |torrent: &Map| matches!(torrent.value::<i64>("status"), Some(1 | 2));
    while describe(daemon).values().any(is_checking) {
        assert!(start.elapsed() < TIMEOUT, "still checking\n{}", daemon.log());
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Creates a folder with torrents in several states.
fn prepare() -> Daemon {
    let daemon = Daemon::start(|_, _| {});
    let downloads = daemon.downloads();
    for (name, missing, is_paused) in
        [("seeding", None, false), ("paused", None, true), ("partial", Some("b/c"), true)]
    {
        let torrent = create(&downloads, name, missing);
        let arguments = map([
            ("metainfo", to_base64(&torrent).as_str().into()),
            ("paused", is_paused.into()),
            ("labels", vec!["one", "zwölf"].into()),
        ]);
        let _ = daemon.rpc("torrent-add", arguments);
    }
    let link = "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=magnet";
    let _ = daemon.rpc("torrent-add", map([("filename", link.into()), ("paused", true.into())]));
    wait_until_checked(&daemon);

    let ids = |id: i64| Variant::List(vec![Variant::Int(id)]);
    let _ = daemon.rpc(
        "torrent-set",
        map([
            ("ids", ids(3)),
            ("files-unwanted", ids(2)),
            ("priority-high", ids(0)),
            ("bandwidthPriority", Variant::Int(1)),
            ("downloadLimit", Variant::Int(77)),
            ("downloadLimited", true.into()),
            ("honorsSessionLimits", false.into()),
            ("peer-limit", Variant::Int(9)),
            ("seedRatioLimit", 1.25.into()),
            ("seedRatioMode", Variant::Int(1)),
            ("seedIdleLimit", Variant::Int(45)),
            ("group", "slow".into()),
            ("sequential_download", true.into()),
        ]),
    );
    let rename = [("ids", ids(2)), ("path", "paused/b".into()), ("name", "renamed".into())];
    let _ = daemon.rpc("torrent-rename-path", map(rename));
    let _ = daemon.rpc("queue-move-bottom", map([("ids", ids(1))]));
    let _ = daemon.rpc(
        "group-set",
        map([
            ("name", "slow".into()),
            ("speed-limit-up", Variant::Int(5)),
            ("speed-limit-up-enabled", true.into()),
        ]),
    );
    let settings = [
        ("speed-limit-down", Variant::Int(1234)),
        ("seedRatioLimit", 3.5.into()),
        ("encryption", "required".into()),
        ("alt-speed-time-begin", Variant::Int(61)),
    ];
    let _ = daemon.rpc("session-set", map(settings));
    daemon
}

fn open(folder: &TempDir) -> SessionHandle {
    let config = folder.path().join("config");
    let settings = load_map(&config, Map::new());
    SessionHandle::start(config, settings).expect("started")
}

#[test]
#[ignore = "needs the C++ build"]
fn a_folder_can_go_back_and_forth() {
    let daemon = prepare();
    let before = describe(&daemon);
    let folder = daemon.stop();

    let session = open(&folder);
    let (sender, mut notifications) = tokio::sync::mpsc::unbounded_channel();
    let count = session.call(|session| {
        session.subscribe(sender);
        session.load_torrents(&AddOptions::default())
    });
    assert_eq!(count, Ok(4));
    session
        .call(|session| {
            let names: Vec<_> = session.torrents().map(|torrent| torrent.name()).collect();
            // This is the order of the queue.
            assert_eq!(names, ["paused", "partial", "magnet", "seeding"]);
            let activities: Vec<_> =
                session.torrents().map(|torrent| session.activity(torrent)).collect();
            use Activity::{Seeding, Stopped};
            assert_eq!(activities, [Stopped, Stopped, Stopped, Seeding]);

            let torrent = session.torrent(2).expect("present");
            assert_eq!(torrent.labels(), ["one", "zwölf"]);
            assert_eq!((torrent.priority(), torrent.group()), (Priority::High, "slow"));
            assert_eq!(torrent.ratio_limit(), (LimitMode::Single, 1.25));
            assert!(!torrent.wants_file(2) && !torrent.is_done() && torrent.is_sequential());
            let paused = session.torrent(1).expect("present");
            assert_eq!(paused.meta().files.path(1), "paused/renamed/c");
            assert!(paused.is_seed());

            let settings = session.settings();
            assert_eq!(settings.session.speed_limit_down, 1234);
            assert_eq!(settings.session.seed_ratio_limit, 3.5);
            assert_eq!(settings.alt_speeds.begin, 61);
            assert_eq!(
                session.groups().map(|group| group.name.as_str()).collect::<Vec<_>>(),
                ["slow"]
            );
            // Everything is written again.
            for id in 1..=4 {
                session.set_labels(
                    id,
                    ["one".to_owned(), "zwölf".to_owned()].into_iter().take(if id == 3 {
                        0
                    } else {
                        2
                    }),
                );
            }
            session.save_settings(Map::new());
        })
        .expect("running");
    session.close(Duration::from_secs(1));
    while let Ok(notification) = notifications.try_recv() {
        assert!(!matches!(notification, Notification::Verified(_)), "a torrent was checked");
    }

    fs::remove_file(folder.path().join("log")).expect("the log of the first run");
    let daemon = Daemon::start_in(folder, |_, _| {});
    std::thread::sleep(Duration::from_millis(300));
    let after = describe(&daemon);
    for (name, torrent) in &before {
        for (key, value) in torrent.iter() {
            assert_eq!(after[name].get(key), Some(value), "{name}: {key}");
        }
    }
    assert!(!daemon.log().contains("Verifying torrent"), "a torrent was checked");
    let settings = daemon.rpc("session-get", Map::new());
    assert_eq!(settings.value("speed-limit-down"), Some(1234));
    assert_eq!(settings.str("encryption"), Some("required"));
    let groups = daemon.rpc("group-get", Map::new());
    let groups = json::to_compact(&groups.into());
    assert!(String::from_utf8_lossy(&groups).contains("\"slow\""));
}

/// Both versions must see that the other one is running.
#[test]
#[ignore = "needs the C++ build"]
fn the_folder_is_locked_for_both() {
    let daemon = Daemon::start(|_, _| {});
    let config = daemon.folder().join("config");
    assert!(FolderLock::acquire(&config).is_none());
    let folder = daemon.stop();
    let lock = FolderLock::acquire(&config);
    assert!(lock.is_some());

    // The daemon refuses to start, or warns.
    let mut daemon =
        std::process::Command::new(tr_interop::root().join("build/cpp/daemon/transmission-daemon"))
            .args(["--foreground", "--config-dir"])
            .arg(&config)
            .env("HOME", folder.path())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("the C++ daemon");
    let start = Instant::now();
    let has_ended = loop {
        if matches!(daemon.try_wait(), Ok(Some(_))) {
            break true;
        }
        if start.elapsed() > Duration::from_secs(2) {
            break false;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let _ = daemon.kill();
    let output = daemon.wait_with_output().expect("its output");
    let output = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(has_ended || output.contains("lock") || output.contains("another"), "{output}");
}

/// Files of a torrent that C++ has checked are not read again.
#[test]
#[ignore = "needs the C++ build"]
fn incomplete_downloads_continue() {
    let daemon = prepare();
    let hash = {
        let path = daemon.folder().join("config");
        let folder = fs::read_dir(&path).expect("readable").filter_map(Result::ok);
        let torrents = folder
            .map(|entry| entry.path())
            .find(|path| path.ends_with("Torrents") || path.ends_with("torrents"))
            .expect("the folder");
        let mut files = fs::read_dir(torrents).expect("readable").filter_map(Result::ok);
        let partial = files.find_map(|entry| {
            let meta = Metainfo::parse(&fs::read(entry.path()).ok()?).ok()?;
            (meta.name == "partial").then_some(meta.info_hash)
        });
        partial.expect("saved")
    };
    let expected = describe(&daemon)["partial"].value::<u64>("haveValid");
    let folder = daemon.stop();
    let session = open(&folder);
    let (id, valid) = session
        .call(move |session| {
            session.load_torrents(&AddOptions::default());
            let id: TorrentId = session.find(&hash).expect("loaded");
            (id, session.stat(id).expect("present").have_valid)
        })
        .expect("running");
    assert_eq!(Some(valid), expected);
    assert!(id > 0 && valid > 0);
}

/// A port is only free if nobody listens on it.
#[test]
#[ignore = "needs the C++ build"]
fn settings_of_the_daemon_apply() {
    let daemon = Daemon::start(|_, _| {});
    let port = daemon.peer_port;
    let folder = daemon.stop();
    let session = open(&folder);
    let address = SocketAddrV4::new(Ipv4Addr::LOCALHOST, port);
    assert!(std::net::TcpStream::connect(address).is_ok());
    assert_eq!(session.call(|session| session.local_port()), Ok(port));
}

/// Starts a check, and returns how many bytes are missing afterwards.
fn left_after_check(daemon: &Daemon) -> Option<i64> {
    let _ = daemon.rpc("torrent-verify", Map::new());
    std::thread::sleep(Duration::from_millis(500));
    wait_until_checked(daemon);
    describe(daemon)["test"].value("leftUntilDone")
}

/// With a damaged list of file names, the C++ version thinks that good files are bad. After this
/// port has used the folder, the list is right for both.
#[test]
#[ignore = "needs the C++ build"]
fn damaged_name_lists_are_repaired() {
    let daemon = Daemon::start(|_, _| {});
    let folder = daemon.downloads().join("test");
    fs::create_dir(&folder).expect("created");
    for (index, (name, size)) in [("0", 0), ("a", 90_000), ("b", 200_000)].iter().enumerate() {
        let contents = vec![u8::try_from(index).expect("small") + 1; *size];
        fs::write(folder.join(name), contents).expect("written");
    }
    let mut builder = Builder::new(&folder);
    builder.hash_pieces(&Progress::default()).expect("readable");
    let torrent = to_base64(&builder.to_bytes());
    let arguments = [("metainfo", torrent.as_str().into()), ("paused", true.into())];
    let _ = daemon.rpc("torrent-add", map(arguments));
    wait_until_checked(&daemon);
    assert_eq!(left_after_check(&daemon), Some(0));
    let folder = daemon.stop();

    let resume = folder.path().join("config").join(tr_interop::daemon::RESUME_FOLDER);
    let resume = fs::read_dir(resume).expect("a folder").next().expect("a file").expect("readable");
    let good = fs::read(resume.path()).expect("read");
    let mut state = benc::parse(&good).expect("valid");
    // The name of the empty file is left out, and the last name is there twice.
    let names = ["test/a", "test/b", "test/b"].map(Variant::from).to_vec();
    state.as_map_mut().expect("a map").insert("files", Variant::List(names));
    let damaged = benc::to_bytes(&state);
    fs::write(resume.path(), &damaged).expect("written");

    let daemon = Daemon::start_in(folder, |_, _| {});
    assert_ne!(left_after_check(&daemon), Some(0), "the C++ version has learned this too");
    let folder = daemon.stop();
    fs::write(resume.path(), &damaged).expect("written");

    let session = open(&folder);
    let left = session.call(|session| {
        session.load_torrents(&AddOptions::default());
        session.set_labels(1, ["changed".to_owned()]);
        let torrent = session.torrent(1).expect("present");
        assert_eq!(torrent.meta().files.path(1), "test/a");
        torrent.left_until_done()
    });
    assert_eq!(left, Ok(0));
    session.close(Duration::from_secs(1));

    let daemon = Daemon::start_in(folder, |_, _| {});
    assert_eq!(left_after_check(&daemon), Some(0));
}
