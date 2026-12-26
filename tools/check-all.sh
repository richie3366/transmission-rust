#!/bin/sh
# Runs the checks for all platforms at the same time. Each one has its own build folder.
# Shows the output of those that fail.
# Usage: tools/check-all.sh [macos|linux|windows]...
set -u
cd "$(dirname "$0")/.."
logs=$(mktemp -d)
trap 'rm -rf "$logs"' EXIT

run() {
    name=$1
    shift
    if "$@" >"$logs/$name" 2>&1; then
        echo "$name: ok $(grep -h 'tests run:' "$logs/$name" | sed 's/.*tests run:/ /')"
    else
        echo "$name: FAILED"
        touch "$logs/failed"
        tail -n 60 "$logs/$name"
    fi
}

macos() {
    tools/check.sh &&
        cargo nextest run -p tr-interop --run-ignored only --status-level fail
}

windows() {
    # The MinGW target needs no files from Microsoft. The released programs use MSVC.
    CARGO_TARGET_DIR=target/win cargo clippy --quiet --target x86_64-pc-windows-gnu \
        --workspace --all-targets -- -D warnings
}

linux() {
    tools/linux/run.sh cargo nextest run --workspace --status-level fail
}

[ $# -gt 0 ] || set -- macos linux windows
for name in "$@"; do
    run "$name" "$name" &
done
wait
[ ! -e "$logs/failed" ]
