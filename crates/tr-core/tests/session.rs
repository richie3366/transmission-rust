//! Sessions that exchange torrents over the loopback interface.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::{Ipv4Addr, TcpListener};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tempfile::TempDir;
use tokio::sync::mpsc;
use tr_base::net::SocketAddress;
use tr_base::types::{Direction, LimitMode, PeerFrom, TorrentId};
use tr_base::values::{Scale, Speed};
use tr_core::groups::Limit;
use tr_core::handle::SessionHandle;
use tr_core::queue::Queue;
use tr_core::session::{AddError, AddOptions, Notification, Session, Source, TorrentStat};
use tr_core::settings::load_map;
use tr_core::torrent::Activity;
use tr_metainfo::builder::{Builder, Progress};
use tr_metainfo::{AnnounceList, Metainfo};
use tr_variant::{Map, Variant};

const TIMEOUT: Duration = Duration::from_secs(30);
const FILES: [(&str, usize); 3] = [("a", 100_000), ("b/c", 300_000), ("b/empty", 0)];

fn free_port() -> u16 {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("a free port");
    listener.local_addr().expect("bound").port()
}

fn folder() -> TempDir {
    tempfile::tempdir().expect("a temporary folder")
}

/// Writes the files of a torrent, and returns its torrent file.
fn create(folder: &Path, name: &str, change: impl FnOnce(&mut Builder)) -> Vec<u8> {
    for (index, (path, size)) in FILES.iter().enumerate() {
        let path = folder.join(name).join(path);
        fs::create_dir_all(path.parent().expect("a folder")).expect("created");
        let salt = name.len() * 31 + index;
        let contents: Vec<u8> = (0..*size)
            .map(|i| u8::try_from((i * 7 + i / 99 + salt) % 256).expect("a byte"))
            .collect();
        fs::write(path, contents).expect("written");
    }
    let mut builder = Builder::new(&folder.join(name));
    builder.set_piece_size(32 * 1024);
    builder.hash_pieces(&Progress::default()).expect("readable");
    change(&mut builder);
    builder.to_bytes()
}

fn is_same(a: &Path, b: &Path) -> bool {
    FILES.iter().all(|(path, _)| {
        let read = |folder: &Path| fs::read(folder.join(path)).ok();
        read(a).is_some() && read(a) == read(b)
    })
}

/// A session with folders of its own. It contacts nobody unless a test tells it to.
struct Program {
    handle: SessionHandle,
    config: TempDir,
    downloads: TempDir,
    port: u16,
    notifications: mpsc::UnboundedReceiver<Notification>,
}

fn offline_settings(downloads: &Path, port: u16) -> Map {
    let mut map = Map::new();
    for key in ["dht_enabled", "lpd_enabled", "port_forwarding_enabled"] {
        map.insert(key, false);
    }
    map.insert("ip_endpoints_ipv4", Variant::List(Vec::new()));
    map.insert("ip_endpoints_ipv6", Variant::List(Vec::new()));
    map.insert("bind_address_ipv4", "127.0.0.1");
    map.insert("bind_address_ipv6", "::1");
    map.insert("peer_port", port);
    map.insert("download_dir", downloads.to_string_lossy().into_owned());
    map
}

impl Program {
    fn start(change: impl FnOnce(&mut Map)) -> Self {
        Self::start_in(folder(), folder(), change)
    }

    fn start_in(config: TempDir, downloads: TempDir, change: impl FnOnce(&mut Map)) -> Self {
        let port = free_port();
        let mut settings = offline_settings(downloads.path(), port);
        change(&mut settings);
        settings.merge(load_map(config.path(), Map::new()));
        let handle = SessionHandle::start(config.path().to_owned(), settings).expect("started");
        let (sender, notifications) = mpsc::unbounded_channel();
        handle.run(move |session| session.subscribe(sender));
        Self { handle, config, downloads, port, notifications }
    }

