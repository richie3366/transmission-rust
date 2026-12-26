//! Compares the command-line tools with recordings of the C++ version.

use std::path::PathBuf;
use std::process::Command;

use tr_interop::root;
use tr_interop::tools::{CASES, recording_path, run};

/// Builds the programs and returns the folder they are in.
fn build() -> PathBuf {
    let status = Command::new(env!("CARGO"))
        .args(["build", "--quiet", "--locked", "--bins"])
        .args(["-p", "transmission-create", "-p", "transmission-edit", "-p", "transmission-show"])
        .current_dir(root())
        .status()
        .expect("run cargo");
    assert!(status.success());
    let target =
        std::env::var_os("CARGO_TARGET_DIR").map_or_else(|| root().join("target"), Into::into);
    target.join("debug")
}

/// The C++ project's own expected output for `transmission-show`.
#[test]
fn show_matches_the_golden_files() {
    let program = build().join("transmission-show").with_extension(std::env::consts::EXE_EXTENSION);
    let assets = root().join("tests/assets/show");
    let folder = tempfile::tempdir().expect("temporary folder");
    std::fs::create_dir(folder.path().join("assets")).expect("create folder");
    let mut count = 0;
    for entry in std::fs::read_dir(&assets).expect("read assets") {
        let path = entry.expect("asset").path();
        // Torrents with only version 2 metadata are not supported.
        if path.extension() != Some("torrent".as_ref())
            || path.ends_with("bittorrent-v2-test.torrent")
        {
            continue;
        }
        let name = format!("assets/{}", path.file_name().expect("name").display());
        std::fs::copy(&path, folder.path().join(&name)).expect("copy asset");
        let output = Command::new(&program)
            .arg(&name)
            .current_dir(folder.path())
            .env("TZ", "UTC")
            .output()
            .expect("run program");
        let expected = std::fs::read_to_string(path.with_extension("show")).expect("read asset");
        assert_eq!(expected, String::from_utf8_lossy(&output.stdout), "{name}");
        count += 1;
    }
    assert_eq!(6, count);
}

#[test]
fn tools_match_the_recordings() {
    let folder = build();
    let programs = |name: &str| folder.join(name).with_extension(std::env::consts::EXE_EXTENSION);
    let mut failures = Vec::new();
    for case in CASES {
        if case.locale.is_some() && !cfg!(target_os = "macos") {
            continue;
        }
        let ours = recording_path(&format!("{}.rust", case.name));
        let path = if ours.exists() { ours } else { recording_path(case.name) };
        let expected = std::fs::read_to_string(&path).expect("read recording");
        let actual = run(case, &programs);
        if expected != actual {
            failures.push(format!("=== {}\nexpected:\n{expected}\nactual:\n{actual}", case.name));
        }
    }
    assert!(failures.is_empty(), "{} differences\n{}", failures.len(), failures.join("\n"));
}
