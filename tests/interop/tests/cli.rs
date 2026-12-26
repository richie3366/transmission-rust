//! Downloads with `transmission-cli`. The C++ version must pass the same tests.
#![cfg(unix)]

use std::fs;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use tempfile::TempDir;
use tr_interop::daemon::{Daemon, free_port, write_resume_file};
use tr_interop::{build_programs, cpp_program};
use tr_variant::Map;

const TIMEOUT: Duration = Duration::from_secs(30);
const SIZE: usize = 2_000_000;

fn write_settings(folder: &Path) {
    let settings = format!(
        r#"{{"dht-enabled": false, "lpd-enabled": false, "port-forwarding-enabled": false,
        "ip-endpoints-ipv4": [], "ip-endpoints-ipv6": [], "bind-address-ipv4": "127.0.0.1",
        "bind-address-ipv6": "::1", "peer-port": {}}}"#,
        free_port()
    );
    fs::write(folder.join("settings.json"), settings).expect("written");
}

fn start(program: &Path, folder: &TempDir, arguments: &[&str]) -> Child {
    write_settings(folder.path());
    Command::new(program)
        .args(["-g", ".", "-w"])
        .arg(folder.path())
        .args(arguments)
        .current_dir(folder.path())
        .env("HOME", folder.path())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("started")
}

fn downloads_a_torrent(program: &Path) {
    let source = tempfile::tempdir().expect("a temporary folder");
    let contents: Vec<u8> = (0..SIZE).map(|i| (i * 7 % 251) as u8).collect();
    fs::write(source.path().join("sample"), &contents).expect("written");
    let status = Command::new(build_programs()("transmission-create"))
        .args(["-o", "sample.torrent", "sample"])
        .current_dir(source.path())
        .stdout(Stdio::null())
        .status();
    assert!(status.expect("run program").success());
    let torrent = source.path().join("sample.torrent");
    let torrent = torrent.to_str().expect("UTF-8");

    let daemon = Daemon::start(|_, folder| {
        fs::write(folder.path().join("downloads/sample"), &contents).expect("written");
    });
    let mut arguments = Map::new();
    arguments.insert("filename", torrent);
    let answer = daemon.rpc("torrent-add", arguments);
    let info_hash = answer.map("torrent-added").and_then(|added| added.str("hashString"));

    let folder = tempfile::tempdir().expect("a temporary folder");
    write_resume_file(folder.path(), info_hash.expect("a hash"), daemon.peer_port);
    let mut child = start(program, &folder, &["-u", "500", torrent]);
    // The C++ version holds its output back, so only the file tells how far it is.
    let start = Instant::now();
    while fs::read(folder.path().join("sample")).map_or(true, |found| found != contents) {
        if start.elapsed() > TIMEOUT {
            let _ = child.kill();
            panic!("timed out: {:?}\n{}", child.wait_with_output(), daemon.log());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    // This is enough to show the next state.
    std::thread::sleep(Duration::from_secs(1));
    let signal = Command::new("kill").args(["-INT", &child.id().to_string()]).status();
    assert!(signal.expect("run kill").success());
    let output = child.wait_with_output().expect("ended");
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{text}");
    for expected in ["\rProgress: ", "\rSeeding, uploading to ", "\nStopping torrent...\n"] {
        assert!(text.contains(expected), "{text}");
    }
}

/// Neither is a torrent.
fn reports_failures(program: &Path) {
    for (torrent, expected) in [
        ("nonsense", "ERROR: Unrecognized torrent \"nonsense\"."),
        ("http://127.0.0.1:1/x.torrent", "Failed opening torrent file `http://127.0.0.1:1/x.torr"),
    ] {
        let folder = tempfile::tempdir().expect("a temporary folder");
        let output = start(program, &folder, &[torrent]).wait_with_output().expect("ended");
        assert_eq!(output.status.code(), Some(1));
        let text = String::from_utf8_lossy(&output.stderr);
        assert!(text.contains(expected), "{text}");
    }
}

#[test]
#[ignore = "needs the C++ build"]
fn this_port_downloads_a_torrent() {
    downloads_a_torrent(&build_programs()("transmission-cli"));
}

#[test]
#[ignore = "needs the C++ build"]
fn cpp_downloads_a_torrent() {
    downloads_a_torrent(&cpp_program("transmission-cli"));
}

#[test]
fn this_port_reports_failures() {
    reports_failures(&build_programs()("transmission-cli"));
}

#[test]
#[ignore = "needs the C++ build"]
fn cpp_reports_failures() {
    reports_failures(&cpp_program("transmission-cli"));
}