    fn call<R: Send + 'static>(
        &self,
        action: impl FnOnce(&mut Session) -> R + Send + 'static,
    ) -> R {
        self.handle.call(action).expect("running")
    }

    fn add(&self, contents: Vec<u8>) -> TorrentId {
        self.add_with(contents, AddOptions::default())
    }

    fn add_with(&self, contents: Vec<u8>, options: AddOptions) -> TorrentId {
        self.call(move |session| {
            session.add(Source::from_contents(contents).expect("valid"), &options).expect("new")
        })
    }

    fn stat(&self, id: TorrentId) -> TorrentStat {
        self.call(move |session| session.stat(id)).expect("present")
    }

    fn connect(&self, id: TorrentId, to: &Program) {
        let peer = SocketAddress::new(Ipv4Addr::LOCALHOST.into(), to.port);
        self.handle.run(move |session| session.add_peers(id, &[peer], PeerFrom::Resume));
    }

    fn wait(&self, id: TorrentId, what: &str, is_done: impl Fn(&TorrentStat) -> bool) {
        let start = Instant::now();
        while !is_done(&self.stat(id)) {
            assert!(start.elapsed() < TIMEOUT, "timed out: {what}\n{:#?}", self.stat(id));
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn wait_for_notification(&mut self, expected: impl Fn(&Notification) -> bool) {
        let start = Instant::now();
        loop {
            match self.notifications.try_recv() {
                Ok(notification) if expected(&notification) => return,
                Ok(_) => {}
                Err(_) => {
                    assert!(start.elapsed() < TIMEOUT, "timed out");
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        }
    }

    /// Ends the session. The folders stay.
    fn close(self) -> (TempDir, TempDir) {
        self.handle.close(Duration::from_secs(5));
        (self.config, self.downloads)
    }

    fn torrents_folder(&self) -> PathBuf {
        let lowercase = self.config.path().join("torrents");
        if lowercase.exists() { lowercase } else { self.config.path().join("Torrents") }
    }
}

fn is_seeding(stat: &TorrentStat) -> bool {
    stat.activity == Activity::Seeding
}

/// A program that seeds one torrent.
fn seeder(name: &str) -> (Program, TorrentId, Vec<u8>) {
    let program = Program::start(|_| {});
    let contents = create(program.downloads.path(), name, |_| {});
    let id = program.add(contents.clone());
    program.wait(id, "check", is_seeding);
    (program, id, contents)
}

#[test]
fn torrents_are_downloaded_and_survive_a_restart() {
    let (seeder, seed, contents) = seeder("files");
    let incomplete = folder();
    let incomplete_dir = incomplete.path().to_string_lossy().into_owned();
    let mut leecher = Program::start(|settings| {
        settings.insert("incomplete_dir_enabled", true);
        settings.insert("incomplete_dir", incomplete_dir);
    });
    let id = leecher.add(contents);
    leecher.connect(id, &seeder);
    leecher.wait(id, "download", is_seeding);
    leecher.wait_for_notification(|notification| {
        matches!(notification, Notification::CompletenessChanged { was_running: true, .. })
    });
    let name = Path::new("files");
    assert!(is_same(&leecher.downloads.path().join(name), &seeder.downloads.path().join(name)));
    assert!(!incomplete.path().join(name).exists());

    let stat = leecher.stat(id);
    assert_eq!((stat.downloaded, stat.left_until_done), (400_000, 0));
    assert_eq!(stat.percent_done, 1.0);
    assert!(stat.dates.done > 0);
    assert!(seeder.stat(seed).uploaded >= 400_000);
    let total = leecher.call(|session| session.shared().stats.current(0));
    assert_eq!((total.downloaded, total.files_added), (400_000, 2));

    let (config, downloads) = leecher.close();
    let leecher = Program::start_in(config, downloads, |_| {});
    let count = leecher.call(|session| session.load_torrents(&AddOptions::default()));
    assert_eq!(count, 1);
    // It seeds at once, because nothing has to be checked.
    let again = leecher.stat(1);
    assert_eq!(again.activity, Activity::Seeding);
    assert_eq!((again.downloaded, again.dates.added), (400_000, stat.dates.added));
    let checked =
        leecher.call(|session| session.torrent(1).map(|torrent| torrent.checked_pieces().count()));
    assert_eq!(checked, Some(13));
}

/// Downloads a torrent from two peers, one of which has only the first half unless
/// `has_seed`. Returns the most pieces that were there although an earlier one was missing.
fn most_early_pieces(is_sequential: bool, has_seed: bool) -> usize {
    const PIECES: usize = 200;
    let data: Vec<u8> =
        (0..PIECES * 32 * 1024).map(|i| (i * 7 + i / 99).to_le_bytes()[0]).collect();
    let source = |known: usize| {
        let program = Program::start(|_| {});
        let path = program.downloads.path().join("data");
        fs::write(&path, &data).expect("written");
        let mut builder = Builder::new(&path);
        builder.set_piece_size(32 * 1024);
        builder.hash_pieces(&Progress::default()).expect("readable");
        let mut damaged = data.clone();
        damaged[known * 32 * 1024..].fill(0);
        fs::write(&path, damaged).expect("written");
        let contents = builder.to_bytes();
        let id = program.add(contents.clone());
        program.wait(id, "check", |stat| {
            matches!(stat.activity, Activity::Seeding | Activity::Downloading)
        });
        (program, contents)
    };
    let (first, contents) = source(if has_seed { PIECES } else { PIECES / 2 });
    let (second, _) = source(PIECES / 2);
    let leecher = Program::start(|settings| {
        settings.insert("sequential_download", is_sequential);
        settings.insert("speed_limit_down_enabled", true);
        settings.insert("speed_limit_down", 2000);
    });
    let id = leecher.add(contents);
    leecher.connect(id, &first);
    leecher.connect(id, &second);
    let start = Instant::now();
    let mut most = 0;
    loop {
        assert!(start.elapsed() < TIMEOUT, "timed out");
        let pieces: Vec<bool> = leecher.call(move |session| {
            let completion = session.torrent(id).expect("present").completion();
            (0..PIECES).map(|piece| completion.has_piece(piece as u32)).collect()
        });
        // The last piece is always requested early.
        let pieces = &pieces[..PIECES - 1];
        let first_missing = pieces.iter().position(|has_piece| !has_piece);
        if first_missing.is_none_or(|piece| !has_seed && piece >= PIECES / 2) {
            return most;
        }
        let early = pieces.iter().skip(first_missing.unwrap_or(0)).filter(|has| **has).count();
        most = most.max(early);
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn pieces_come_in_order_if_a_peer_has_all() {
    let [ordered, no_seed, turned_off] = std::thread::scope(|scope| {
        [(true, true), (true, false), (false, true)]
            .map(|(is_sequential, has_seed)| {
                scope.spawn(move || most_early_pieces(is_sequential, has_seed))
            })
            .map(|thread| thread.join().expect("finished"))
    });
    // Two peers are not equally fast, so some pieces overtake others.
    assert!(ordered < 25, "{ordered}");
    assert!(no_seed > 40, "{no_seed}");
    assert!(turned_off > 40, "{turned_off}");
}

#[test]
fn magnet_links_become_torrents() {
    let (seeder, _, contents) = seeder("magnet");
    let mut leecher = Program::start(|_| {});
    let meta = Metainfo::parse(&contents).expect("valid");
    let link = format!(
        "magnet:?xt=urn:btih:{}&dn=wait&tr=http%3A%2F%2F127.0.0.1%3A1%2Fannounce\
         &ws=http%3A%2F%2F127.0.0.1%3A1%2F",
        meta.info_hash_string()
    );
    let id = leecher.call(move |session| {
        session
            .add(Source::from_magnet(&link).expect("valid"), &AddOptions::default())
            .expect("new")
    });
    let file = |extension: &str| {
        leecher.torrents_folder().join(format!("{}.{extension}", meta.info_hash_string()))
    };
    let (magnet, torrent) = (file("magnet"), file("torrent"));
    assert!(magnet.exists() && !torrent.exists());
    assert_eq!(leecher.stat(id).metadata_percent, 0.0);

    leecher.connect(id, &seeder);
    leecher.wait_for_notification(|notification| *notification == Notification::Described(id));
    leecher.wait(id, "download", is_seeding);
    assert!(!magnet.exists());
    let saved = Metainfo::parse(&fs::read(torrent).expect("saved")).expect("valid");
    assert_eq!(saved.info_hash, meta.info_hash);
    assert_eq!((saved.trackers.len(), saved.webseeds.len()), (1, 1));
    assert_eq!(saved.name, "magnet");
}

#[test]
fn damaged_files_are_repaired() {
    let (seeder, _, contents) = seeder("damage");
    let mut leecher = Program::start(|_| {});
    let own = leecher.downloads.path().join("damage");
    create(leecher.downloads.path(), "damage", |_| {});
    let id = leecher.add(contents);
    leecher.wait(id, "check", is_seeding);

    fs::write(own.join("b/c"), vec![1; 150_000]).expect("damaged");
    // Forget the news about the first check.
    while leecher.notifications.try_recv().is_ok() {}
    leecher.handle.run(move |session| session.verify(id));
    leecher.wait_for_notification(|notification| *notification == Notification::Verified(id));
    let stat = leecher.stat(id);
    assert_eq!(stat.activity, Activity::Downloading);
    // The first pieces have only data of the first file.
    assert_eq!(stat.have_valid, 3 * 32 * 1024);
    assert!(own.join("b/c.part").exists());

    leecher.connect(id, &seeder);
    leecher.wait(id, "repair", is_seeding);
    assert!(is_same(&own, &seeder.downloads.path().join("damage")));
}

#[test]
fn missing_files_are_a_problem() {
    let (program, id, _) = seeder("gone");
    program.handle.run(move |session| session.stop(id));
    let (config, downloads) = program.close();
    fs::rename(downloads.path().join("gone"), downloads.path().join("elsewhere")).expect("moved");
    let program = Program::start_in(config, downloads, |_| {});
    program.call(|session| session.load_torrents(&AddOptions::default()));
    let stat = program.stat(1);
    assert_eq!((stat.activity, stat.error_code), (Activity::Stopped, 3));
    assert!(stat.error_text.starts_with("No data found!"));
    program.handle.run(|session| session.start(1));
    assert_eq!(program.stat(1).activity, Activity::Stopped);

    let elsewhere = program.downloads.path().join("new");
    fs::create_dir(&elsewhere).expect("created");
    fs::rename(program.downloads.path().join("elsewhere"), elsewhere.join("gone")).expect("moved");
    program.call(move |session| {
        session.set_location(1, &elsewhere, false);
        session.start(1);
    });
    let stat = program.stat(1);
    assert_eq!((stat.activity, stat.error_code), (Activity::Seeding, 0));
}

#[test]
fn torrents_wait_in_the_queue() {
    let mut program = Program::start(|settings| settings.insert("download_queue_size", 1));
    let source = folder();
    let ids: Vec<_> = ["one", "two2", "three"]
        .iter()
        .map(|name| program.add(create(source.path(), name, |_| {})))
        .collect();
    for id in &ids {
        program.wait_for_notification(|notification| *notification == Notification::Verified(*id));
    }
    let activities =
        |program: &Program| -> Vec<_> { ids.iter().map(|id| program.stat(*id).activity).collect() };
    use Activity::{DownloadWaiting, Downloading, Stopped};
    assert_eq!(activities(&program), [Downloading, DownloadWaiting, DownloadWaiting]);

    let (first, last) = (ids[0], ids[2]);
    program.handle.run(move |session| {
        session.change_queue(|queue: &mut Queue| queue.move_to_top(&[last]));
        session.stop(first);
    });
    program.wait_for_notification(|notification| *notification == Notification::QueueStarted(last));
    assert_eq!(activities(&program), [Stopped, DownloadWaiting, Downloading]);
    assert_eq!(program.stat(last).queue_position, 0);
    // The user can start more than that.
    let second = ids[1];
    program.handle.run(move |session| session.start_now(second));
    assert_eq!(activities(&program), [Stopped, Downloading, Downloading]);

    let (config, downloads) = program.close();
    let program = Program::start_in(config, downloads, |_| {});
    program.call(|session| session.load_torrents(&AddOptions::default()));
    let names = program.call(|session| {
        session.torrents().map(|torrent| torrent.name().to_owned()).collect::<Vec<_>>()
    });
    assert_eq!(names, ["three", "one", "two2"]);
}

#[test]
fn seeding_ends_at_the_limit() {
    let (mut program, id, _) = seeder("ratio");
    program.handle.run(move |session| session.set_ratio_limit(id, LimitMode::Single, 0.0));
    program
        .wait_for_notification(|notification| *notification == Notification::RatioLimitReached(id));
    let stat = program.stat(id);
    assert_eq!((stat.activity, stat.is_finished), (Activity::Stopped, true));
    // Who starts it again wants to go on.
    program.handle.run(move |session| session.start(id));
    assert_eq!(program.stat(id).activity, Activity::Seeding);
    let mode =
        program.call(move |session| session.torrent(id).map(|torrent| torrent.ratio_limit().0));
    assert_eq!(mode, Some(LimitMode::Unlimited));
}

#[test]
fn torrents_can_be_removed_with_their_files() {
    let (mut program, id, contents) = seeder("remove");
    let duplicate = program.call({
        let contents = contents.clone();
        move |session| {
            session.add(Source::from_contents(contents).expect("valid"), &AddOptions::default())
        }
    });
    assert_eq!(duplicate, Err(AddError::Duplicate(id)));

    let files = program.downloads.path().join("remove");
    program.handle.run(move |session| {
        session.remove_with_files(id, |path| {
            if path.is_dir() { fs::remove_dir_all(path) } else { fs::remove_file(path) }
        });
    });
    program.wait_for_notification(|notification| *notification == Notification::Removed(id));
    assert!(!files.exists());
    assert_eq!(fs::read_dir(program.torrents_folder()).expect("readable").count(), 0);
    assert_eq!(program.call(|session| session.removed_since(0)), [id]);
    assert!(program.call(|session| session.torrents().next().is_none()));

    // The next one gets another number.
    let source = folder();
    create(source.path(), "remove", |_| {});
    assert_eq!(program.add(contents), id + 1);
}

#[test]
fn settings_take_effect_at_once() {
    let (seeder, _, contents) = seeder("settings");
    let port = free_port();
    seeder.call(move |session| session.update_settings(|settings| settings.peer_port = port));
    assert_eq!(seeder.call(|session| session.local_port()), port);
    let seeder = Program { port, ..seeder };

    let leecher = Program::start(|settings| settings.insert("tcp_enabled", false));
    let id = leecher.add(contents);
    leecher.connect(id, &seeder);
    leecher.wait(id, "download over uTP", is_seeding);
    leecher.call(|session| session.save_settings(Map::new()));
    let saved = load_map(leecher.config.path(), Map::new());
    assert_eq!(saved.value("tcp_enabled"), Some(false));
}

#[test]
fn a_folder_has_one_owner() {
    let program = Program::start(|_| {});
    assert!(program.call(|session| session.owns_config_dir()));
    let settings = offline_settings(program.downloads.path(), free_port());
    let start = || SessionHandle::start(program.config.path().to_owned(), settings.clone());
    let other = start().expect("started");
    assert!(!other.call(|session| session.owns_config_dir()).expect("running"));
    other.close(Duration::ZERO);
    program.handle.close(Duration::ZERO);
    assert!(program.handle.call(|_| ()).is_err());
    let next = start().expect("started");
    assert!(next.call(|session| session.owns_config_dir()).expect("running"));
}

#[test]
fn limits_apply_to_torrents_and_groups() {
    let (seeder, _, contents) = seeder("limits");
    let leecher = Program::start(|_| {});
    let id = leecher.add(contents);
    leecher.connect(id, &seeder);
    leecher.handle.run(move |session| {
        session.update_group("slow", |group| {
            let speed = Speed::new(100, Scale::Kilo);
            group.limits[Direction::Down as usize] = Limit { is_enabled: true, speed };
        });
        session.set_group(id, " slow ");
    });
    leecher.wait(id, "first data", |stat| stat.downloaded > 0);
    let start = Instant::now();
    leecher.wait(id, "download", is_seeding);
    let seconds = start.elapsed().as_secs_f64();
    assert!((2.0..8.0).contains(&seconds), "{seconds}");

    // A limit of zero stops uploads for good.
    seeder.handle.run(|session| {
        session.update_settings(|settings| {
            settings.speed_limit_up_enabled = true;
            settings.speed_limit_up = 0;
        });
    });
    let other = Program::start(|_| {});
    let id = other.add(create(folder().path(), "limits", |_| {}));
    other.connect(id, &seeder);
    other.wait(id, "connection", |stat| stat.peers_connected == 1);
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(other.stat(id).downloaded, 0);
}

/// Answers HTTP requests until the test ends. Returns its address and the requests so far.
fn serve(
    answer: impl Fn(&str, Option<(usize, usize)>) -> (u16, Vec<u8>) + Send + 'static,
) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("a free port");
    let address = format!("http://{}", listener.local_addr().expect("bound"));
    let requests = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&requests);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.expect("a connection");
            let mut lines = BufReader::new(&stream).lines().map_while(Result::ok);
            let Some(first) = lines.next() else {
                continue;
            };
            let path = first.split(' ').nth(1).unwrap_or_default().to_owned();
            let range = lines.take_while(|line| !line.is_empty()).find_map(|line| {
                let line = line.to_ascii_lowercase();
                let (first, last) = line.strip_prefix("range: bytes=")?.split_once('-')?;
                Some((first.parse().ok()?, last.parse().ok()?))
            });
            log.lock().expect("not poisoned").push(path.clone());
            let (status, body) = answer(&path, range);
            let head = format!(
                "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            // The client may be gone already.
            let _ = stream.write_all(head.as_bytes()).and_then(|()| stream.write_all(&body));
        }
    });
    (address, requests)
}

#[test]
fn web_seeds_are_used() {
    let source = folder();
    create(source.path(), "web", |_| {});
    let root = source.path().to_owned();
    let (address, requests) = serve(move |path, range| {
        let contents = fs::read(root.join(path.trim_start_matches('/'))).expect("a file");
        let (first, last) = range.expect("a range");
        (206, contents[first..=last].to_vec())
    });
    let contents = create(source.path(), "web", |builder| builder.webseeds.push(address + "/"));
    let leecher = Program::start(|_| {});
    let id = leecher.add(contents);
    leecher.wait(id, "download", is_seeding);
    assert!(is_same(&leecher.downloads.path().join("web"), &source.path().join("web")));
    assert_eq!(leecher.stat(id).downloaded, 400_000);
    assert!(requests.lock().expect("not poisoned").contains(&"/web/b/c".to_owned()));
}

#[test]
fn trackers_are_told_what_happens() {
    let (seeder, _, _) = seeder("tracker");
    let peer = [127, 0, 0, 1].into_iter().chain(seeder.port.to_be_bytes());
    let mut answer = b"d8:intervali1800e5:peers6:".to_vec();
    answer.extend(peer);
    answer.push(b'e');
    let (address, requests) = serve(move |_, _| (200, answer.clone()));
    let trackers = AnnounceList::parse(&format!("{address}/announce")).expect("valid");

    let leecher = Program::start(|_| {});
    let id = leecher.add(create(folder().path(), "tracker", |_| {}));
    leecher.call(move |session| session.set_trackers(id, trackers)).expect("saved");
    let has_event = |event: &str| {
        let requests = requests.lock().expect("not poisoned");
        requests.iter().any(|request| request.contains(&format!("&event={event}")))
    };
    leecher.wait(id, "first announcement", |_| has_event("started"));
    // Trackers cannot name peers on our own computer.
    assert_eq!(leecher.stat(id).known_peers_from.get(&PeerFrom::Tracker), None);
    leecher.connect(id, &seeder);
    leecher.wait(id, "download", is_seeding);
    leecher.wait(id, "completion", |_| has_event("completed"));
    leecher.close();
    assert!(has_event("stopped"));
}

#[test]
#[cfg(unix)]
fn scripts_are_called() {
    use std::os::unix::fs::PermissionsExt;

    let tools = folder();
    let (script, output) = (tools.path().join("script"), tools.path().join("output"));
    let text = format!(
        "#!/bin/sh\necho \"$TR_TORRENT_NAME|$TR_TORRENT_LABELS|$TR_TORRENT_DIR|$TR_TORRENT_ID\" \
         > {0}.new && mv {0}.new {0}\n",
        output.display()
    );
    fs::write(&script, text).expect("written");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).expect("changed");
    let program = Program::start(|settings| {
        settings.insert("script_torrent_added_enabled", true);
        settings.insert("script_torrent_added_filename", script.to_string_lossy().into_owned());
    });
    let contents = create(program.downloads.path(), "script", |_| {});
    let labels = vec!["x".to_owned(), "y".to_owned()];
    program.add_with(contents, AddOptions { labels, ..AddOptions::default() });
    let start = Instant::now();
    while !output.exists() {
        assert!(start.elapsed() < TIMEOUT, "the script was not called");
        std::thread::sleep(Duration::from_millis(10));
    }
    let expected = format!("script|x,y|{}|1\n", program.downloads.path().display());
    assert_eq!(fs::read_to_string(output).expect("readable"), expected);
}

