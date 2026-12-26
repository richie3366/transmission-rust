//! Sends the same requests to the C++ daemon and to this port, and compares the answers.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, TcpStream};
use std::path::Path;
use std::time::{Duration, Instant};

use tempfile::TempDir;
use tr_core::handle::SessionHandle;
use tr_core::session::AddOptions;
use tr_core::settings::load_map;
use tr_crypto::encoding::to_base64;
use tr_interop::daemon::{Daemon, free_port};
use tr_metainfo::builder::{Builder, Progress};
use tr_rpc::Hook;
use tr_rpc::server::RpcServer;
use tr_variant::{Map, Variant, json};

const TIMEOUT: Duration = Duration::from_secs(20);
/// How long two programs may take to reach the same state.
const SETTLE_TIME: Duration = Duration::from_secs(8);

struct Answer {
    status: u16,
    /// Names are in lower case.
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

fn send(port: u16, method: &str, path: &str, headers: &[(&str, &str)], body: &str) -> Answer {
    let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).expect("a server");
    stream.set_read_timeout(Some(TIMEOUT)).expect("supported");
    let mut head = format!("{method} {path} HTTP/1.1\r\nConnection: close\r\n");
    if !headers.iter().any(|(name, _)| *name == "Host") {
        head += "Host: 127.0.0.1\r\n";
    }
    for (name, value) in headers {
        let _ = write!(head, "{name}: {value}\r\n");
    }
    let _ = write!(head, "Content-Length: {}\r\n\r\n", body.len());
    stream.write_all(head.as_bytes()).expect("sent");
    stream.write_all(body.as_bytes()).expect("sent");
    let mut answer = Vec::new();
    stream.read_to_end(&mut answer).expect("an answer");
    let end = answer.windows(4).position(|bytes| bytes == b"\r\n\r\n").expect("a header");
    let head = String::from_utf8_lossy(&answer[..end]).into_owned();
    let mut lines = head.lines();
    let status = lines.next().and_then(|line| line.split(' ').nth(1)).expect("a status");
    Answer {
        status: status.parse().expect("a number"),
        headers: lines
            .filter_map(|line| line.split_once(": "))
            .map(|(name, value)| (name.to_ascii_lowercase(), value.to_owned()))
            .collect(),
        body: answer[end + 4..].to_vec(),
    }
}

fn session_id(port: u16) -> String {
    let answer = send(port, "POST", "/transmission/rpc", &[], "{}");
    answer.headers["x-transmission-session-id"].clone()
}

/// This port, with settings like those of the daemon.
struct Port {
    session: SessionHandle,
    _server: RpcServer,
    folder: TempDir,
    rpc_port: u16,
}

impl Port {
    fn start(change: impl FnOnce(&mut Map)) -> Self {
        let folder = tempfile::tempdir().expect("a temporary folder");
        let rpc_port = free_port();
        fs::create_dir(folder.path().join("downloads")).expect("created");
        let mut settings = Map::new();
        for key in [
            "dht_enabled",
            "lpd_enabled",
            "port_forwarding_enabled",
            "blocklist_enabled",
            "rpc_host_whitelist_enabled",
            "download_queue_enabled",
        ] {
            settings.insert(key, false);
        }
        settings.insert("ip_endpoints_ipv4", Variant::List(Vec::new()));
        settings.insert("ip_endpoints_ipv6", Variant::List(Vec::new()));
        settings.insert("bind_address_ipv4", "127.0.0.1");
        settings.insert("bind_address_ipv6", "::1");
        settings.insert("rpc_bind_address", "127.0.0.1");
        settings.insert("rpc_enabled", true);
        settings.insert("rpc_port", rpc_port);
        settings.insert("peer_port", free_port());
        let downloads = folder.path().join("downloads").to_string_lossy().into_owned();
        // The daemon takes this from its home folder.
        let home = folder.path().join("Downloads").to_string_lossy().into_owned();
        settings.insert("incomplete_dir", home);
        settings.insert("download_dir", downloads);
        change(&mut settings);
        let config = folder.path().join("config");
        settings.merge(load_map(&config, Map::new()));
        let session = SessionHandle::start(config, settings).expect("started");
        session.run(|session| {
            session.load_torrents(&AddOptions::default());
        });
        let server = RpcServer::start(&session, Hook::default());
        let start = Instant::now();
        while TcpStream::connect((Ipv4Addr::LOCALHOST, rpc_port)).is_err() {
            assert!(start.elapsed() < TIMEOUT, "no RPC server");
            std::thread::sleep(Duration::from_millis(10));
        }
        Self { session, _server: server, folder, rpc_port }
    }
}

