#!/bin/sh
# Build the program and the tests that the builder packs: each one that Cargo's messages
# name here.
set -eu
work=$(mktemp -d "${HGL_AI_BUILD_DIR:?}/pack.XXXXXXXX")
trap 'rm -rf "$work"' EXIT
# The program is the release build. The tests have Cargo's test profile, as the gate's
# `cargo test` has: optimised, they would hide a stack overflow (hgl-ai#3833).
build() {
    cargo "$@" --locked --message-format=json > "$work/built" ||
        { cat "$work/built"; exit 1; }
}
build build --release --bins
# The builder supplies the prepared base for gate and Ready builds.
if [ -n "${HGL_AI_CHECKS_PROOF_BASE:-}" ]; then
    checks=$(jq -er 'select(.reason == "compiler-artifact" and .target.name == "hgl-ai-checks")
        | .executable // empty' "$work/built")
    {
        "$checks" change --base "$HGL_AI_CHECKS_PROOF_BASE"
        "$checks" contracts --base "$HGL_AI_CHECKS_PROOF_BASE"
        # This checks the live release workflow in the checkout. Packed tests use fixtures.
        "$checks" units --base "$HGL_AI_CHECKS_PROOF_BASE"
        "$checks" literals
        "$checks" skills
    } >&2
fi
cat "$work/built" > "$work/messages"
# Without debug data: with it the tests can be larger than the 256 MiB that the builder
# keeps, and it leaves a larger file out (hgl-ai#3891).
CARGO_PROFILE_DEV_DEBUG=false CARGO_PROFILE_TEST_DEBUG=false build test --no-run
# Cargo also builds the program in that profile. The builder packs each program that is
# named here, so that one is left out.
jq -c 'select(.reason != "compiler-artifact" or .executable == null or .profile.test)' \
    "$work/built" >> "$work/messages"
cat "$work/messages"
# The builder keeps each program alone, and none above 256 MiB.
limit=${HGL_AI_PACK_LIMIT_BYTES:-220000000}
case $limit in
    *[!0-9]*)
        echo "pack: HGL_AI_PACK_LIMIT_BYTES=$limit is not a number: 220000000 is used" >&2
        limit=220000000
        ;;
esac
jq -r 'select(.reason == "compiler-artifact" and .executable != null and .profile.test)
    | .executable' "$work/built" > "$work/tests"
test -s "$work/tests"
while read -r program; do
    size=$(wc -c < "$program")
    echo "pack: $program has $size bytes, limit $limit (HGL_AI_PACK_LIMIT_BYTES)" >&2
    if [ "$size" -gt "$limit" ]; then
        echo "pack: $program is too near the 256 MiB that the builder keeps" >&2
        exit 1
    fi
done < "$work/tests"
