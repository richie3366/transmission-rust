//! Runs C++ and Rust programs through the same scenarios.

pub mod cpp;
pub mod daemon;
pub mod tools;

use std::path::{Path, PathBuf};

/// The root of the repository.
#[must_use]
pub fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize().expect("repository root")
}