impl Drop for Port {
    fn drop(&mut self) {
        self.session.close(Duration::ZERO);
    }
}

fn use_web_folder() {
    // SAFETY: each test has a process of its own with nextest, and no other thread runs yet.
    #[allow(unsafe_code)]
    unsafe {
        std::env::set_var(
            "TRANSMISSION_WEB_HOME",
            tr_interop::root().join("transmission/web/public_html"),
        );
    }
}

/// Creates a torrent with a few files and trackers.
fn torrent(folder: &Path, name: &str) -> String {
    for (path, size) in [("a.txt", 90_000), ("b/c.mp3", 200_000), ("b/d.txt", 50_000)] {
        let path = folder.join(name).join(path);
        fs::create_dir_all(path.parent().expect("a folder")).expect("created");
        fs::write(path, vec![7; size]).expect("written");
    }
    let mut builder = Builder::new(&folder.join(name));
    builder.set_piece_size(32 * 1024);
    builder.hash_pieces(&Progress::default()).expect("readable");
    builder.trackers.add("http://a.example.org:99/announce");
    builder.trackers.add("udp://b.example.net:1234/announce");
    builder.comment = "a comment".to_owned();
    builder.webseeds.push("http://w.example/x/".to_owned());
    builder.anonymize = true;
    to_base64(&builder.to_bytes())
}

/// Replaces what is different each time.
fn mask(value: &mut Variant, folder: &str) {
    const VOLATILE: [&str; 29] = [
        "session_id",
        "session-id",
        "peer-port",
        "peer_port",
        "version",
        "download-dir-free-space",
        "download_dir_free_space",
        "size-bytes",
        "size_bytes",
        "secondsActive",
        "seconds_active",
        "addedDate",
        "added_date",
        "activityDate",
        "activity_date",
        "doneDate",
        "done_date",
        "editDate",
        "edit_date",
        "startDate",
        "start_date",
        "lastScrapeStartTime",
        "last_scrape_start_time",
        "lastScrapeTime",
        "last_scrape_time",
        "nextScrapeTime",
        "next_scrape_time",
        "manualAnnounceTime",
        "manual_announce_time",
    ];
    match value {
        Variant::Bytes(_) => {
            if let Some(text) = value.as_str().map(|text| text.replace(folder, "FOLDER")) {
                *value = text.as_str().into();
            }
        }
        // Tables become lists of maps, so that it is clear what each value means.
        Variant::List(list) if matches!(&list[..], [Variant::List(names), ..] if names.len() == ALL_FIELDS.len()) =>
        {
            let names: Vec<String> = list[0]
                .as_list()
                .into_iter()
                .flatten()
                .filter_map(Variant::as_str)
                .map(str::to_owned)
                .collect();
            for row in &mut list[1..] {
                let values = row.as_list().unwrap_or_default().to_vec();
                *row = Variant::Map(names.iter().cloned().zip(values).collect());
                mask(row, folder);
            }
        }
        Variant::List(list) => list.iter_mut().for_each(|item| mask(item, folder)),
        Variant::Map(map) => {
            let mut keys: Vec<String> = map.iter().map(|(key, _)| key.to_string()).collect();
            // If the host is unknown, this port says so at once. The C++ version waits.
            if map.str("announce").is_some_and(|url| url.starts_with("udp://")) {
                let is_result =
                    |key: &String| key != "scrape" && key.to_lowercase().contains("scrape");
                keys.extract_if(.., |key| is_result(key)).for_each(|key| drop(map.remove(&key)));
            }
            for key in keys {
                let is_tracker = map.contains("announce") && key == "id";
                let Some(item) = map.get_mut(&key) else {
                    continue;
                };
                if is_tracker {
                    // It depends on how many trackers the program has seen.
                    *item = Variant::Int(0);
                } else if VOLATILE.contains(&key.as_str()) {
                    // Whether there is a value at all must still be the same.
                    *item = match &*item {
                        Variant::Bytes(_) => "TEXT".into(),
                        Variant::Int(number) => Variant::Int(number.signum()),
                        other => other.clone(),
                    };
                } else {
                    mask(item, folder);
                }
            }
        }
        // Both round to what a `float` can hold, but at different places.
        Variant::Double(number) => *number = (*number * 1e5).round() / 1e5,
        _ => {}
    }
}

