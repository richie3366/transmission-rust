//! Runs C++ and Rust programs through the same scenarios.

pub mod cpp;
pub mod daemon;
pub mod server;
pub mod tools;

use std::path::{Path, PathBuf};
use std::process::Command;

/// The root of the repository.
#[must_use]
pub fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize().expect("repository root")
}

/// A program of the C++ version. It must have been built, see `REFERENCE.md`.
#[must_use]
pub fn cpp_program(name: &str) -> PathBuf {
    let folder = match name {
        "transmission-daemon" => "daemon",
        "transmission-cli" => "cli",
        _ => "utils",
    };
    root().join("build/cpp").join(folder).join(name)
}

const PROGRAMS: [&str; 6] = [
    "transmission-cli",
    "transmission-create",
    "transmission-daemon",
    "transmission-edit",
    "transmission-remote",
    "transmission-show",
];

/// Builds the programs of this port and returns the path of each by its name.
///
/// If `TR_PROGRAMS` is set, nothing is built, and the programs in that folder are used. This is for
/// systems without a compiler.
///
/// # Panics
///
/// If they cannot be compiled.
pub fn build_programs() -> impl Fn(&str) -> PathBuf {
    let built = std::env::var_os("TR_PROGRAMS").map(PathBuf::from);
    let folder = built.unwrap_or_else(build);
    move |name| folder.join(name).with_extension(std::env::consts::EXE_EXTENSION)
}

/// Returns the folder with the programs.
fn build() -> PathBuf {
    let status = Command::new(env!("CARGO"))
        .args(["build", "--quiet", "--locked", "--bins"])
        .args(PROGRAMS.iter().flat_map(|name| ["-p", name]))
        .current_dir(root())
        .status()
        .expect("run cargo");
    assert!(status.success());
    let target =
        std::env::var_os("CARGO_TARGET_DIR").map_or_else(|| root().join("target"), Into::into);
    target.join("debug")
}
