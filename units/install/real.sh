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
for unit in cap tree checks cli roles seat-claude seat-codex seat-agy \
    rules state usage coordinator lander builder tester deploy notifier console forge \
    release scheduler watcher owner; do
    cargo build --quiet --locked --manifest-path "../$unit/Cargo.toml"
    # Two units name their program hgl-ai.
    for name in "hgl-ai-$unit" "$unit" hgl-ai; do
        [ -x "$target/debug/$name" ] || continue
        # Stage hashes each file many times.
        strip -o "$bin/$unit" "$target/debug/$name"
        break
    done
done
# The stand-in for the vendor's CLI, and its usage.
cp ../seat-agy/tests/stand-in/agy "$bin/agy"
cp ../seat-agy/fixtures/agy-usage.json "$bin/usage.json"
export HGL_V3_PROGRAMS="$bin"
cargo test --locked --features integration \
    --test integration_engine -- --ignored --nocapture the_real_scheduler the_real_services with_the_real_release
cargo test --locked --features integration \
    --test integration the_real_agy -- --ignored --nocapture
cargo test --locked --features integration \
    --test integration_engine a_worker_cannot_start_the_real_builder_or_tester_directly \
    -- --ignored --nocapture
