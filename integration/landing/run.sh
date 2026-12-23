#!/bin/sh
# Build the lander, forge and tester programs. The tester runs the step `landing` of
# tests.toml on a pack of them: the first two land one change together (hgl-ai#3358).
# See README.md. Exit 0: landed.
set -eu
cd "$(git -C "$(dirname "$0")" rev-parse --show-toplevel)"
for tool in cargo git tar forgejo nats-server sqlite3; do
  command -v "$tool" >/dev/null || {
    echo "landing: missing tool $tool" >&2
    exit 2
  }
done
target=${CARGO_TARGET_DIR:-$PWD/target}
case $target in /*) ;; *) target=$PWD/$target ;; esac
export CARGO_TARGET_DIR="$target"
for unit in lander forge tester; do
  cargo build --locked --bins --manifest-path "units/$unit/Cargo.toml"
done
export LANDING_PROGRAMS="$target/debug"
exec cargo test --locked --manifest-path integration/landing/Cargo.toml -- --nocapture
