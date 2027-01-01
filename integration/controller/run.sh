#!/bin/sh
# Build the programs for the control turns and bridge handover (hgl-ai#3676, hgl-ai#5172).
# See README.md. Exit 0: passed. 2: a tool is missing.
set -eu
cd "$(git -C "$(dirname "$0")" rev-parse --show-toplevel)"
for tool in cargo git nats-server systemd-run mkfifo flock; do
  command -v "$tool" >/dev/null || {
    echo "controller: missing tool $tool" >&2
    exit 2
  }
done
target=${CARGO_TARGET_DIR:-$PWD/target}
case $target in /*) ;; *) target=$PWD/$target ;; esac
# One build directory, so nothing is compiled twice, and a place for each unit's programs:
# cap and cli both build one of the name hgl-ai (hgl-ai#3504).
export CARGO_BUILD_BUILD_DIR="${CARGO_BUILD_BUILD_DIR:-$target}"
export CONTROLLER_PROGRAMS="$target/controller"
for unit in bridge cap cli roles rules state tree; do
  CARGO_TARGET_DIR="$CONTROLLER_PROGRAMS/$unit" \
    cargo build --locked --bins --manifest-path "units/$unit/Cargo.toml"
done
export CARGO_TARGET_DIR="$target"
exec cargo test --locked --manifest-path integration/controller/Cargo.toml -- --nocapture
