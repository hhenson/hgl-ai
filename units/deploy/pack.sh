#!/bin/sh
# Preserve the unit's layout relative to its contract examples on the tester.
set -eu
out=${HGL_AI_BUILD_DIR:?}
work=$(mktemp -d "$out/deploy.XXXXXXXX")
trap 'rm -rf "$work"' EXIT
dir=$work/units/deploy
mkdir -p "$dir/tests"
cargo build --release --locked --tests --bin hgl-ai-deploy --features integration --message-format=json > "$work/messages" ||
    { cat "$work/messages"; exit 1; }
cat "$work/messages"
jq -r 'select(.reason == "compiler-artifact" and .executable != null)
    | [ .target.kind[0], .target.name, .profile.test, .executable ] | @tsv' "$work/messages" |
while read -r kind name test program; do
    case "$kind/$name/$test" in
        bin/hgl-ai-deploy/false) cp "$program" "$out/hgl-ai-deploy" ;;
        lib/hgl_ai_deploy/true) cp "$program" "$dir/tests/unit" ;;
        test/*/true) cp "$program" "$dir/tests/$name" ;;
    esac
done
for name in unit agent contracts roll deploy_deadline helper command_health; do test -x "$dir/tests/$name"; done
cp "$out/hgl-ai-deploy" "$dir/"
cp -R helper unit.toml tests.toml recipe.toml rehearsal.toml "$dir/"
cp -R ../../contracts "$work/"
tar -cf "$out/deploy-tests.tar" -C "$work" units contracts
