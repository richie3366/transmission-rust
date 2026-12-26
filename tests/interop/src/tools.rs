//! Scenarios for the command-line tools.

use std::collections::BTreeMap;
use std::fmt::Write;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use tr_crypto::encoding::to_hex;
use tr_crypto::hash::sha1;
use tr_variant::{Variant, benc, json};

use crate::root;
use crate::server::Kind::{Current, Locked, Old};
use crate::server::{self, Server};

/// One run of a program in a folder of its own.
#[derive(Clone, Copy, Debug)]
pub struct Case {
    pub name: &'static str,
    pub program: &'static str,
    pub args: &'static [&'static str],
    /// Test torrents to put in the folder.
    pub assets: &'static [&'static str],
    /// `LC_ALL`. Only macOS is sure to have every locale.
    pub locale: Option<&'static str>,
    /// Starts this server, and puts its address where the arguments say `SERVER`.
    pub server: Option<server::Kind>,
    /// Needs a file with a name that Windows does not allow.
    pub is_unix_only: bool,
}

const fn case(
    name: &'static str,
    program: &'static str,
    args: &'static [&'static str],
    assets: &'static [&'static str],
) -> Case {
    Case { name, program, args, assets, locale: None, server: None, is_unix_only: false }
}

const fn show(name: &'static str, args: &'static [&'static str], asset: &'static [&str]) -> Case {
    case(name, "transmission-show", args, asset)
}

const fn create(name: &'static str, args: &'static [&'static str]) -> Case {
    case(name, "transmission-create", args, &[])
}

const fn edit(name: &'static str, args: &'static [&'static str], asset: &'static [&str]) -> Case {
    case(name, "transmission-edit", args, asset)
}

const fn daemon(name: &'static str, args: &'static [&'static str]) -> Case {
    case(name, "transmission-daemon", args, &["daemon/settings.json"])
}

const fn cli(name: &'static str, args: &'static [&'static str]) -> Case {
    case(name, "transmission-cli", args, &[])
}

const fn remote(name: &'static str, args: &'static [&'static str]) -> Case {
    case(name, "transmission-remote", args, &[])
}

const fn with_server(
    name: &'static str,
    args: &'static [&'static str],
    kind: server::Kind,
) -> Case {
    Case { server: Some(kind), ..remote(name, args) }
}

const ALICE: &[&str] = &["alice_in_wonderland_librivox_archive.torrent"];
const HYBRID: &[&str] = &["show/bittorrent-v2-hybrid-test.torrent"];
const UBUNTU: &[&str] = &["ubuntu-20.04.4-desktop-amd64.iso.torrent"];
const UNORDERED: &[&str] = &["unordered-info-dict.torrent"];
const PERFECT: &[&str] = &["perfect-pieces.torrent"];
const A: &str = "http://a.example/announce";
const B: &str = "http://b.example/announce";

pub const CASES: &[Case] = &[
    show("show-help", &["--help"], &[]),
    show("show-version", &["-V"], &[]),
    show("show-no-file", &[], &[]),
    show("show-missing", &["missing.torrent"], &[]),
    show("show-invalid", &["dup-pieces-key.torrent"], &["dup-pieces-key.torrent"]),
    show("show-alice", &["alice_in_wonderland_librivox_archive.torrent"], ALICE),
    show("show-unsorted", &["-f", "-u", "alice_in_wonderland_librivox_archive.torrent"], ALICE),
    show("show-bytes", &["-f", "-b", "alice_in_wonderland_librivox_archive.torrent"], ALICE),
    show("show-header", &["-d", "ubuntu-20.04.4-desktop-amd64.iso.torrent"], UBUNTU),
    show("show-info", &["-i", "ubuntu-20.04.4-desktop-amd64.iso.torrent"], UBUNTU),
    show("show-trackers", &["-t", "ubuntu-20.04.4-desktop-amd64.iso.torrent"], UBUNTU),
    show("show-without", &["-D", "-I", "-T", "ubuntu-20.04.4-desktop-amd64.iso.torrent"], UBUNTU),
    show("show-nothing", &["-DITF", "ubuntu-20.04.4-desktop-amd64.iso.torrent"], UBUNTU),
    show("show-no-files", &["--no-files", "bittorrent-v2-hybrid-test.torrent"], HYBRID),
    show("show-magnet", &["-m", "ubuntu-20.04.4-desktop-amd64.iso.torrent"], UBUNTU),
    show("show-webseeds", &["webseed-getright-list.torrent"], &["webseed-getright-list.torrent"]),
    show(
        "show-legacy-magnet",
        &["gimp-2.10.32-1-arm64.dmg.torrent"],
        &["gimp-2.10.32-1-arm64.dmg.torrent"],
    ),
    Case {
        locale: Some("fr_FR.UTF-8"),
        ..show("show-french", &["-i", "ubuntu-20.04.4-desktop-amd64.iso.torrent"], UBUNTU)
    },
    create("create-help", &["-h"]),
    create("create-version", &["--version"]),
    create("create-no-file", &[]),
    create("create-missing-argument", &["-o"]),
    create("create-missing-file", &["missing"]),
    create("create-file", &["file.bin"]),
    create("create-folder", &["folder", "-o", "out.torrent"]),
    create(
        "create-everything",
        &[
            "-p",
            "-r",
            "SRC",
            "-c",
            "a comment",
            "-t",
            A,
            "-t",
            B,
            "-w",
            "http://w.example/",
            "-s",
            "32",
            "-o",
            "out.torrent",
            "folder",
        ],
    ),
    create("create-anonymous", &["--anonymize", "-o=out.torrent", "-t", A, "file.bin"]),
    create("create-megabyte-pieces", &["-s1M", "-o", "out.torrent", "file.bin"]),
    create("create-bad-piece-size", &["-s", "5", "file.bin"]),
    create("create-odd-piece-size", &["-s", "nonsense", "-o", "out.torrent", "file.bin"]),
    create("create-private-without-tracker", &["-p", "file.bin"]),
    create("create-bad-tracker", &["-t", "nonsense", "-o", "out.torrent", "file.bin"]),
    Case { is_unix_only: true, ..create("create-unportable-name", &["-o", "out.torrent", "odd"]) },
    create("create-empty", &["-o", "out.torrent", "empty.bin"]),
    create("create-bad-outfile", &["-o", "missing/out.torrent", "file.bin"]),
    Case {
        locale: Some("en_US.UTF-8"),
        ..create("create-many-pieces", &["-s", "16", "-o", "out.torrent", "large.bin"])
    },
    edit("edit-help", &["--help"], &[]),
    edit("edit-version", &["-V"], &[]),
    edit("edit-no-file", &["-a", A], &[]),
    edit("edit-no-action", &["perfect-pieces.torrent"], PERFECT),
    edit("edit-missing", &["-a", A, "missing.torrent"], &[]),
    edit("edit-add-first", &["-a", A, "perfect-pieces.torrent"], PERFECT),
    edit("edit-add", &["-a", A, "ubuntu-20.04.4-desktop-amd64.iso.torrent"], UBUNTU),
    edit("edit-add-to-one", &["-a", B, "alice_in_wonderland_librivox_archive.torrent"], ALICE),
    edit(
        "edit-add-again",
        &["-a", "https://torrent.ubuntu.com/announce", "ubuntu-20.04.4-desktop-amd64.iso.torrent"],
        UBUNTU,
    ),
    edit(
        "edit-delete",
        &["-d", "https://torrent.ubuntu.com/announce", "ubuntu-20.04.4-desktop-amd64.iso.torrent"],
        UBUNTU,
    ),
    edit("edit-delete-unknown", &["-d", A, "ubuntu-20.04.4-desktop-amd64.iso.torrent"], UBUNTU),
    edit(
        "edit-replace",
        &["-r", "ubuntu.com", "example.org", "ubuntu-20.04.4-desktop-amd64.iso.torrent"],
        UBUNTU,
    ),
    edit("edit-replace-one-value", &["-r", "x"], &[]),
    edit("edit-source", &["-s", "SRC", "perfect-pieces.torrent"], PERFECT),
    edit(
        "edit-two-files",
        &["-a", A, "perfect-pieces.torrent", "unordered-info-dict.torrent"],
        &["perfect-pieces.torrent", "unordered-info-dict.torrent"],
    ),
    edit("edit-unordered", &["-a", A, "unordered-info-dict.torrent"], UNORDERED),
    edit(
        "edit-delete-and-add-same",
        &[
            "-d",
            "https://torrent.ubuntu.com/announce",
            "-a",
            "https://ipv6.torrent.ubuntu.com/announce",
            "ubuntu-20.04.4-desktop-amd64.iso.torrent",
        ],
        UBUNTU,
    ),
    daemon("daemon-help", &["-h"]),
    daemon("daemon-version", &["-V"]),
    daemon("daemon-unexpected", &["nonsense"]),
    daemon("daemon-missing-argument", &["-g"]),
    daemon("daemon-defaults", &["-g", "missing", "-d"]),
    daemon("daemon-saved-settings", &["-g", ".", "--dump-settings"]),
    daemon(
        "daemon-switches-on",
        &[
            "-g",
            ".",
            "-d",
            "-b",
            "-c",
            "w",
            "--incomplete-dir",
            "i",
            "--default-trackers",
            A,
            "-t",
            "-u",
            "me",
            "-v",
            "secret",
            "-w",
            "d",
            "--paused",
            "-o",
            "-y",
            "-m",
            "-er",
            "-gsr",
            "1.25",
            "-seq",
            "-x",
            "p",
            "--utp",
        ],
    ),
    daemon(
        "daemon-switches-off",
        &[
            "-g",
            ".",
            "-d",
            "-B",
            "-C",
            "--no-incomplete-dir",
            "-T",
            "-O",
            "-Y",
            "-M",
            "-et",
            "-GSR",
            "-SEQ",
            "--no-utp",
        ],
    ),
    daemon(
        "daemon-values",
        &[
            "-g",
            ".",
            "-d",
            "-a",
            "10.*",
            "-p",
            "99",
            "-P",
            "88",
            "-L",
            "7",
            "-l",
            "6",
            "-i",
            "127.0.0.1",
            "-I",
            "::1",
            "-r",
            "unix:/s",
            "--log-level",
            "trace",
            "--preferred-transports",
            "tcp,utp",
            "-ep",
        ],
    ),
    daemon(
        "daemon-invalid-values",
        &[
            "-g",
            ".",
            "-d",
            "-p",
            "x",
            "-P",
            "99999",
            "-L",
            "-1",
            "-l",
            "9x",
            "-gsr",
            "x",
            "--log-level",
            "loud",
            "--preferred-transports",
            "",
        ],
    ),
    daemon("daemon-old-log-levels", &["-g", ".", "-d", "--log-debug", "--log-info", "--log-error"]),
    daemon("daemon-bad-log-file", &["-g", ".", "-d", "-e", "missing/log"]),
    cli("cli-help", &["-h"]),
    cli("cli-version", &["-V", "x"]),
    cli("cli-no-arguments", &[]),
    cli("cli-no-torrent", &["-g", ".", "-v"]),
    cli("cli-missing-argument", &["x", "-g"]),
    remote("remote-help", &["-h"]),
    remote("remote-version", &["-l", "-V"]),
    remote("remote-no-arguments", &[]),
    remote("remote-refused", &["127.0.0.1:1", "-l"]),
    remote("remote-missing-argument", &["127.0.0.1:1", "-ids", "-t"]),
    remote("remote-word", &["127.0.0.1:1", "word"]),
    remote("remote-not-a-number", &["127.0.0.1:1", "-asd", "x"]),
    with_server("remote-list", &["SERVER", "-l"], Current),
    with_server("remote-list-old", &["SERVER", "-l"], Old),
    with_server("remote-info", &["SERVER", "-t", "all", "-i"], Current),
    with_server("remote-info-old", &["SERVER", "-tall", "-i"], Old),
    with_server("remote-info-without-torrent", &["SERVER", "-i"], Current),
    with_server("remote-files", &["SERVER", "-t", "1", "-f"], Current),
    with_server("remote-peers", &["SERVER", "-t", "1,2", "-pi"], Current),
    with_server("remote-pieces", &["SERVER", "-t", "1-2", "-ic"], Current),
    with_server("remote-trackers", &["SERVER", "-t", "active", "-it"], Current),
    with_server("remote-session", &["SERVER", "-si"], Current),
    with_server("remote-session-old", &["SERVER", "-si"], Old),
    with_server("remote-stats", &["SERVER", "-st"], Current),
    with_server("remote-groups", &["SERVER", "-lg"], Current),
    with_server("remote-port-test", &["SERVER", "-pt"], Current),
    with_server("remote-blocklist", &["SERVER", "--blocklist-update"], Current),
    with_server("remote-json", &["SERVER", "-j", "-st", "--exit"], Current),
    with_server("remote-exit", &["SERVER", "--exit"], Current),
    with_server("remote-exit-old", &["SERVER", "--exit"], Old),
    with_server("remote-filter", &["SERVER", "-F", "l:linux", "-ids", "-S"], Current),
    with_server("remote-filter-negated", &["SERVER", "-F", "~l:linux", "-ids", "-v"], Current),
    with_server("remote-filter-nothing", &["SERVER", "-F", "n:nonsense", "-ids", "-s"], Current),
    with_server("remote-filter-ratio", &["SERVER", "-F", "r:0.4", "-ids"], Old),
    with_server("remote-filter-partial", &["SERVER", "-Fw", "-ids", "-F", "u", "-ids"], Current),
    with_server(
        "remote-session-on",
        &[
            "SERVER",
            "-as",
            "-asd",
            "10",
            "-asu",
            "20",
            "-asc",
            "--alt-speed-time-begin",
            "0930",
            "--alt-speed-time-end",
            "1700",
            "--alt-speed-days",
            "1-3,7",
            "-c",
            "/i",
            "-e",
            "9",
            "-er",
            "-m",
            "-o",
            "-p",
            "99",
            "-P",
            "-x",
            "-y",
            "--torrent-done-script",
            "/s",
            "--torrent-done-seeding-script",
            "/t",
            "-gsr",
            "1.5",
            "-gisl",
            "7",
            "--utp",
            "--start-paused",
            "--trash-torrent",
            "-w",
            "/d",
            "-d",
            "5",
            "-u",
            "6",
            "-pr",
            "8",
            "-seq",
            "2",
        ],
        Current,
    ),
    with_server(
        "remote-session-off",
        &[
            "SERVER",
            "-AS",
            "-ASC",
            "-C",
            "-et",
            "-M",
            "-O",
            "-X",
            "-Y",
            "--no-torrent-done-script",
            "--no-torrent-done-seeding-script",
            "-GSR",
            "-GISL",
            "--no-utp",
            "--no-start-paused",
            "--no-trash-torrent",
            "-D",
            "-U",
            "-SEQ",
            "--preferred-transports",
            "tcp,utp",
            "-ep",
        ],
        Old,
    ),
    with_server(
        "remote-torrent-on",
        &[
            "SERVER",
            "-t",
            "1,3-4",
            "-d",
            "5",
            "-u",
            "6",
            "-pr",
            "8",
            "-sr",
            "1.5",
            "-isl",
            "7",
            "-hl",
            "-g",
            "0-2",
            "-G",
            "all",
            "-L",
            "a,b",
            "-L",
            "c",
            "-bwg",
            "slow",
            "-ph",
            "1",
            "-pn",
            "2",
            "-pl",
            "3",
            "-Bh",
            "-td",
            "http://a.example/",
            "-td",
            "http://b.example/",
            "-tr",
            "4",
            "-seq",
        ],
        Current,
    ),
    with_server(
        "remote-torrent-off",
        &[
            "SERVER",
            "-t",
            "0123456789abcdef0123456789abcdef01234567",
            "-D",
            "-U",
            "-srd",
            "-isld",
            "-HL",
            "-nwg",
            "-Bn",
            "-SEQ",
            "-t",
            "2",
            "-SR",
            "-ISL",
            "-Bl",
            "-v",
            "--reannounce",
        ],
        Old,
    ),
    with_server(
        "remote-add-address",
        &[
            "SERVER",
            "-d",
            "9",
            "-a",
            "http://a.example/x.torrent",
            "-w",
            "/d",
            "-L",
            "a",
            "-g",
            "1",
            "-Bh",
            "-S",
            "-seq",
            "3",
            "-sr",
            "2",
        ],
        Current,
    ),
    Case {
        assets: &["perfect-pieces.torrent"],
        ..with_server("remote-add-file", &["SERVER", "-a", "perfect-pieces.torrent"], Current)
    },
    with_server("remote-add-two", &["SERVER", "-a", "one", "two", "-s", "-hl"], Current),
    with_server("remote-add-twice", &["SERVER", "-a", "one", "-a", "two", "-t", "5", "-s"], Old),
    with_server("remote-actions", &["SERVER", "-t", "1", "-s", "-S", "-v", "-rad", "-r"], Current),
    with_server(
        "remote-locations",
        &["SERVER", "-t", "1", "--move", "/a", "--find", "/b", "-a", "x", "--find", "/c"],
        Current,
    ),
    with_server("remote-error", &["SERVER", "-t1", "--path", "a", "--rename", "b"], Current),
    with_server("remote-error-old", &["SERVER", "-t1", "--path", "a", "--rename", "b"], Old),
    with_server("remote-login", &["SERVER", "-n", "me:secret", "-pt"], Locked),
    with_server("remote-login-without-password", &["SERVER", "-n", "me", "-pt"], Locked),
    with_server("remote-login-in-address", &["http://a:b@SERVER/transmission", "-pt"], Locked),
    with_server(
        "remote-login-twice",
        &["http://a:b@SERVER/transmission", "-n", "me:secret", "-pt"],
        Locked,
    ),
    Case {
        assets: &["remote/netrc"],
        ..with_server("remote-login-from-file", &["SERVER", "-N", "netrc", "-pt"], Locked)
    },
    with_server("remote-login-missing", &["SERVER", "-pt"], Locked),
    with_server("remote-address-with-slash", &["http://SERVER/transmission/", "-pt"], Current),
    with_server(
        "remote-invalid-values",
        &[
            "SERVER", "-e", "x", "-pr", "x", "-gsr", "x", "-gisl", "x", "-t", "1", "-sr", "x",
            "-isl", "x", "-tr", "x", "-pr", "x",
        ],
        Current,
    ),
    with_server(
        "remote-invalid-times",
        &[
            "SERVER",
            "--alt-speed-time-begin",
            "9",
            "--alt-speed-time-end",
            "2460",
            "--alt-speed-days",
            "8",
            "-t",
            "1",
            "-g",
            "",
        ],
        Current,
    ),
];

/// Creates the files that every scenario can use.
fn prepare(folder: &Path, case: &Case) {
    let write = |path: &str, contents: &[u8]| {
        let path = folder.join(path);
        fs::create_dir_all(path.parent().expect("a parent")).expect("create folder");
        fs::write(path, contents).expect("write file");
    };
    for asset in case.assets {
        let contents = fs::read(root().join("tests/assets").join(asset)).expect("read asset");
        write(asset.rsplit('/').next().unwrap_or(asset), &contents);
    }
    if case.program == "transmission-create" {
        let pattern: Vec<u8> = (0..100_000_u32).map(|i| (i % 251) as u8).collect();
        write("file.bin", &pattern);
        write("empty.bin", b"");
        write("folder/B.txt", b"second");
        write("folder/a.txt", b"first");
        write("folder/sub/c.bin", &pattern[..70_000]);
        write("folder/.hidden", b"hidden");
        if case.is_unix_only {
            write("odd/COM1.txt", b"odd");
        }
        if case.name == "create-many-pieces" {
            write("large.bin", &vec![0; 20_000_000]);
        }
    }
}

fn snapshot(folder: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut files = BTreeMap::new();
    let mut folders = vec![folder.to_owned()];
    while let Some(next) = folders.pop() {
        for entry in fs::read_dir(next).expect("read folder") {
            let path = entry.expect("folder entry").path();
            if path.is_dir() {
                folders.push(path);
            } else {
                let contents = fs::read(&path).expect("read file");
                files.insert(path.strip_prefix(folder).expect("inside").to_owned(), contents);
            }
        }
    }
    files
}

/// Describes a torrent file, without what changes from run to run.
fn describe_torrent(contents: &[u8]) -> String {
    fn hide_binary(value: &mut Variant) {
        match value {
            Variant::Bytes(bytes) if std::str::from_utf8(bytes).is_err() || bytes.len() > 500 => {
                *value = format!("sha1:{}", to_hex(&sha1(&[bytes]))).into();
            }
            Variant::List(list) => list.iter_mut().for_each(hide_binary),
            Variant::Map(map) => {
                let entries = std::mem::take(map).into_iter().map(|(key, mut value)| {
                    hide_binary(&mut value);
                    (key, value)
                });
                *map = entries.collect();
            }
            _ => {}
        }
    }

    let Ok(mut torrent) = benc::parse(contents) else { return "not a torrent".to_owned() };
    if let Some(map) = torrent.as_map_mut() {
        for key in ["created by", "creation date"] {
            // Only new torrents have our own name in them.
            let is_ours = map.str("created by").is_none_or(|by| by.contains("4.2.0-dev"));
            if is_ours && map.contains(key) && key == "creation date" {
                map.insert(key, "hidden");
            }
        }
        if map.str("created by").is_some_and(|by| by.contains("4.2.0-dev")) {
            map.insert("created by", "Transmission/4.2.0-dev (hidden)");
            map.insert("creation date", "hidden");
        }
    }
    hide_binary(&mut torrent);
    String::from_utf8_lossy(&json::to_pretty(&torrent)).into_owned()
}

/// Replaces what looks different on Windows: paths, and the texts of errors.
fn normalize_windows(text: &str, folder: &str) -> String {
    let mut text = text.to_owned();
    let mut replace = |path: &str, name: &str| {
        // JSON doubles each backslash.
        for (separator, path) in [("\\\\", path.replace('\\', "\\\\")), ("\\", path.to_owned())] {
            text =
                text.replace(&(path.clone() + separator), &format!("{name}/")).replace(&path, name);
        }
    };
    // The long form of a path starts like this, but programs show the short one.
    replace(folder.trim_start_matches(r"\\?\"), "$DIR");
    // The system says where downloads go, not `HOME`.
    if let Ok(home) = std::env::var("USERPROFILE") {
        replace(&home, "$DIR");
    }
    // Windows tells missing files and missing folders apart.
    for code in [2, 3] {
        let error = std::io::Error::from_raw_os_error(code).to_string();
        let error = error.split(" (os error").next().unwrap_or(&error);
        const MISSING: &str = "No such file or directory";
        text = text.replace(&format!("{error} ({code})"), &format!("{MISSING} (2)"));
        text = text.replace(error, MISSING);
    }
    text
}

/// Removes paths, revisions, log lines and progress, which change from run to run.
fn normalize(text: &[u8], folder: &Path) -> String {
    let (text, folder) = (String::from_utf8_lossy(text), folder.to_str().expect("UTF-8 path"));
    let text =
        if cfg!(windows) { normalize_windows(&text, folder) } else { text.replace(folder, "$DIR") };
    let mut out = String::new();
    for line in text.split_inclusive('\n') {
        let is_log = line.starts_with("[20") && line.contains("]");
        if is_log {
            continue;
        }
        let line = line.rsplit('\r').next().unwrap_or(line);
        let line =
            line.strip_prefix("Piece ").and_then(|l| l.split_once("...")).map_or(line, |p| p.1);
        // The exact number of seconds since something happened is a matter of luck.
        let is_relative = line.contains(" ago") || line.contains("Asking for ");
        if let Some((text, _)) = line.split_once(" (").filter(|_| is_relative) {
            let _ = writeln!(out, "{text}");
            continue;
        }
        match line.split_once("4.2.0-dev (") {
            Some((before, after)) => {
                let after = after.split_once(')').map_or("", |(_, after)| after);
                let _ = write!(out, "{before}4.2.0-dev (hidden){after}");
            }
            None => out += line,
        }
    }
    out
}

/// Runs a scenario with the programs in `programs` and describes what happened.
#[must_use]
pub fn run(case: &Case, programs: &dyn Fn(&str) -> PathBuf) -> String {
    let temporary = tempfile::tempdir().expect("temporary folder");
    let folder = temporary.path().canonicalize().expect("temporary folder");
    prepare(&folder, case);
    let before = snapshot(&folder);

    let server = case.server.map(Server::start);
    let address = server.as_ref().map(|server| format!("127.0.0.1:{}", server.port));
    let address = address.as_deref().unwrap_or("SERVER");

    let output = Command::new(programs(case.program))
        .args(case.args.iter().map(|arg| arg.replace("SERVER", address)))
        .current_dir(&folder)
        .env("TZ", "UTC")
        .env("HOME", &folder)
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("TRANSMISSION_HOME")
        .env_remove("http_proxy")
        .env("LC_ALL", case.locale.unwrap_or("C"))
        .output()
        .expect("run program");

    let mut out = format!("$ {} {}\n", case.program, case.args.join(" "));
    let _ = writeln!(out, "exit code: {}", output.status.code().unwrap_or(-1));
    for (name, text) in [("stdout", &output.stdout), ("stderr", &output.stderr)] {
        let text = normalize(text, &folder).replace(address, "SERVER");
        if !text.is_empty() {
            let _ = writeln!(out, "--- {name}\n{text}");
        }
    }
    if let Some(server) = server {
        let _ = writeln!(out, "--- requests\n{}", server.log());
    }
    for (path, contents) in snapshot(&folder) {
        if before.get(&path) != Some(&contents) {
            let _ = writeln!(out, "--- file {}\n{}", path.display(), describe_torrent(&contents));
        }
    }
    out
}

#[must_use]
pub fn recording_path(name: &str) -> PathBuf {
    root().join("tests/interop/recordings/tools").join(format!("{name}.txt"))
}
