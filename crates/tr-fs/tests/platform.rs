#![allow(clippy::unwrap_used)]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc::channel;
use std::time::Duration;
#[cfg(unix)]
use std::time::Instant;

use tr_fs::platform::Platform;
use tr_fs::subprocess::spawn;
use tr_fs::watch_dir::{Action, Options, WatchDir};

fn platform<'a>(values: &'a [(&'a str, &'a str)]) -> Platform<'a> {
    Platform::new(|key| {
        values.iter().find(|(name, _)| *name == key).map(|(_, value)| (*value).to_owned())
    })
}

#[test]
fn config_dir() {
    let env = [("TRANSMISSION_HOME", "/custom"), ("HOME", "/home/user")];
    assert_eq!(Path::new("/custom"), platform(&env).config_dir("app"));

    let env = [("TRANSMISSION_HOME", ""), ("HOME", "/home/user"), ("XDG_CONFIG_HOME", "/xdg")];
    let actual = platform(&env).config_dir("app");
    if cfg!(target_os = "macos") {
        assert_eq!(Path::new("/home/user/Library/Application Support/app"), actual);
    } else if cfg!(unix) {
        assert_eq!(Path::new("/xdg/app"), actual);
        assert_eq!(Path::new("/home/user/.config/app"), platform(&env[1..2]).config_dir("app"));
    }
}

#[test]
fn download_dir() {
    let env = [("HOME", "/home/user"), ("XDG_CONFIG_HOME", "../../tests/assets")];
    let actual = platform(&env).download_dir();
    assert_eq!(Path::new("/home/user/UserDirsDownloads"), actual);
    if cfg!(unix) {
        assert_eq!(Path::new("/home/user/Downloads"), platform(&env[..1]).download_dir());
    }
}

#[test]
fn web_dir() {
    let env = [("CLUTCH_HOME", "/clutch"), ("TRANSMISSION_WEB_HOME", "/web")];
    assert_eq!(Some("/clutch".into()), platform(&env).web_dir(None));
    assert_eq!(Some("/web".into()), platform(&env[1..]).web_dir(None));

    let folder = tempfile::tempdir().unwrap();
    let install = |path: PathBuf| {
        fs::create_dir_all(&path).unwrap();
        fs::write(path.join("index.html"), "").unwrap();
        path
    };
    if cfg!(unix) {
        let root = folder.path().to_str().unwrap();
        let data_dirs = format!("/missing: {root}/b :{root}/c");
        let data_home = format!("{root}/a");
        let env = [("XDG_DATA_HOME", data_home.as_str()), ("XDG_DATA_DIRS", data_dirs.as_str())];
        for name in ["c", "b", "a"] {
            let path = install(folder.path().join(name).join("transmission/public_html"));
            assert_eq!(Some(path), platform(&env).web_dir(None));
        }
        let path = install(folder.path().join("config/public_html"));
        let config = folder.path().join("config");
        assert_eq!(Some(path), platform(&env).web_dir(Some(&config)));
    }
}

/// Waits for `test` to be true.
#[cfg(unix)]
fn wait_for(test: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !test() {
        assert!(Instant::now() < deadline, "timed out");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(unix)]
#[test]
fn starts_programs() {
    let folder = tempfile::tempdir().unwrap();
    let out = folder.path().join("out");
    let script = format!(
        "printf '%s|' \"$@\" \"$VAR1\" \"$PWD\" > '{0}.tmp' && mv '{0}.tmp' '{0}'",
        out.display()
    );
    let folder_path = folder.path().canonicalize().unwrap();
    let odd = "\"arg3'^! $PATH %PATH% \\";
    let command = ["/bin/sh", "-c", &script, "sh", "arg1 ", " arg2", "", odd];
    spawn(&command, &[("VAR1", " value ".into())], Some(&folder_path)).unwrap();
    wait_for(|| out.exists());
    let expected = format!("arg1 | arg2||{odd}| value |{}|", folder_path.display());
    assert_eq!(expected, fs::read_to_string(&out).unwrap());
}

#[test]
fn reports_programs_that_cannot_start() {
    assert!(spawn(&["/tr-missing-test-exe"], &[], None).is_err());
    assert!(spawn(&[] as &[&str], &[], None).is_err());
    if cfg!(unix) {
        let missing = Path::new("/tr-missing-test-work-dir");
        assert!(spawn(&["/bin/sh", "-c", "true"], &[], Some(missing)).is_err());
    }
}

fn options(force_polling: bool) -> Options {
    Options {
        force_polling,
        poll_interval: Duration::from_millis(50),
        retry_interval: Duration::from_millis(50),
        retry_timeout: Duration::from_millis(300),
    }
}

const LONG: Duration = Duration::from_secs(20);
const SHORT: Duration = Duration::from_millis(400);

#[test]
fn watches_folders() {
    for force_polling in [false, true] {
        let folder = tempfile::tempdir().unwrap();
        fs::write(folder.path().join("before"), "").unwrap();
        let (sender, receiver) = channel();
        let watch = WatchDir::new(folder.path(), options(force_polling), move |path| {
            sender.send(path.file_name().unwrap().to_owned()).unwrap();
            Action::Done
        });
        assert_eq!("before", receiver.recv_timeout(LONG).unwrap());

        for name in ["test1", "test2"] {
            fs::write(folder.path().join(name), "").unwrap();
            assert_eq!(name, receiver.recv_timeout(LONG).unwrap());
        }

        // hidden files and folders are not reported, and nothing is reported twice
        fs::write(folder.path().join(".hidden"), "").unwrap();
        fs::create_dir(folder.path().join("folder")).unwrap();
        fs::write(folder.path().join("test1"), "changed").unwrap();
        assert!(receiver.recv_timeout(SHORT).is_err());

        // a name can be used again
        fs::remove_file(folder.path().join("test1")).unwrap();
        std::thread::sleep(SHORT);
        fs::write(folder.path().join("test1"), "").unwrap();
        assert_eq!("test1", receiver.recv_timeout(LONG).unwrap());

        drop(watch);
        assert!(receiver.try_recv().is_err());
    }
}

#[test]
fn retries_incomplete_files() {
    for force_polling in [false, true] {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("slow");
        let (sender, receiver) = channel();
        let _watch = WatchDir::new(folder.path(), options(force_polling), move |path| {
            let is_complete = fs::read(path).unwrap() == b"complete";
            sender.send(is_complete).unwrap();
            if is_complete { Action::Done } else { Action::Retry }
        });

        fs::write(&path, "comp").unwrap();
        for _ in 0..3 {
            assert!(!receiver.recv_timeout(LONG).unwrap());
        }
        // it gives up in the end
        while receiver.recv_timeout(SHORT).is_ok() {}

        // but tries again when the file changes
        fs::write(&path, "complete").unwrap();
        while !receiver.recv_timeout(LONG).unwrap() {}
        assert!(receiver.recv_timeout(SHORT).is_err());
    }
}

#[test]
fn survives_a_missing_folder() {
    let watch = WatchDir::new(Path::new("/tr-missing-folder"), options(false), |_| Action::Done);
    std::thread::sleep(Duration::from_millis(100));
    drop(watch);
}
