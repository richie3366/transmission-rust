#!/bin/sh
# Runs every check that has to pass before a commit.
set -eu
cd "$(dirname "$0")/.."
cargo fmt --all --check
cargo clippy --workspace --all-targets --quiet -- -D warnings
cargo deny --log-level error check
cargo nextest run --workspace --status-level fail --final-status-level fail