/// The answer in a form that can be compared and read.
fn show(answer: &Answer, folder: &str) -> String {
    let mut text = format!("{}\n", answer.status);
    let names = [
        "server",
        "x-frame-options",
        "content-security-policy",
        "www-authenticate",
        "location",
        "allow",
    ];
    for name in names {
        if let Some(value) = answer.headers.get(name) {
            let _ = writeln!(text, "{name}: {value}");
        }
    }
    let kind = answer.headers.get("content-type").map(String::as_str).unwrap_or_default();
    if let Some(mut value) = kind.contains("json").then(|| json::parse(&answer.body).ok()).flatten()
    {
        mask(&mut value, folder);
        text += &String::from_utf8_lossy(&json::to_pretty(&value));
    } else if kind.contains("html") || answer.body.len() < 1000 {
        let body = String::from_utf8_lossy(&answer.body);
        // Session IDs have 48 characters.
        let is_id =
            |word: &&str| word.len() == 48 && word.bytes().all(|byte| byte.is_ascii_alphanumeric());
        let id = body.split(|c: char| !c.is_ascii_alphanumeric()).find(is_id);
        text += &id.map_or_else(|| body.to_string(), |id| body.replace(id, "ID"));
    } else {
        let _ = write!(text, "{} bytes", answer.body.len());
    }
    text
}

struct Pair {
    daemon: Daemon,
    port: Port,
    ids: [String; 2],
}

impl Pair {
    fn start(change: impl Fn(&mut Map)) -> Self {
        use_web_folder();
        let daemon = Daemon::start(|settings, _| change(settings));
        let port = Port::start(|settings| {
            let mut converted = Variant::Map(Map::new());
            if let Variant::Map(map) = &mut converted {
                change(map);
            }
            tr_variant::api_compat::convert_incoming(&mut converted);
            if let Variant::Map(map) = converted {
                for (key, value) in map {
                    settings.insert(key, value);
                }
            }
        });
        Self { daemon, port, ids: [String::new(), String::new()] }
    }

    fn folders(&self) -> [String; 2] {
        [self.daemon.folder(), self.port.folder.path()]
            .map(|path| path.to_string_lossy().into_owned())
    }

    /// Sends a request to both. `FOLDER` stands for the folder of each.
    fn compare(&self, method: &str, path: &str, headers: &[(&str, &str)], body: &str) {
        let folders = self.folders();
        let ports = [self.daemon.rpc_port, self.port.rpc_port];
        let answer = |index: usize| {
            let mut headers = headers.to_vec();
            if !self.ids[index].is_empty() {
                headers.push(("X-Transmission-Session-Id", &self.ids[index]));
            }
            let body = body.replace("FOLDER", &folders[index]);
            show(&send(ports[index], method, path, &headers, &body), &folders[index])
        };
        let mut answers = [answer(0), answer(1)];
        // Trackers are asked in the background, so both need time to reach the same state.
        // Asking for torrents again is harmless.
        let can_repeat = body.contains("torrent-get") || body.contains("torrent_get");
        let start = Instant::now();
        while can_repeat && answers[0] != answers[1] && start.elapsed() < SETTLE_TIME {
            std::thread::sleep(Duration::from_millis(50));
            answers = [answer(0), answer(1)];
        }
        assert_eq!(answers[1], answers[0], "right: C++, left: this port\n{method} {path}\n{body}");
    }

