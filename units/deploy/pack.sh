#!/bin/sh
# Preserve the unit's layout relative to its contract examples on the tester.
set -eu
out=${HGL_AI_BUILD_DIR:?}
work=$(mktemp -d "$out/deploy.XXXXXXXX")
trap 'rm -rf "$work"' EXIT
dir=$work/units/deploy
mkdir -p "$dir/tests"
# The program is the release build. The tests have Cargo's test profile, as the gate's
# `cargo test` has: optimised, they would hide a stack overflow (hgl-ai#3833).
build() {
    cargo "$@" --locked --features integration --message-format=json > "$work/built" ||
        { cat "$work/built"; exit 1; }
}
# The helpers of a Mac are built on each platform, as a recipe names the same artifacts on all.
build build --release --bin hgl-ai-deploy --bin hgl-ai-deploy-mac --bin hgl-ai-reboot-mac
cat "$work/built" > "$work/messages"
# Without debug data: with it the tests can be larger than the 256 MiB that the builder
# keeps, and it leaves a larger file out (hgl-ai#3891).
CARGO_PROFILE_DEV_DEBUG=false CARGO_PROFILE_TEST_DEBUG=false build test --no-run
# Cargo also builds the program in that profile. The builder packs each program that is
# named here, so that one is left out. So are the two tests that need rootless Podman,
# which tests.toml does not run (hgl-ai#3921).
jq -c 'select(.reason != "compiler-artifact" or .executable == null or
        (.profile.test and (.target.name | IN("helper", "deploy_deadline") | not)))' \
    "$work/built" >> "$work/messages"
cat "$work/messages"
jq -r 'select(.reason == "compiler-artifact" and .executable != null)
    | [ .target.kind[0], .target.name, .profile.test, .executable ] | @tsv' "$work/messages" |
while read -r kind name test program; do
    case "$kind/$name/$test" in
        bin/hgl-ai-deploy/false | bin/hgl-ai-deploy-mac/false | bin/hgl-ai-reboot-mac/false) cp "$program" "$out/$name" ;;
        lib/hgl_ai_deploy/true) cp "$program" "$dir/tests/unit" ;;
        test/*/true) cp "$program" "$dir/tests/$name" ;;
    esac
done
for name in unit agent contracts roll command_health; do test -x "$dir/tests/$name"; done
cp "$out/hgl-ai-deploy" "$dir/"
cp unit.toml tests.toml recipe.toml "$dir/"
cp -R ../../contracts "$work/"
tar -cf "$out/deploy-tests.tar" -C "$work" units contracts
size=$(wc -c < "$out/deploy-tests.tar")
limit=${HGL_AI_PACK_LIMIT_BYTES:-220000000}
case $limit in
    *[!0-9]*)
        echo "pack: HGL_AI_PACK_LIMIT_BYTES=$limit is not a number: 220000000 is used" >&2
        limit=220000000
        ;;
esac
echo "pack: deploy-tests.tar has $size bytes, limit $limit (HGL_AI_PACK_LIMIT_BYTES)" >&2
if [ "$size" -gt "$limit" ]; then
    echo "pack: deploy-tests.tar is too near the 256 MiB that the builder keeps" >&2
    exit 1
fi