/// Changes the saved list of file names. The session must have ended.
fn save_names(config: &Path, names: &[&str]) {
    let folder = config.join(if cfg!(target_os = "linux") { "resume" } else { "Resume" });
    let entry = fs::read_dir(folder).expect("a folder").next().expect("a file").expect("readable");
    let mut state = tr_variant::benc::parse(&fs::read(entry.path()).expect("read")).expect("valid");
    let names = names.iter().map(|name| (*name).into()).collect();
    state.as_map_mut().expect("a map").insert("files", Variant::List(names));
    fs::write(entry.path(), tr_variant::benc::to_bytes(&state)).expect("written");
}

#[test]
fn mixed_up_names_never_cost_good_files() {
    // The empty file is the last one, so another order is used here.
    const EMPTY_FIRST: [(&str, usize); 3] = [("0", 0), ("a", 100_000), ("b", 300_000)];
    let downloads = folder();
    fs::create_dir(downloads.path().join("test")).expect("created");
    for (index, (name, size)) in EMPTY_FIRST.iter().enumerate() {
        let contents = vec![u8::try_from(index).expect("small") + 1; *size];
        fs::write(downloads.path().join("test").join(name), contents).expect("written");
    }
    let mut builder = Builder::new(&downloads.path().join("test"));
    builder.hash_pieces(&Progress::default()).expect("readable");
    let program = Program::start_in(folder(), downloads, |_| {});
    let id = program.add(builder.to_bytes());
    program.wait(id, "the check", is_seeding);
    let (config, downloads) = program.close();

    // The files are fine, and only the list is wrong.
    save_names(config.path(), &["test/a", "test/b", "test/b"]);
    let load = |config, downloads| {
        let program = Program::start_in(config, downloads, |_| {});
        assert_eq!(program.call(|session| session.load_torrents(&AddOptions::default())), 1);
        program
    };
    let mut program = load(config, downloads);
    program.call(|session| session.verify(1));
    program.wait_for_notification(|event| matches!(event, Notification::Verified(_)));
    program.wait(1, "the end of the check", is_seeding);
    assert_eq!(program.stat(1).left_until_done, 0);
    let (config, downloads) = program.close();

    // Now the contents of `a` have the name `b`, as if they were downloaded with the wrong list.
    let path = |name: &str| downloads.path().join("test").join(name);
    fs::rename(path("a"), path("b")).expect("renamed");
    save_names(config.path(), &["test/a", "test/b", "test/b"]);
    let before = fs::read(path("b")).expect("read");
    let program = load(config, downloads);
    for action in [Session::start, Session::start_now, Session::verify] {
        program.call(move |session| action(session, 1));
        let stat = program.stat(1);
        assert_eq!(stat.activity, Activity::Stopped);
        assert!(stat.error_text.contains("mixed up"), "{}", stat.error_text);
    }
    let (_config, downloads) = program.close();
    assert!(fs::read(downloads.path().join("test/b")).is_ok_and(|after| after == before));
}