    fn rpc(&self, body: &str) {
        self.compare("POST", "/transmission/rpc", &[], body);
    }

    fn log_in(&mut self) {
        self.ids = [session_id(self.daemon.rpc_port), session_id(self.port.rpc_port)];
    }

    /// Adds torrents that are complete or empty, and waits until they were checked.
    fn add_torrents(&self) {
        let source = tempfile::tempdir().expect("a temporary folder");
        for (name, is_complete) in [("complete", true), ("empty", false)] {
            for folder in [self.daemon.folder(), self.port.folder.path()] {
                if is_complete {
                    torrent(&folder.join("downloads"), name);
                }
            }
            let metainfo = torrent(source.path(), name);
            self.rpc(&format!(
                r#"{{"method": "torrent-add", "tag": 7, "arguments": {{"metainfo": "{metainfo}", "paused": true, "labels": ["x"]}}}}"#
            ));
        }
        for port in [self.daemon.rpc_port, self.port.rpc_port] {
            let index = usize::from(port == self.port.rpc_port);
            let start = Instant::now();
            loop {
                let headers = [("X-Transmission-Session-Id", self.ids[index].as_str())];
                let body = r#"{"method": "torrent-get", "arguments": {"fields": ["status"]}}"#;
                let answer = send(port, "POST", "/transmission/rpc", &headers, body);
                let text = String::from_utf8_lossy(&answer.body).into_owned();
                if !text.contains("\"status\":1") && !text.contains("\"status\":2") {
                    break;
                }
                assert!(start.elapsed() < TIMEOUT, "still checking");
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }
}

#[test]
#[ignore = "needs the C++ build"]
fn http_rules_are_the_same() {
    let mut pair = Pair::start(|settings| settings.insert("rpc-host-whitelist-enabled", true));
    let rpc = "/transmission/rpc";
    type Check = (&'static str, &'static str, &'static [(&'static str, &'static str)]);
    let checks: [Check; 17] = [
        ("GET", "/", &[]),
        ("GET", "/transmission", &[]),
        ("GET", "/transmission/", &[]),
        ("GET", "/transmission/web", &[]),
        ("GET", "/transmission/web/", &[]),
        ("GET", "/transmission/web/index.html?x=1", &[]),
        ("GET", "/transmission/web/transmission-app.js", &[]),
        ("GET", "/transmission/web/images/../index.html", &[]),
        ("POST", "/transmission/web/index.html", &[]),
        ("GET", "/transmission/unknown", &[]),
        ("GET", rpc, &[]),
        ("POST", rpc, &[]),
        ("POST", "/transmission/rpc/", &[]),
        ("POST", "/transmission/rpc?x", &[]),
        ("OPTIONS", rpc, &[]),
        ("POST", rpc, &[("Host", "evil.example")]),
        ("POST", rpc, &[("Host", "localhost:9091")]),
    ];
    for (method, path, headers) in checks {
        pair.compare(method, path, headers, "{}");
    }
    pair.log_in();
    pair.compare("GET", rpc, &[], "");
    pair.compare("POST", rpc, &[], "{}");
}

#[test]
#[ignore = "needs the C++ build"]
fn passwords_are_checked_the_same_way() {
    let mut pair = Pair::start(|settings| {
        settings.insert("rpc-authentication-required", true);
        settings.insert("rpc-username", "me");
        settings.insert("rpc-password", "secret");
        settings.insert("anti-brute-force-enabled", true);
        settings.insert("anti-brute-force-threshold", Variant::Int(3));
    });
    let basic = |text: &str| format!("Basic {}", to_base64(text.as_bytes()));
    let good = basic("me:secret");
    let rpc = "/transmission/rpc";
    pair.compare("POST", rpc, &[("Authorization", &good)], "{}");
    for bad in [basic("me:wrong"), basic("you:secret"), basic("me"), "Bearer x".to_owned()] {
        pair.compare("POST", rpc, &[("Authorization", &bad)], "{}");
        pair.compare("POST", rpc, &[("Authorization", &good)], "{}");
    }
    pair.ids = ["x".to_owned(), "x".to_owned()];
    for _ in 0..4 {
        pair.compare("POST", rpc, &[], "{}");
    }
    // Now not even the right password helps.
    pair.compare("POST", rpc, &[("Authorization", &good)], "{}");
}

#[test]
#[ignore = "needs the C++ build"]
fn malformed_requests_get_the_same_answers() {
    let mut pair = Pair::start(|_| {});
    pair.log_in();
    for body in [
        "[1]",
        "5",
        "\"x\"",
        "{}",
        r#"{"method": "x"}"#,
        r#"{"method": "x", "tag": 5}"#,
        r#"{"jsonrpc": "2.0", "method": "x"}"#,
        r#"{"jsonrpc": "2.0", "method": "x", "id": 5}"#,
        r#"{"jsonrpc": "2.0", "method": "session_get", "id": [5]}"#,
        r#"{"jsonrpc": "1.0", "method": "session_get", "id": 5}"#,
        r#"{"jsonrpc": "2.0", "method": "session-get", "id": 5}"#,
        r#"{"jsonrpc": "2.0", "method": "torrent_get", "id": "a"}"#,
        r#"{"method": "torrent-get", "tag": 1}"#,
        r#"[{"jsonrpc": "2.0", "method": "torrent_start"}]"#,
        r#"[{"jsonrpc": "2.0", "method": "torrent_start"}, 5, {"jsonrpc": "2.0", "method": "x", "id": null},
            {"method": "session-get", "tag": 5}, {"jsonrpc": "2.0", "method": "torrent_stop", "id": 1.5}]"#,
    ] {
        pair.rpc(body);
    }
}

#[test]
#[ignore = "needs the C++ build"]
fn sessions_look_the_same() {
    let mut pair = Pair::start(|_| {});
    pair.log_in();
    for body in [
        r#"{"method": "session-get", "tag": 1}"#,
        r#"{"jsonrpc": "2.0", "method": "session_get", "id": 1}"#,
        r#"{"method": "session-get", "arguments": {"fields": ["encryption", "nonsense", "units"]}}"#,
        r#"{"method": "session-stats", "tag": 1}"#,
        r#"{"jsonrpc": "2.0", "method": "session_stats", "id": 1}"#,
        r#"{"method": "session-set", "arguments": {"speed-limit-down": 55, "alt-speed-enabled": true,
            "encryption": "tolerated", "seedRatioLimit": 1.5, "idle-seeding-limit": 7, "rpc-port": 1,
            "script-torrent-done-filename": "/x", "queue-stalled-minutes": -5, "tcp-enabled": false}}"#,
        r#"{"method": "session-get"}"#,
        r#"{"method": "session-set", "arguments": {"encryption": "nonsense"}}"#,
        r#"{"method": "session-set", "arguments": {"download-dir": "relative"}}"#,
        r#"{"jsonrpc": "2.0", "method": "session_set", "id": 1, "params": {"incomplete_dir": "x"}}"#,
        r#"{"jsonrpc": "2.0", "method": "session_set", "id": 1, "params": {"preferred_transports": ["utp", "utp"]}}"#,
        r#"{"jsonrpc": "2.0", "method": "session_set", "id": 1, "params": {"preferred_transports": ["tcp"]}}"#,
        r#"{"jsonrpc": "2.0", "method": "session_get", "id": 1}"#,
        r#"{"method": "free-space", "arguments": {"path": "relative"}}"#,
        r#"{"method": "free-space"}"#,
        r#"{"method": "free-space", "arguments": {"path": "/"}}"#,
        r#"{"jsonrpc": "2.0", "method": "free_space", "id": 1, "params": {"path": "/does/not/exist"}}"#,
        r#"{"method": "group-set", "arguments": {"name": ""}}"#,
        r#"{"method": "group-set", "arguments": {"name": "slow", "speed-limit-up": 5, "speed-limit-up-enabled": true}}"#,
        r#"{"method": "group-get", "tag": 1}"#,
        r#"{"jsonrpc": "2.0", "method": "group_get", "id": 1, "params": {"name": ["fast"]}}"#,
        r#"{"method": "port-test", "arguments": {"ip_protocol": "x"}}"#,
    ] {
        pair.rpc(body);
    }
}

