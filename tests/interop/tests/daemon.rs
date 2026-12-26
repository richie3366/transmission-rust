//! What the daemon does apart from its session. The C++ version must pass the same tests.
#![cfg(unix)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use tr_interop::daemon::Daemon;
use tr_interop::{build_programs, cpp_program, root};
use tr_variant::{Map, Variant, json};

const TIMEOUT: Duration = Duration::from_secs(20);
const NAME: &str = "transmission-daemon";
const MAGNET: &str = "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=linked";

/// Runs each test with this port, and with the C++ version if that was built.
macro_rules! daemon_tests {
    ($($name:ident)*) => {
        mod this_port {
            $(#[test]
            fn $name() {
                super::$name(&super::build_programs()(super::NAME));
            })*
        }

        mod cpp {
            $(#[test]
            #[ignore = "needs the C++ build"]
            fn $name() {
                super::$name(&super::cpp_program(super::NAME));
            })*
        }
    };
}

daemon_tests! {
    watched_files_are_added
    watched_files_can_be_removed
    settings_are_read_again
    it_can_run_in_the_background
    it_ends_when_told_to
    torrents_can_start_paused
}

fn wait_until(what: &str, mut is_done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !is_done() {
        assert!(start.elapsed() < TIMEOUT, "timed out: {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn start(program: &Path, args: &[&str], prepare: impl FnOnce(&mut Map, &Path)) -> Daemon {
    let folder = tempfile::tempdir().expect("a temporary folder");
    Daemon::launch(program, args, folder, |settings, folder| prepare(settings, folder.path()))
}

fn send_signal(process: u32, signal: &str) {
    let status = Command::new("kill").args([signal, &process.to_string()]).status();
    assert!(status.expect("run kill").success());
}

fn torrent_names(daemon: &Daemon) -> Vec<String> {
    let mut arguments = Map::new();
    arguments.insert("fields", Variant::List(vec!["name".into()]));
    let answer = daemon.rpc("torrent-get", arguments);
    let names = answer.list("torrents").expect("a list").iter();
    let mut names: Vec<_> =
        names.filter_map(|torrent| Some(torrent.as_map()?.str("name")?.to_owned())).collect();
    names.sort();
    names
}

fn add_watch_folder(settings: &mut Map, folder: &Path) {
    let watched = folder.join("watched");
    fs::create_dir(&watched).expect("a folder");
    let asset = root().join("tests/assets/perfect-pieces.torrent");
    fs::copy(asset, watched.join("early.torrent")).expect("copied");
    settings.insert("watch-dir", watched.to_str().expect("UTF-8"));
    settings.insert("watch-dir-enabled", true);
    settings.insert("start-added-torrents", false);
}

fn watched_files_are_added(program: &Path) {
    let daemon = start(program, &[], add_watch_folder);
    let watched = daemon.folder().join("watched");
    fs::write(watched.join("late.MAGNET"), MAGNET).expect("written");
    fs::write(watched.join("other.txt"), "x").expect("written");
    wait_until("both torrents", || torrent_names(&daemon).len() == 2);
    assert!(torrent_names(&daemon).contains(&"linked".to_owned()));
    let exists = |name: &str| watched.join(name).exists();
    wait_until("new names", || exists("early.torrent.added") && exists("late.MAGNET.added"));
    assert!(!exists("early.torrent") && !exists("late.MAGNET") && exists("other.txt"));
}

fn watched_files_can_be_removed(program: &Path) {
    let daemon = start(program, &[], |settings, folder| {
        add_watch_folder(settings, folder);
        settings.insert("trash-original-torrent-files", true);
    });
    let watched = daemon.folder().join("watched");
    wait_until("removal", || fs::read_dir(&watched).expect("a folder").next().is_none());
    assert_eq!(torrent_names(&daemon).len(), 1);
}

fn settings_are_read_again(program: &Path) {
    let daemon = start(program, &[], |_, _| {});
    let path = daemon.folder().join("config/settings.json");
    let old = fs::read_to_string(&path).expect("settings");
    let mut settings = json::parse(old.as_bytes()).expect("JSON");
    let map = settings.as_map_mut().expect("a map");
    map.insert("speed-limit-down", 1234);
    map.insert("speed-limit-down-enabled", true);
    fs::write(&path, json::to_pretty(&settings)).expect("written");
    let log = daemon.folder().join("log");
    fs::rename(&log, daemon.folder().join("old-log")).expect("renamed");

    send_signal(daemon.process_id(), "-HUP");
    wait_until("the new limit", || {
        daemon.rpc("session-get", Map::new()).value("speed-limit-down") == Some(1234_i64)
    });
    wait_until("a new log", || log.exists());
}

/// Ends a process in the background if a test fails.
struct Background(u32);

impl Drop for Background {
    fn drop(&mut self) {
        let _ = Command::new("kill")
            .args(["-KILL", &self.0.to_string()])
            .stderr(Stdio::null())
            .status();
    }
}

fn is_running(process: u32) -> bool {
    let status =
        Command::new("kill").args(["-0", &process.to_string()]).stderr(Stdio::null()).status();
    status.expect("run kill").success()
}

fn it_can_run_in_the_background(program: &Path) {
    let folder = tempfile::tempdir().expect("a temporary folder");
    // Most settings only keep the daemon away from the network.
    let settings = r#"{"dht-enabled": false, "lpd-enabled": false, "port-forwarding-enabled": false,
        "ip-endpoints-ipv4": [], "ip-endpoints-ipv6": [], "bind-address-ipv4": "127.0.0.1",
        "bind-address-ipv6": "::1", "peer-port-random-on-start": true}"#;
    let file = |name: &str| -> PathBuf { folder.path().join(name) };
    fs::write(file("settings.json"), settings).expect("written");
    // A relative path must still work, so the program may not change its folder.
    fs::create_dir(file("watched")).expect("a folder");
    let asset = root().join("tests/assets/perfect-pieces.torrent");
    fs::copy(asset, file("watched/a.torrent")).expect("copied");
    let socket = format!("unix:{}", file("socket").display());
    let output = Command::new(program)
        .args(["-g", ".", "-x", "pid", "-e", "log", "--log-level=debug", "-r", &socket])
        .args(["-c", "watched", "-w", "downloads", "--paused"])
        .current_dir(folder.path())
        .env("HOME", folder.path())
        .env_remove("TRANSMISSION_HOME")
        .output()
        .expect("started");
    assert!(output.status.success(), "{output:?}");
    assert!(output.stdout.is_empty() && output.stderr.is_empty(), "{output:?}");

    let read_process = || fs::read_to_string(file("pid")).ok()?.parse().ok();
    let mut process = None;
    wait_until("the process ID", || {
        process = read_process();
        process.is_some()
    });
    let process = Background(process.expect("just found"));
    wait_until("the torrent", || file("watched/a.torrent.added").exists());
    wait_until("the socket", || file("socket").exists());
    assert!(is_running(process.0));

    send_signal(process.0, "-TERM");
    wait_until("the end", || !is_running(process.0));
    assert!(!file("pid").exists() && !file("socket").exists());
    assert!(fs::read_to_string(file("log")).is_ok_and(|log| log.contains("Saved pidfile 'pid'")));
}

fn it_ends_when_told_to(program: &Path) {
    for signal in ["-TERM", "-INT"] {
        let mut daemon = start(program, &["-u", "me"], |_, _| {});
        send_signal(daemon.process_id(), signal);
        assert_eq!(daemon.wait(), Some(0));
        let settings = fs::read(daemon.folder().join("config/settings.json")).expect("settings");
        let settings = json::parse(&settings).expect("JSON");
        let settings = settings.as_map().expect("a map");
        // Arguments become part of the settings.
        assert_eq!(settings.str("rpc-username"), Some("me"));
    }
    // The answer must arrive before the program ends.
    for _ in 0..5 {
        let mut daemon = start(program, &[], |_, _| {});
        let _ = daemon.rpc("session-close", Map::new());
        assert_eq!(daemon.wait(), Some(0));
    }
}

fn torrents_can_start_paused(program: &Path) {
    const STOPPED: i64 = 0;
    let is_stopped = |daemon: &Daemon| {
        let mut arguments = Map::new();
        arguments.insert("fields", Variant::List(vec!["status".into()]));
        let answer = daemon.rpc("torrent-get", arguments);
        let torrents = answer.list("torrents").expect("a list");
        let status = torrents.first().and_then(|torrent| torrent.as_map()?.value("status"));
        status.map(|status: i64| status == STOPPED)
    };
    let daemon = start(program, &[], |_, _| {});
    let mut arguments = Map::new();
    let asset = root().join("tests/assets/perfect-pieces.torrent");
    arguments.insert("filename", asset.to_str().expect("UTF-8"));
    let _ = daemon.rpc("torrent-add", arguments);
    assert_eq!(is_stopped(&daemon), Some(false));
    let folder = daemon.stop();

    let daemon = Daemon::launch(program, &["--paused"], folder, |_, _| {});
    wait_until("the torrent", || is_stopped(&daemon).is_some());
    assert_eq!(is_stopped(&daemon), Some(true));
}

/// The C++ version only does this if it was built with systemd.
#[cfg(target_os = "linux")]
#[test]
fn systemd_is_told_about_the_state() {
    use std::os::unix::net::UnixDatagram;

    let folder = tempfile::tempdir().expect("a temporary folder");
    let path = folder.path().join("notify");
    let socket = UnixDatagram::bind(&path).expect("bound");
    socket.set_read_timeout(Some(TIMEOUT)).expect("set");
    let mut child = Command::new(build_programs()(NAME))
        .args(["-f", "-O", "-Y", "-M", "-i", "127.0.0.1", "-I", "::1", "-r", "unix:s", "-g", "."])
        .current_dir(folder.path())
        .env("HOME", folder.path())
        .env("NOTIFY_SOCKET", &path)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("started");
    let process = Background(child.id());
    let wait_for = |text: &str| {
        let mut buffer = [0; 1000];
        loop {
            let len = socket.recv(&mut buffer).expect("a message");
            let message = String::from_utf8_lossy(&buffer[..len]);
            if message.contains(text) {
                return message.into_owned();
            }
        }
    };
    wait_for(&format!("MAINPID={}\n", process.0));
    wait_for("READY=1\n");
    wait_for("STATUS=Idle.\n");
    send_signal(process.0, "-HUP");
    let message = wait_for("RELOADING=1\n");
    let time = message.lines().find_map(|line| line.strip_prefix("MONOTONIC_USEC="));
    assert!(time.and_then(|time| time.parse::<u64>().ok()).is_some_and(|time| time > 0));
    wait_for("READY=1\n");
    send_signal(process.0, "-TERM");
    wait_for("STATUS=Closing");
    assert!(child.wait().expect("ended").success());
}