#[test]
fn files_that_cannot_be_read_are_a_problem() {
    let (seeder, id, contents) = seeder("test");
    // The file was checked already, so this only shows when somebody asks for a part of it.
    let path = seeder.downloads.path().join("test/a");
    fs::File::options().write(true).open(path).and_then(|file| file.set_len(10)).expect("shorter");
    let downloader = Program::start(|_| {});
    let copy = downloader.add(contents);
    downloader.connect(copy, &seeder);
    seeder.wait(id, "the problem", |stat| stat.error_text.contains("Couldn't read"));
    assert!(!is_seeding(&downloader.stat(copy)));
}

#[test]
fn files_are_moved_and_renamed_in_the_background() {
    let (program, id, _) = seeder("move");
    let old = program.downloads.path().to_owned();
    let new = old.join("new");
    let target = new.clone();
    let (sender, receiver) = std::sync::mpsc::channel();
    // All of this is asked for before the first step is done.
    program.call(move |session| {
        session.set_location(id, &target, true);
        let report = {
            let sender = sender.clone();
            move |_: &mut Session, result: std::io::Result<()>| sender.send(result.is_ok()).unwrap()
        };
        session.rename_path(id, "move/a", "x", report);
        session.rename_path(id, "move", "y", move |_, result| sender.send(result.is_ok()).unwrap());
        session.verify(id);
        assert_eq!(session.torrent(id).map(|torrent| torrent.current_dir().to_owned()), Some(old));
    });
    for _ in 0..2 {
        assert_eq!(receiver.recv_timeout(TIMEOUT), Ok(true));
    }
    program.wait(id, "the check", |stat| is_seeding(stat) && stat.left_until_done == 0);
    let folder = program
        .call(move |session| session.torrent(id).map(|torrent| torrent.current_dir().to_owned()));
    assert_eq!(folder.as_deref(), Some(new.as_path()));
    assert!(new.join("y/x").exists() && new.join("y/b/c").exists());
    assert!(!program.downloads.path().join("move").exists());

    let failed = program.call(move |session| {
        let (sender, receiver) = std::sync::mpsc::channel();
        session.rename_path(id, "wrong", "z", move |_, result| sender.send(result).unwrap());
        receiver.recv_timeout(TIMEOUT).expect("at once").is_err()
    });
    assert!(failed);
}

