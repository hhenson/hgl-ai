#!/bin/sh
# Build the lander and forge programs and let them land one change together
# (hgl-ai#3358). See README.md. Exit 0: landed.
set -eu
cd "$(git -C "$(dirname "$0")" rev-parse --show-toplevel)"
for tool in cargo git forgejo nats-server sqlite3; do
  command -v "$tool" >/dev/null || {
    echo "landing: missing tool $tool" >&2
    exit 2
  }
done
target=${CARGO_TARGET_DIR:-$PWD/target}
case $target in /*) ;; *) target=$PWD/$target ;; esac
export CARGO_TARGET_DIR="$target"
for unit in lander forge; do
  cargo build --locked --bins --manifest-path "units/$unit/Cargo.toml"
done
export LANDING_LANDER="$target/debug/hgl-ai-lander" LANDING_FORGE="$target/debug/hgl-ai-forge"
exec cargo test --locked --manifest-path integration/landing/Cargo.toml -- --nocapture
