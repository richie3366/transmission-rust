//! Runs the C++ daemon in a folder of its own.
//!
//! It only uses the loopback interface and contacts nobody by itself.

use std::fs;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use tempfile::TempDir;
use tr_variant::{Map, Variant, benc, json};

use crate::{cpp_program, root};

const START_TIMEOUT: Duration = Duration::from_secs(20);

pub struct Daemon {
    child: Child,
    /// `None` after [`Self::stop`].
    folder: Option<TempDir>,
    pub peer_port: u16,
    pub rpc_port: u16,
}

/// Finds a port that is free for TCP right now.
///
/// # Panics
///
/// If there is none.
#[must_use]
pub fn free_port() -> u16 {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("a free port");
    listener.local_addr().expect("bound").port()
}

fn settings(peer_port: u16, rpc_port: u16) -> Map {
    let mut map = Map::new();
    for key in [
        "dht-enabled",
        "lpd-enabled",
        "port-forwarding-enabled",
        "blocklist-enabled",
        "rpc-authentication-required",
        "rpc-host-whitelist-enabled",
        "download-queue-enabled",
    ] {
        map.insert(key, false);
    }
    // Otherwise it asks public servers for our address.
    map.insert("ip-endpoints-ipv4", Variant::List(Vec::new()));
    map.insert("ip-endpoints-ipv6", Variant::List(Vec::new()));
    map.insert("bind-address-ipv4", "127.0.0.1");
    map.insert("bind-address-ipv6", "::1");
    map.insert("rpc-bind-address", "127.0.0.1");
    map.insert("peer-port", Variant::Int(peer_port.into()));
    map.insert("rpc-port", Variant::Int(rpc_port.into()));
    map
}

impl Daemon {
    /// Starts the daemon. `prepare` can change its settings and files first.
    ///
    /// # Panics
    ///
    /// If it does not start, most likely because the C++ version was not built.
    #[must_use]
    pub fn start(prepare: impl FnOnce(&mut Map, &TempDir)) -> Self {
        Self::start_in(tempfile::tempdir().expect("a temporary folder"), prepare)
    }

    /// Like [`Self::start`], in a folder that was in use before.
    ///
    /// # Panics
    ///
    /// If it does not start.
    #[must_use]
    pub fn start_in(folder: TempDir, prepare: impl FnOnce(&mut Map, &TempDir)) -> Self {
        Self::launch(&cpp_program("transmission-daemon"), &[], folder, prepare)
    }

    /// Runs any daemon, with additional arguments.
    ///
    /// # Panics
    ///
    /// If it does not start.
    #[must_use]
    pub fn launch(
        program: &Path,
        args: &[&str],
        folder: TempDir,
        prepare: impl FnOnce(&mut Map, &TempDir),
    ) -> Self {
        let (peer_port, rpc_port) = (free_port(), free_port());
        let config = folder.path().join("config");
        fs::create_dir_all(config.join(RESUME_FOLDER)).expect("a folder");
        fs::create_dir_all(folder.path().join("downloads")).expect("a folder");
        let mut map = settings(peer_port, rpc_port);
        prepare(&mut map, &folder);
        if let Some(Variant::Map(old)) =
            fs::read(config.join("settings.json")).ok().and_then(|text| json::parse(&text).ok())
        {
            map.merge(old);
        }
        fs::write(config.join("settings.json"), json::to_pretty(&map.into())).expect("settings");
        let child = Command::new(program)
            .args(["--foreground", "--log-level=trace", "--config-dir"])
            .arg(&config)
            .arg("--logfile")
            .arg(folder.path().join("log"))
            .arg("--download-dir")
            .arg(folder.path().join("downloads"))
            .args(args)
            // The real settings of the user must stay out of reach.
            .env("HOME", folder.path())
            .env_remove("TRANSMISSION_HOME")
            .env("TRANSMISSION_WEB_HOME", root().join("transmission/web/public_html"))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("the daemon");
        let daemon = Self { child, folder: Some(folder), peer_port, rpc_port };
        let start = Instant::now();
        while TcpStream::connect((Ipv4Addr::LOCALHOST, rpc_port)).is_err() {
            assert!(start.elapsed() < START_TIMEOUT, "no RPC server\n{}", daemon.log());
            std::thread::sleep(Duration::from_millis(50));
        }
        daemon
    }

    /// The folder with everything that belongs to this daemon.
    ///
    /// # Panics
    ///
    /// If the daemon was stopped.
    #[must_use]
    pub fn folder(&self) -> &Path {
        self.folder.as_ref().expect("not stopped").path()
    }

