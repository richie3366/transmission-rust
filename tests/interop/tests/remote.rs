//! Controls each daemon with each version of `transmission-remote`.

use std::fmt::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

use tr_interop::daemon::Daemon;
use tr_interop::{build_programs, cpp_program, root};

/// What a user may type, one after the other. `FILE` is a torrent file.
const COMMANDS: &[&[&str]] = &[
    &["-l"],
    &["-a", "FILE", "-S", "-L", "one,two", "-Bh"],
    &["-a", "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=linked", "-S"],
    &["-a", "FILE", "-S"],
    &["-l"],
    &["-t", "1", "-i"],
    &["-t", "2", "-i"],
    &["-t", "all", "-if", "-ip", "-ic"],
    &["-t", "1", "-td", "http://127.0.0.1:1/announce", "-it"],
    &["-t", "1", "-G", "0", "-d", "50", "-sr", "1.5", "-isl", "9", "-bwg", "slow", "-seq"],
    &["-t", "1", "-i", "-f"],
    &["-lg"],
    &["-t", "1", "-g", "0", "-D", "-srd", "-ISL", "-nwg", "-SEQ", "-HL", "-pr", "7"],
    &["-t", "1", "-i"],
    &["-F", "l:one", "-ids", "-F", "~n:link", "-ids", "-F", "w", "-ids", "-l"],
    &["-t", "1", "--move", "FOLDER/moved"],
    &["-t", "1", "--path", "nonsense", "--rename", "x"],
    &["-t", "9", "-i", "-l", "-f"],
    &["-as", "-asd", "11", "-asc", "--alt-speed-days", "1-5", "-gsr", "3", "-d", "7", "-w", "/x"],
    &["-si"],
    &["-AS", "-ASC", "-GSR", "-D", "-et", "--no-utp"],
    &["-si"],
    &["-st"],
    &["-t", "1", "-v"],
    &["-t", "2", "-r"],
    &["-l"],
    &["-t", "1", "-s", "-S"],
    &["-t", "1", "--remove-and-delete"],
    &["-l"],
    &["-j", "-t", "1", "-f"],
    &["--exit"],
];

/// Removes what depends on the time or place.
fn normalize(text: &str, daemon: &Daemon) -> String {
    const TIMES: [&str; 9] = [
        "  Date added:",
        "  Date finished:",
        "  Date started:",
        "  Latest activity:",
        "  Asking for",
        "  Got a",
        "  Duration:",
        "  Queued to",
        "  Listen port:",
    ];
    let text = text
        .replace(&daemon.rpc_port.to_string(), "PORT")
        .replace(&daemon.folder().display().to_string(), "FOLDER");
    let mut out = String::new();
    for line in text.lines() {
        match TIMES.iter().find(|start| line.starts_with(**start)) {
            // Each version was built from its own source.
            None if line.starts_with("  Daemon version:") => {}
            // A tracker may have been contacted or not.
            Some(start) if start.contains("for") || start.contains("Got") => {}
            Some(start) if start.contains("Queued") => {}
            Some(start) => {
                let _ = writeln!(out, "{start} ...");
            }
            None => {
                let _ = writeln!(out, "{line}");
            }
        }
    }
    out
}

fn control(remote: &Path, daemon: &Path) -> String {
    let folder = tempfile::tempdir().expect("a temporary folder");
    let mut daemon = Daemon::launch(daemon, &[], folder, |_, _| {});
    let file = root().join("tests/assets/perfect-pieces.torrent");
    let mut out = String::new();
    for arguments in COMMANDS {
        let arguments = arguments.iter().map(|text| {
            text.replace("FILE", &file.display().to_string())
                .replace("FOLDER", &daemon.folder().display().to_string())
        });
        let output = Command::new(remote)
            .arg(format!("127.0.0.1:{}", daemon.rpc_port))
            .args(arguments.clone())
            .env("HOME", daemon.folder())
            .env("TZ", "UTC")
            .env("LC_ALL", "C")
            .output()
            .expect("run program");
        let _ = writeln!(out, "$ {}", arguments.collect::<Vec<_>>().join(" "));
        let _ = writeln!(out, "exit code: {:?}", output.status.code());
        out += &String::from_utf8_lossy(&output.stdout);
        out += &String::from_utf8_lossy(&output.stderr);
    }
    let out = normalize(&out, &daemon);
    assert_eq!(daemon.wait(), Some(0));
    out
}

#[test]
#[ignore = "needs the C++ build"]
fn every_remote_controls_every_daemon() {
    let ours = build_programs();
    let programs = |name: &str| -> [PathBuf; 2] { [cpp_program(name), ours(name)] };
    let [cpp_remote, remote] = programs("transmission-remote");
    let [cpp_daemon, daemon] = programs("transmission-daemon");
    let expected = control(&cpp_remote, &cpp_daemon);
    assert!(expected.lines().count() > 200, "{expected}");
    assert_eq!(control(&remote, &cpp_daemon), expected, "our remote, C++ daemon");
    assert_eq!(control(&cpp_remote, &daemon), expected, "C++ remote, our daemon");
    assert_eq!(control(&remote, &daemon), expected, "our remote and daemon");
}

/// The daemon listens on a file, so that only local users can reach it.
#[cfg(unix)]
#[test]
fn unix_sockets_work() {
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    let programs = build_programs();
    let folder = tempfile::tempdir().expect("a temporary folder");
    let run = |name: &str, arguments: &[&str]| {
        let mut command = Command::new(programs(name));
        command.args(arguments).current_dir(folder.path()).env("HOME", folder.path());
        command
    };
    let mut daemon = run("transmission-daemon", &["-f", "-g", ".", "-r", "unix:socket", "-O"])
        .args(["-Y", "-M", "-i", "127.0.0.1", "-I", "::1", "-t", "-u", "me", "-v", "secret"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("started");
    let start = Instant::now();
    while !folder.path().join("socket").exists() {
        assert!(start.elapsed() < Duration::from_secs(20), "no socket");
        std::thread::sleep(Duration::from_millis(20));
    }
    let output = run("transmission-remote", &["--unix-socket", "socket", "-l"]).output();
    let output = output.expect("run program");
    assert!(!output.status.success(), "{output:?}");
    let output = run("transmission-remote", &["--unix-socket", "socket", "-ne", "--exit"])
        .env("TR_AUTH", "me:secret")
        .output()
        .expect("run program");
    assert!(output.status.success(), "{output:?}");
    assert!(daemon.wait().expect("ended").success());
}
