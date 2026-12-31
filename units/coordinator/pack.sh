#!/bin/sh
# Pack the service and its tests with the files that they read, in the
# checkout's layout, so that the tester needs neither Cargo nor a checkout.
set -eu
if grep -rnE 'env!\("CARGO_(MANIFEST_DIR|BIN_EXE)' src tests; then
    echo "pack: a packed test cannot use a path of the build" >&2
    exit 1
fi
out=${HGL_AI_BUILD_DIR:?}
work=$(mktemp -d "$out/coordinator.XXXXXXXX")
trap 'rm -rf "$work"' EXIT
dir=$work/units/coordinator
mkdir -p "$dir/tests"
# The service is the release build. The tests have Cargo's test profile, as the gate's
# `cargo test` has: optimised, they would hide a stack overflow (hgl-ai#3833).
# Only the dependencies are optimised in it, without the kit, by `Cargo.toml`.
build() {
    cargo "$@" --locked --message-format=json > "$work/built" || { cat "$work/built"; exit 1; }
}
build build --release --bins
cat "$work/built" > "$work/messages"
# Without debug data: with it the tests are over 700 MB, and the builder keeps 256 MiB of a
# step's artifacts. It leaves a larger file out, so the tester found no tests. Without
# symbols too: a panic still names its file and line, and only a backtrace lacks names.
CARGO_PROFILE_DEV_DEBUG=false CARGO_PROFILE_TEST_DEBUG=false CARGO_PROFILE_TEST_STRIP=symbols \
    build test --no-run
# Cargo also builds the service in that profile. The builder packs each program that
# is named here, so that one is left out.
jq -c 'select(.reason != "compiler-artifact" or .executable == null or .profile.test)' \
    "$work/built" >> "$work/messages"
cat "$work/messages"
jq -r 'select(.reason == "compiler-artifact" and .executable != null)
    | [ .target.kind[0], .target.name, .profile.test, .executable ] | @tsv' "$work/messages" |
while read -r kind name test program; do
    case "$kind/$name/$test" in
        bin/hgl-ai-coordinator/false) cp "$program" "$dir/" ;;
        lib/hgl_ai_coordinator/true) cp "$program" "$dir/tests/lib" ;;
        test/*/true) cp "$program" "$dir/tests/$name" ;;
    esac
done
for name in hgl-ai-coordinator tests/lib tests/unit tests/contracts; do
    test -x "$dir/$name"
done
cp "$dir/hgl-ai-coordinator" "$out/"
cp unit.toml tests.toml recipe.toml "$dir/"
cp -R ../../contracts "$work/"
tar -cf "$out/coordinator-tests.tar" -C "$work" units contracts
size=$(wc -c < "$out/coordinator-tests.tar")
if [ "$size" -gt 220000000 ]; then
    echo "pack: coordinator-tests.tar has $size bytes, too near the 256 MiB that the builder keeps" >&2
    exit 1
fi