#[test]
fn a_removed_torrent_can_be_added_again_at_once() {
    let (mut program, id, contents) = seeder("again");
    let again = program.call(move |session| {
        session.remove_with_files(id, |path| {
            std::thread::sleep(Duration::from_millis(300));
            if path.is_dir() { fs::remove_dir_all(path) } else { fs::remove_file(path) }
        });
        let source = Source::from_contents(contents).expect("valid");
        session.add(source, &AddOptions::default()).expect("new")
    });
    program.wait_for_notification(|notification| *notification == Notification::Removed(id));
    program.wait(again, "the check", |stat| stat.activity == Activity::Downloading);
    // The old files are gone, and the new torrent knows that.
    assert_eq!(program.stat(again).have_valid, 0);
    assert!(!program.downloads.path().join("again/a").exists());
}

#[test]
fn nothing_that_was_received_is_lost_at_the_end() {
    let (seeder, _, contents) = seeder("end");
    let leecher = Program::start(|_| {});
    let id = leecher.add(contents);
    leecher.connect(id, &seeder);
    leecher.wait(id, "first data", |stat| stat.downloaded > 0);
    let (config, downloads) = leecher.close();
    let leecher = Program::start_in(config, downloads, |_| {});
    leecher.call(|session| session.load_torrents(&AddOptions::default()));
    let stat = leecher.stat(1);
    // Only what was received but not needed any more may be missing.
    assert!(stat.left_until_done + stat.downloaded <= 400_000 + 2 * 16_384, "{stat:#?}");
    leecher.connect(1, &seeder);
    leecher.wait(1, "download", is_seeding);
    assert!(is_same(&leecher.downloads.path().join("end"), &seeder.downloads.path().join("end")));
}

