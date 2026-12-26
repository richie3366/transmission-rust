#!/bin/sh
# Runs a command in a Linux container, with this repository mounted read-only.
# Usage: tools/linux/run.sh cargo nextest run --workspace
set -eu
root=$(cd "$(dirname "$0")/../.." && pwd)
docker image inspect tr-linux >/dev/null 2>&1 ||
    docker build -t tr-linux "$root/tools/linux"
# With full debug information, linking many programs at once needs more memory than Docker has.
# `--init` collects background processes that have ended, as every real system does.
exec docker run --rm --init \
    -v "$root":/src:ro \
    -v tr-linux-target:/target -v tr-linux-registry:/usr/local/cargo/registry \
    -e CARGO_PROFILE_DEV_DEBUG=line-tables-only \
    -e CARGO_TARGET_DIR=/target -e CARGO_TERM_COLOR=never \
    tr-linux "$@"
