#!/bin/sh
# Runs the checks for all platforms at the same time. Each one has its own build folder.
# Shows the output of those that fail.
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
    CARGO_TARGET_DIR=target/win cargo clippy --quiet --target x86_64-pc-windows-msvc \
        --workspace --lib --bins -- -D warnings
}

run macos macos &
run linux tools/linux/run.sh cargo nextest run --workspace --status-level fail &
run windows windows &
wait
[ ! -e "$logs/failed" ]