    #[must_use]
    pub fn downloads(&self) -> PathBuf {
        self.folder().join("downloads")
    }

    #[must_use]
    pub fn process_id(&self) -> u32 {
        self.child.id()
    }

    /// Waits for the daemon to end, after something else has told it to. Returns its exit code.
    ///
    /// # Panics
    ///
    /// If it does not end.
    pub fn wait(&mut self) -> Option<i32> {
        let start = Instant::now();
        loop {
            if let Ok(Some(status)) = self.child.try_wait() {
                return status.code();
            }
            assert!(start.elapsed() < START_TIMEOUT, "it goes on\n{}", self.log());
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Lets the daemon save everything and end. Returns its folder.
    ///
    /// # Panics
    ///
    /// If it does not end.
    #[must_use]
    pub fn stop(mut self) -> TempDir {
        let _ = self.rpc("session-close", Map::new());
        self.wait();
        self.folder.take().expect("not stopped")
    }

    /// The end of the log, for error messages.
    #[must_use]
    pub fn log(&self) -> String {
        let log = fs::read(self.folder().join("log")).unwrap_or_default();
        let log = String::from_utf8_lossy(&log);
        let lines: Vec<_> = log.lines().collect();
        lines[lines.len().saturating_sub(100)..].join("\n")
    }

    fn post(&self, body: &[u8], session: &str) -> (u16, String, Vec<u8>) {
        let mut stream =
            TcpStream::connect((Ipv4Addr::LOCALHOST, self.rpc_port)).expect("the RPC server");
        let head = format!(
            "POST /transmission/rpc HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\
             X-Transmission-Session-Id: {session}\r\nContent-Length: {}\r\n\r\n",
            body.len()
        );
        stream.write_all(head.as_bytes()).expect("sent");
        stream.write_all(body).expect("sent");
        let mut answer = Vec::new();
        stream.read_to_end(&mut answer).expect("an answer");
        let end = answer.windows(4).position(|bytes| bytes == b"\r\n\r\n").expect("a header");
        let head = String::from_utf8_lossy(&answer[..end]).into_owned();
        let status = head.split(' ').nth(1).and_then(|status| status.parse().ok());
        (status.expect("a status"), head, answer[end + 4..].to_vec())
    }

    /// Calls a method and returns its arguments.
    ///
    /// # Panics
    ///
    /// If it fails.
    #[must_use]
    pub fn rpc(&self, method: &str, arguments: Map) -> Map {
        let mut request = Map::new();
        request.insert("method", method);
        request.insert("arguments", arguments);
        let request = json::to_compact(&request.into());
        let (_, head, _) = self.post(&request, "");
        let session = head
            .lines()
            .filter_map(|line| line.split_once(": "))
            .find(|(name, _)| name.eq_ignore_ascii_case("X-Transmission-Session-Id"))
            .map(|(_, value)| value.to_owned())
            .expect("a session");
        let (status, _, body) = self.post(&request, &session);
        assert_eq!(status, 200);
        let answer = json::parse(&body).expect("JSON");
        let answer = answer.as_map().expect("a map");
        assert_eq!(answer.get("result").and_then(Variant::as_str), Some("success"), "{method}");
        answer.map("arguments").cloned().unwrap_or_default()
    }
}

/// The folder for saved states within the configuration folder.
pub const RESUME_FOLDER: &str = if cfg!(target_os = "linux") { "resume" } else { "Resume" };

/// Makes a program connect to a local port for a torrent, by adding a peer to the saved state.
/// Addresses of this computer are only accepted from there.
///
/// # Panics
///
/// If the file cannot be written.
pub fn write_resume_file(config_dir: &Path, info_hash: &str, port: u16) {
    let mut address = Ipv4Addr::LOCALHOST.octets().to_vec();
    address.extend(port.to_be_bytes());
    let mut peer = Map::new();
    peer.insert("flags", 0);
    peer.insert("socket_address", &address[..]);
    let mut resume = Map::new();
    resume.insert("peers2", Variant::List(vec![peer.into()]));
    let folder = config_dir.join(RESUME_FOLDER);
    fs::create_dir_all(&folder).expect("a folder");
    let contents = benc::to_bytes(&resume.into());
    fs::write(folder.join(format!("{info_hash}.resume")), contents).expect("written");
}

impl Drop for Daemon {
    fn drop(&mut self) {
        // It may have ended already.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