/// A named pipe takes the place of a file. Opening it takes until somebody writes to it, like a
/// disk that does not answer.
#[test]
#[cfg(unix)]
fn the_session_answers_while_the_disk_does_not() {
    let (seeder, stuck, contents) = seeder("stuck");
    let path = seeder.downloads.path().join("stuck/b/c");
    fs::remove_file(&path).expect("removed");
    let status = std::process::Command::new("mkfifo").arg(&path).status().expect("mkfifo");
    assert!(status.success());
    let leecher = Program::start(|_| {});
    let copy = leecher.add(contents);
    leecher.connect(copy, &seeder);
    // The first file can still be read, but it only completes three pieces.
    leecher.wait(copy, "the first file", |stat| stat.have_valid == 3 * 32 * 1024);
    seeder.wait(stuck, "a request", |stat| stat.peers_getting_from_us > 0);

    let start = Instant::now();
    for index in 0..20 {
        let name = format!("other {index}");
        let id = seeder.add(create(seeder.downloads.path(), &name, |_| {}));
        seeder.wait(id, "a torrent on the same disk", is_seeding);
    }
    seeder.call(move |session| {
        session.stop(stuck);
        session.save();
    });
    assert!(start.elapsed() < Duration::from_secs(10), "{:?}", start.elapsed());

    // Without this, the program would wait for the disk at the end.
    drop(fs::File::options().write(true).open(&path).expect("somebody reads"));
}

