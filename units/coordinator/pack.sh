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
cargo build --release --locked --tests --bins --features integration --message-format=json > "$work/messages" ||
    { cat "$work/messages"; exit 1; }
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
for name in hgl-ai-coordinator tests/lib tests/unit tests/contracts tests/integration; do
    test -x "$dir/$name"
done
cp "$dir/hgl-ai-coordinator" "$out/"
cp unit.toml tests.toml recipe.toml "$dir/"
cp -R ../../contracts "$work/"
tar -cf "$out/coordinator-tests.tar" -C "$work" units contracts
