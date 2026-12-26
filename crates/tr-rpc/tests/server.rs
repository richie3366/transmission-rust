//! Requests to a running server.

use std::io::{Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use tempfile::TempDir;
use tr_core::handle::SessionHandle;
use tr_core::settings::load_map;
use tr_rpc::server::RpcServer;
use tr_rpc::{Hook, HookEvent, SessionId};
use tr_variant::{Map, Variant, json};

const TIMEOUT: Duration = Duration::from_secs(10);

/// All servers of a process share one session ID, which ends with the first of them. So only one
/// test runs at a time.
static ONLY_ONE: Mutex<()> = Mutex::new(());

struct Program {
    session: SessionHandle,
    server: RpcServer,
    folder: TempDir,
    port: u16,
    _guard: MutexGuard<'static, ()>,
}

fn free_port() -> u16 {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("a free port");
    listener.local_addr().expect("bound").port()
}

fn start(hook: Hook, change: impl FnOnce(&mut Map, &TempDir)) -> Program {
    // A failed test must not make the others fail.
    let guard = ONLY_ONE.lock().unwrap_or_else(PoisonError::into_inner);
    let folder = tempfile::tempdir().expect("a temporary folder");
    let port = free_port();
    let mut settings = Map::new();
    for key in ["dht_enabled", "lpd_enabled", "port_forwarding_enabled"] {
        settings.insert(key, false);
    }
    settings.insert("ip_endpoints_ipv4", Variant::List(Vec::new()));
    settings.insert("ip_endpoints_ipv6", Variant::List(Vec::new()));
    settings.insert("bind_address_ipv4", "127.0.0.1");
    settings.insert("bind_address_ipv6", "::1");
    settings.insert("peer_port", free_port());
    settings.insert("rpc_enabled", true);
    settings.insert("rpc_bind_address", "127.0.0.1");
    settings.insert("rpc_port", port);
    change(&mut settings, &folder);
    settings.merge(load_map(folder.path(), Map::new()));
    let session = SessionHandle::start(folder.path().to_owned(), settings).expect("started");
    let server = RpcServer::start(&session, hook);
    Program { session, server, folder, port, _guard: guard }
}

fn exchange(stream: &mut (impl Read + Write), headers: &str, body: &str) -> (String, Vec<u8>) {
    let request = format!(
        "POST /transmission/rpc HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n{headers}\
         Content-Length: {}\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).expect("sent");
    let mut answer = Vec::new();
    stream.read_to_end(&mut answer).expect("an answer");
    let end = answer.windows(4).position(|bytes| bytes == b"\r\n\r\n").expect("a header");
    (String::from_utf8_lossy(&answer[..end]).into_owned(), answer[end + 4..].to_vec())
}

fn retry<T>(mut action: impl FnMut() -> Option<T>) -> T {
    let start = Instant::now();
    loop {
        if let Some(result) = action() {
            return result;
        }
        assert!(start.elapsed() < TIMEOUT, "timed out");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn session_header(head: &str) -> String {
    let line = head.lines().find(|line| line.to_lowercase().starts_with("x-transmission-session"));
    format!("{}\r\n", line.expect("a session"))
}

impl Program {
    fn connect(&self) -> TcpStream {
        retry(|| TcpStream::connect((Ipv4Addr::LOCALHOST, self.port)).ok())
    }

    fn send(&self, headers: &str, body: &str) -> (String, Vec<u8>) {
        let (head, _) = exchange(&mut self.connect(), "", "");
        assert!(head.starts_with("HTTP/1.1 409 "), "{head}");
        let headers = headers.to_owned() + &session_header(&head);
        exchange(&mut self.connect(), &headers, body)
    }

    fn call(&self, body: &str) -> Variant {
        let (head, body) = self.send("", body);
        assert!(head.starts_with("HTTP/1.1 200 "), "{head}");
        json::parse(&body).expect("JSON")
    }

    fn close(self) {
        self.session.close(Duration::ZERO);
        // The session saves its state in there until it is closed.
        drop(self.folder);
    }
}

#[test]
fn lists_of_requests_get_lists_of_answers() {
    let program = start(Hook::default(), |_, _| {});
    let answer = program.call(
        r#"[{"jsonrpc": "2.0", "method": "session_get", "id": 1, "params": {"fields": ["rpc_version_semver"]}},
            {"jsonrpc": "2.0", "method": "torrent_start"},
            {"jsonrpc": "2.0", "method": "nonsense", "id": "x"}]"#,
    );
    let answers = answer.as_list().expect("a list");
    assert_eq!(answers.len(), 2);
    let first = answers[0].as_map().and_then(|answer| answer.map("result")).expect("a result");
    assert_eq!(first.str("rpc_version_semver"), Some("6.1.0"));
    let answer = program.call("[]");
    let error = answer.as_map().and_then(|answer| answer.map("error")).expect("an error");
    assert_eq!(error.value("code"), Some(-32600));

    let (head, body) = program.send("", r#"{"jsonrpc": "2.0", "method": "torrent_stop"}"#);
    assert!(head.starts_with("HTTP/1.1 204 ") && body.is_empty(), "{head}");
    program.close();
}

#[test]
fn answers_are_compressed_on_request() {
    let program = start(Hook::default(), |_, _| {});
    let request = r#"{"method": "session-get"}"#;
    let (head, body) = program.send("Accept-Encoding: deflate, gzip\r\n", request);
    assert!(head.to_lowercase().contains("content-encoding: gzip"), "{head}");
    let mut text = String::new();
    flate2::read::GzDecoder::new(&body[..]).read_to_string(&mut text).expect("valid");
    assert!(text.contains("\"rpc-version\":18"), "{text}");
    program.close();
}

#[test]
fn programs_learn_what_clients_do() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&events);
    let hook = Hook::new(move |event| {
        log.lock().expect("not poisoned").push(event);
        // The program wants to ask the user first.
        matches!(event, HookEvent::TorrentRemoving(..))
    });
    let program = start(hook, |_, _| {});
    program.call(
        r#"{"method": "torrent-add", "arguments": {"paused": true,
            "filename": "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567"}}"#,
    );
    program.call(r#"{"method": "torrent-remove", "arguments": {"ids": 1}}"#);
    program.call(r#"{"method": "session-close"}"#);
    let events = events.lock().expect("not poisoned").clone();
    assert_eq!(
        events,
        [HookEvent::TorrentAdded(1), HookEvent::TorrentRemoving(1, false), HookEvent::SessionClose]
    );
    assert_eq!(program.session.call(|session| session.torrents().count()), Ok(1));
    program.close();
}

#[test]
fn changed_settings_restart_the_server() {
    let mut program = start(Hook::default(), |_, _| {});
    drop(program.connect());
    let (old, new) = (program.port, free_port());
    program.session.run(move |session| session.rpc_settings_mut().port = new);
    program.server.restart();
    program.port = new;
    let (head, _) = exchange(&mut program.connect(), "", "");
    assert!(session_header(&head).len() > 48);
    let id = session_header(&head);
    assert!(SessionId::is_local(id.split(": ").nth(1).expect("a value").trim()));
    retry(|| TcpStream::connect((Ipv4Addr::LOCALHOST, old)).is_err().then_some(()));

    program.session.run(|session| session.rpc_settings_mut().is_enabled = false);
    program.server.restart();
    retry(|| TcpStream::connect((Ipv4Addr::LOCALHOST, new)).is_err().then_some(()));
    program.close();
}

#[test]
#[cfg(unix)]
fn unix_sockets_are_supported() {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixStream;

    let program = start(Hook::default(), |settings, folder| {
        let path = folder.path().join("socket");
        settings.insert("rpc_bind_address", format!("unix:{}", path.display()));
        settings.insert("rpc_socket_mode", "0700");
    });
    let path = program.folder.path().join("socket");
    let connect = || retry(|| UnixStream::connect(&path).ok());
    let (head, _) = exchange(&mut connect(), "", "");
    let request = r#"{"method": "session-stats"}"#;
    let (head, _) = exchange(&mut connect(), &session_header(&head), request);
    assert!(head.starts_with("HTTP/1.1 200 "), "{head}");
    let mode = std::fs::metadata(&path).expect("exists").permissions().mode();
    assert_eq!(mode & 0o777, 0o700);
    let folder = program.folder;
    drop(program.server);
    retry(|| (!folder.path().join("socket").exists()).then_some(()));
    program.session.close(Duration::ZERO);
}

#[test]
fn blocklists_are_downloaded() {
    let text = b"example:1.2.3.4-1.2.3.8\nother:5.6.7.8-5.6.7.9\n";
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(text).expect("written");
    let compressed = encoder.finish().expect("finished");
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("a free port");
    let url = format!("http://{}/list.gz", listener.local_addr().expect("bound"));
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("a connection");
        let mut request = [0; 4096];
        assert!(stream.read(&mut request).expect("a request") > 0);
        let head = format!(
            "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
            compressed.len()
        );
        stream.write_all(&[head.as_bytes(), &compressed].concat()).expect("sent");
    });
    let program = start(Hook::default(), |settings, _| {
        settings.insert("blocklist_url", url);
        settings.insert("blocklist_enabled", true);
    });
    let answer = program.call(r#"{"method": "blocklist-update"}"#);
    let arguments = answer.as_map().and_then(|answer| answer.map("arguments")).expect("a map");
    assert_eq!(arguments.value("blocklist-size"), Some(2));
    // The server is gone now.
    let answer = program.call(r#"{"method": "blocklist-update"}"#);
    let result = answer.as_map().and_then(|answer| answer.str("result")).expect("a text");
    assert_eq!(result, "Couldn't fetch blocklist: No Response (0)");
    program.close();
}
