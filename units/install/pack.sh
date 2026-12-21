#!/bin/sh
# Preserve the unit's layout relative to its contract examples on the tester.
set -eu
out=${HGL_AI_BUILD_DIR:?}
work=$(mktemp -d "$out/install.XXXXXXXX")
trap 'rm -rf "$work"' EXIT
dir=$work/units/install
mkdir -p "$dir/tests"
cargo build --release --locked --tests --bin hgl-ai-install --features integration --message-format=json > "$work/messages" ||
    { cat "$work/messages"; exit 1; }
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