/// Whatever the user does during a download, no file may end up with wrong contents.
#[test]
fn downloads_survive_impatient_users() {
    let (seeder, _, contents) = seeder("chaos");
    let leecher = Program::start(|_| {});
    let id = leecher.add(contents);
    // This is slow enough for many changes.
    leecher.call(move |session| {
        let speed = Speed::new(150, Scale::Kilo);
        session.set_speed_limit(id, Direction::Down, Limit { is_enabled: true, speed });
    });
    let folders = [leecher.downloads.path().to_owned(), leecher.downloads.path().join("other")];
    let mut random = 12_345_u32;
    let mut log = Vec::new();
    for _ in 0..150 {
        random = random.wrapping_mul(1_103_515_245).wrapping_add(12_345);
        let choice = (random >> 16) % 12;
        log.push(choice);
        let folder = folders[choice as usize % 2].clone();
        leecher.handle.run(move |session| match choice {
            0 => session.stop(id),
            1 => session.verify(id),
            2 | 3 => session.set_location(id, &folder, true),
            4 => session.rename_path(id, "chaos/a", "renamed", |_, _| {}),
            5 => session.rename_path(id, "chaos/renamed", "a", |_, _| {}),
            6 => session.set_files_wanted(id, &[1], false),
            7 => session.set_files_wanted(id, &[1], true),
            _ => session.start(id),
        });
        leecher.connect(id, &seeder);
        std::thread::sleep(Duration::from_millis(u64::from(random >> 24) / 8));
    }
    leecher.handle.run(move |session| {
        session.set_files_wanted(id, &[1], true);
        session.set_speed_limit(id, Direction::Down, Limit::default());
        session.rename_path(id, "chaos/renamed", "a", |_, _| {});
        session.set_location(id, &folders[1], true);
        session.start(id);
    });
    leecher.wait(id, &format!("the end after {log:?}"), |stat| {
        leecher.connect(id, &seeder);
        is_seeding(stat) && stat.left_until_done == 0
    });
    let (old, new) =
        (leecher.downloads.path().join("chaos"), leecher.downloads.path().join("other/chaos"));
    assert!(is_same(&new, &seeder.downloads.path().join("chaos")), "{log:?}");
    assert!(!old.exists(), "{log:?}");
    let stat = leecher.stat(id);
    assert_eq!(stat.error_code, 0, "{}", stat.error_text);
}