#[test]
#[ignore = "needs the C++ build"]
fn torrents_look_the_same() {
    let mut pair = Pair::start(|_| {});
    pair.log_in();
    pair.add_torrents();
    let all: Vec<String> = ALL_FIELDS.iter().map(|field| format!("\"{field}\"")).collect();
    let all = all.join(", ");
    let get = format!(
        r#"{{"jsonrpc": "2.0", "method": "torrent_get", "id": 1, "params": {{"fields": [{all}]}}}}"#
    );
    pair.rpc(&get);
    pair.rpc(&get.replace(r#""params": {"#, r#""params": {"format": "table", "#));
    pair.rpc(&format!(r#"{{"method": "torrent-get", "arguments": {{"fields": [{all}]}}}}"#));
    for arguments in [
        r#""fields": ["id", "name"], "ids": 2"#,
        r#""fields": ["id", "name"], "ids": [1, 99]"#,
        r#""fields": ["id"], "ids": []"#,
        r#""fields": ["nonsense"]"#,
        r#""fields": ["id"], "ids": "0123456789012345678901234567890123456789""#,
    ] {
        pair.rpc(&format!(r#"{{"method": "torrent-get", "arguments": {{{arguments}}}}}"#));
    }

    for arguments in [
        r#""ids": 2, "bandwidthPriority": 1, "downloadLimit": 9, "downloadLimited": true, "peer-limit": 5"#,
        r#""ids": 2, "labels": ["b", "a", "b"], "group": "slow", "honorsSessionLimits": false"#,
        r#""ids": 2, "labels": ["a,b"]"#,
        r#""ids": 2, "labels": [" "]"#,
        r#""ids": 2, "files-unwanted": [0, 2], "priority-high": [1], "priority-low": [0]"#,
        r#""ids": 2, "files-wanted": [9]"#,
        r#""ids": 2, "files-wanted": []"#,
        r#""ids": 2, "seedRatioLimit": 1.25, "seedRatioMode": 1, "seedIdleLimit": 3, "seedIdleMode": 2"#,
        r#""ids": 2, "queuePosition": 0, "sequential_download": true, "sequential_download_from_piece": 2"#,
        r#""ids": 2, "sequential_download_from_piece": 2000"#,
        r#""ids": 2, "trackerAdd": ["http://c.example/announce", "nonsense"]"#,
        r#""ids": 2, "trackerAdd": ["http://c.example/announce"]"#,
        r#""ids": 2, "trackerRemove": [9999]"#,
        r#""ids": 2, "trackerList": "http://d.example/announce\n\nhttp://e.example/announce""#,
        r#""ids": 2, "trackerList": "nonsense""#,
    ] {
        pair.rpc(&format!(r#"{{"method": "torrent-set", "arguments": {{{arguments}}}}}"#));
        pair.rpc(&get);
    }

    for body in [
        r#"{"method": "torrent-rename-path", "arguments": {"ids": 1, "path": "complete/b", "name": "new"}}"#,
        r#"{"method": "torrent-rename-path", "arguments": {"ids": 1, "path": "complete/x", "name": "new"}}"#,
        r#"{"jsonrpc": "2.0", "method": "torrent_rename_path", "id": 1, "params": {"path": "x", "name": "y"}}"#,
        r#"{"method": "torrent-set-location", "arguments": {"ids": 1}}"#,
        r#"{"method": "torrent-set-location", "arguments": {"ids": 1, "location": "x"}}"#,
        r#"{"method": "torrent-set-location", "arguments": {"ids": 1, "location": "FOLDER/moved", "move": true}}"#,
        r#"{"method": "queue-move-bottom", "arguments": {"ids": [2]}}"#,
        r#"{"method": "torrent-reannounce", "arguments": {"ids": 1}}"#,
        r#"{"method": "torrent-stop"}"#,
    ] {
        pair.rpc(body);
        pair.rpc(&get);
    }
    pair.rpc(r#"{"method": "torrent-remove", "arguments": {"ids": 2, "delete-local-data": true}}"#);
    // Changes in the second in which the program was started do not count.
    std::thread::sleep(Duration::from_millis(1100));
    pair.rpc(r#"{"method": "torrent-set", "arguments": {"ids": 1, "labels": ["new"]}}"#);
    pair.rpc(&get.replace(r#""params": {"#, r#""params": {"ids": "recently_active", "#));
    for index in 0..2 {
        let folders = pair.folders();
        assert!(!Path::new(&folders[index]).join("downloads/empty").exists());
        assert!(Path::new(&folders[index]).join("moved/complete/new/c.mp3").exists());
    }
}

#[test]
#[ignore = "needs the C++ build"]
fn torrents_are_added_the_same_way() {
    let mut pair = Pair::start(|_| {});
    pair.log_in();
    let link = "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=some+name&tr=http%3A%2F%2Fx.example%2Fa";
    for arguments in [
        String::new(),
        r#""filename": """#.to_owned(),
        r#""filename": "/does/not/exist.torrent""#.to_owned(),
        r#""metainfo": "eHh4""#.to_owned(),
        format!(r#""filename": "{link}", "download-dir": "relative""#),
        format!(r#""filename": "{link}", "labels": ["a,b"]"#),
        format!(
            r#""filename": "{link}", "paused": true, "bandwidthPriority": -1, "peer-limit": 3"#
        ),
        format!(r#""filename": "{link}""#),
        r#""filename": "http://127.0.0.1:1/x.torrent""#.to_owned(),
    ] {
        pair.rpc(&format!(
            r#"{{"method": "torrent-add", "tag": 3, "arguments": {{{arguments}}}}}"#
        ));
        pair.rpc(
            &format!(r#"{{"jsonrpc": "2.0", "method": "torrent_add", "id": 3, "params": {{{arguments}}}}}"#)
                .replace("download-dir", "download_dir")
                .replace("bandwidthPriority", "bandwidth_priority")
                .replace("peer-limit", "peer_limit"),
        );
    }
    pair.rpc(r#"{"method": "torrent-get", "arguments": {"fields": ["name", "status", "magnetLink", "peer-limit", "bandwidthPriority", "metadataPercentComplete", "pieceCount", "eta", "isFinished", "torrentFile"]}}"#);
}

const ALL_FIELDS: [&str; 81] = [
    "activity_date",
    "added_date",
    "availability",
    "bandwidth_priority",
    "bytes_completed",
    "comment",
    "corrupt_ever",
    "creator",
    "date_created",
    "desired_available",
    "done_date",
    "download_dir",
    "download_limit",
    "download_limited",
    "downloaded_ever",
    "edit_date",
    "error",
    "error_string",
    "eta",
    "eta_idle",
    "file_count",
    "file_stats",
    "files",
    "group",
    "hash_string",
    "have_unchecked",
    "have_valid",
    "honors_session_limits",
    "id",
    "is_finished",
    "is_private",
    "is_stalled",
    "labels",
    "left_until_done",
    "magnet_link",
    "manual_announce_time",
    "max_connected_peers",
    "metadata_percent_complete",
    "name",
    "peer_limit",
    "peers",
    "peers_connected",
    "peers_from",
    "peers_getting_from_us",
    "peers_sending_to_us",
    "percent_complete",
    "percent_done",
    "piece_count",
    "piece_size",
    "pieces",
    "primary_mime_type",
    "priorities",
    "queue_position",
    "rate_download",
    "rate_upload",
    "recheck_progress",
    "seconds_downloading",
    "seconds_seeding",
    "seed_idle_limit",
    "seed_idle_mode",
    "seed_ratio_limit",
    "seed_ratio_mode",
    "sequential_download",
    "sequential_download_from_piece",
    "size_when_done",
    "source",
    "start_date",
    "status",
    "torrent_file",
    "total_size",
    "tracker_list",
    "tracker_stats",
    "trackers",
    "upload_limit",
    "upload_limited",
    "upload_ratio",
    "uploaded_ever",
    "wanted",
    "webseeds",
    "webseeds_ex",
    "webseeds_sending_to_us",
];
