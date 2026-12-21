#!/bin/sh
# Use the reviewed kit graph, plus the workspace's pins for directory-relative I/O.
set -efu
cd "$(dirname "$0")"
cp ../../kit/Cargo.lock Cargo.lock
awk 'BEGIN { RS="" } /\nname = "(rustix|linux-raw-sys)"\n/ { print "\n" $0 }' ../../Cargo.lock >> Cargo.lock
cargo update --workspace --offline
if command -v sha256sum >/dev/null 2>&1; then
    sha256sum -c Cargo.lock.sha256
else
    shasum -a 256 -c Cargo.lock.sha256
fi
