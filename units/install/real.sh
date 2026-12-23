#!/bin/sh
# Start the real programs of the other units from this installer's own stage,
# on a hub of their own (hgl-ai#2426). Needs cargo and nats-server. Linux only.
# It is no part of this unit's suite: it joins units.
set -eu
cd "$(dirname "$0")"
target=${CARGO_TARGET_DIR:-$PWD/../../target}
export CARGO_TARGET_DIR="$target"
bin=$(mktemp -d)
trap 'rm -rf "$bin"' EXIT
for unit in cap tree checks cli roles seat-claude seat-codex \
    rules state usage coordinator lander builder tester deploy notifier console forge; do
    cargo build --quiet --locked --manifest-path "../$unit/Cargo.toml"
    # Two units name their program hgl-ai.
    for name in "hgl-ai-$unit" "$unit" hgl-ai; do
        [ -x "$target/debug/$name" ] || continue
        # Stage hashes each file many times.
        strip -o "$bin/$unit" "$target/debug/$name"
        break
    done
done
HGL_V3_PROGRAMS=$bin cargo test --locked --features integration \
    --bin hgl-ai-install the_real_services -- --ignored --nocapture
