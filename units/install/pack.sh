#!/bin/sh
# Preserve the unit's layout relative to its contract examples on the tester.
set -eu
out=${HGL_AI_BUILD_DIR:?}
work=$(mktemp -d "$out/install.XXXXXXXX")
trap 'rm -rf "$work"' EXIT
dir=$work/units/install
mkdir -p "$dir/tests"
# The program is the release build. The tests have Cargo's test profile, as the gate's
# `cargo test` has: optimised, they would hide a stack overflow (hgl-ai#3833).
build() {
    cargo "$@" --locked --features integration --message-format=json > "$work/built" ||
        { cat "$work/built"; exit 1; }
}
build build --release --bin hgl-ai-install
cat "$work/built" > "$work/messages"
# Without debug data: with it the tests can be larger than the 256 MiB that the builder
# keeps, and it leaves a larger file out (hgl-ai#3891).
CARGO_PROFILE_DEV_DEBUG=false CARGO_PROFILE_TEST_DEBUG=false build test --no-run
# Cargo also builds the program in that profile. The builder packs each program that is
# named here, so that one is left out.
jq -c 'select(.reason != "compiler-artifact" or .executable == null or .profile.test)' \
    "$work/built" >> "$work/messages"
cat "$work/messages"
jq -r 'select(.reason == "compiler-artifact" and .executable != null)
    | [ .target.kind[0], .target.name, .profile.test, .executable ] | @tsv' "$work/messages" |
while read -r kind name test program; do
    case "$kind/$name/$test" in
        bin/hgl-ai-install/false) cp "$program" "$out/hgl-ai-install" ;;
        bin/hgl-ai-install/true) cp "$program" "$dir/tests/unit" ;;
        test/*/true) cp "$program" "$dir/tests/$name" ;;
    esac
done
for name in unit contracts integration; do test -x "$dir/tests/$name"; done
cp "$out/hgl-ai-install" "$dir/"
cp -R unit.toml tests.toml recipe.toml "$dir/"
cp -R ../../contracts "$work/"
tar -cf "$out/install-tests.tar" -C "$work" units contracts
size=$(wc -c < "$out/install-tests.tar")
limit=${HGL_AI_PACK_LIMIT_BYTES:-220000000}
case $limit in
    *[!0-9]*)
        echo "pack: HGL_AI_PACK_LIMIT_BYTES=$limit is not a number: 220000000 is used" >&2
        limit=220000000
        ;;
esac
echo "pack: install-tests.tar has $size bytes, limit $limit (HGL_AI_PACK_LIMIT_BYTES)" >&2
if [ "$size" -gt "$limit" ]; then
    echo "pack: install-tests.tar is too near the 256 MiB that the builder keeps" >&2
    exit 1
fi
