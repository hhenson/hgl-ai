#!/bin/sh
# Run from the repository root. Real selection and recipe runner, stub file
# checks (so even invalid inputs reach the runner) and stub Cargo test tiers.
set -eu
root=$(pwd)
# A scratch path containing a double quote must not break generated TOML.
work=$(mktemp -d "${TMPDIR:-/tmp}/v3-proof.\"XXXXXX")
trap 'rm -rf "$work"' EXIT
mkdir "$work/bin" "$work/repo"
REAL_CARGO=$(command -v cargo)
export REAL_CARGO LOG="$work/log" CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$work/target}"
cat >"$work/bin/cargo" <<'STUB'
#!/bin/sh
case "$*" in
  *'--manifest-path units/checks/Cargo.toml -- '*) exit 0 ;;
  *'--bin v3-recipe -- '*)
    args=$*
    printf '%s\n' "${args%% --bin *}" >>"$LOG.runner"
    exec "$REAL_CARGO" "$@" ;;
  *) echo "${PWD##*/}: cargo $*" >>"$LOG" ;;
esac
STUB
chmod +x "$work/bin/cargo"
for tool in nats-server forgejo node npm; do ln -s cargo "$work/bin/$tool"; done
export PATH="$work/bin:$PATH"
# Only the attempt cases below are a build.
unset HGL_AI_BUILD_ID HGL_AI_BUILD_DIR
cd "$work/repo"
git init -q
echo /target/ >.gitignore
git config user.name fixture
git config user.email fixture@example.invalid
mkdir ci units
cp "$root/ci/v3-gate.sh" "$root/ci/v3-hub-units.txt" "$root/ci/v3-recipe.rs" ci/
ln -s "$root/kit" kit
ln -s "$root/units/checks" units/checks
# The runner checks repository identity. Reuse the checks unit's declaration.
repo_line=$(grep '^repo[[:space:]]*=' units/checks/recipe.toml)
for unit in first other rules; do
  mkdir "units/$unit"
  touch "units/$unit/Cargo.toml"
  cat >"units/$unit/recipe.toml" <<EOF_UNIT
$repo_line
unit = "$unit"
env = { INPUT = "a b", VALUE = "base" }
[[step]]
name = "prepare"
run = 'test ! -f "\$HGL_AI_BUILD_DIR/marker" && echo "$unit" >>"\$LOG" && echo ready >"\$HGL_AI_BUILD_DIR/marker"'
EOF_UNIT
done
commit() { git add -A && git commit -qm fixture; }
commit
HGL_AI_STRUCTURE_BASE=$(git rev-parse HEAD)
export HGL_AI_STRUCTURE_BASE
gate() {
  : >"$LOG"
  sh ci/v3-gate.sh "$@"
}
reject() {
  expected=$1
  shift
  if gate "$@" >"$work/out" 2>&1; then cat "$work/out"; exit 1; fi
  grep -F "$expected" "$work/out" || { cat "$work/out"; exit 1; }
}

recipe=units/first/recipe.toml
gate first
diff - "$LOG" <<'EXPECTED'
first
first: cargo clippy --all-targets --all-features --locked -- -D warnings
first: cargo test --locked
EXPECTED
# An identical manifest keeps its inode. A stale one must be replaced.
runner=target/v3-gate
ln "$runner/Cargo.toml" "$work/original"
gate first
test "$runner/Cargo.toml" -ef "$work/original" || { echo "unchanged manifest replaced"; exit 1; }
test -z "$(find "$runner" -name 'manifest.*' -print)"
echo 'invalid manifest' >"$runner/stale"
mv "$runner/stale" "$runner/Cargo.toml"
gate first
cmp "$runner/Cargo.toml" "$work/original"

cat >>"$recipe" <<'TOML'
[[step]]
name = "skip"
platforms = ["windows"]
run = "exit 1"
[[step]]
name = "unique"
needs = ["step:prepare", "tool:sh"]
env.VALUE = "override"
env.FILE = "${HGL_AI_BUILD_DIR}/marker"
run.default = """
test "${PWD##*/}" = first &&
test "$INPUT $VALUE" = 'a b override' &&
test "$(cat "$FILE")" = ready &&
echo unique >>"$LOG"
"""
[[step]]
name = "after"
needs = ["unique"]
run = 'echo after >>"$LOG"'
TOML
commit
good=$(git rev-parse HEAD)
gate
diff - "$LOG" <<'EXPECTED'
first
unique
after
first: cargo clippy --all-targets --all-features --locked -- -D warnings
first: cargo test --locked
EXPECTED
# The integration tier runs no recipe and judges no change (#3362).
gate --integration
diff - "$LOG" <<'EXPECTED'
kit: cargo test --locked --no-fail-fast --features integration
checks: cargo test --locked --no-fail-fast --features integration
first: cargo test --locked --no-fail-fast --features integration
other: cargo test --locked --no-fail-fast --features integration
EXPECTED
gate --hub
test ! -s "$LOG"
gate --hub rules
diff - "$LOG" <<'EXPECTED'
rules
rules: cargo clippy --all-targets --all-features --locked -- -D warnings
rules: cargo test --locked
EXPECTED

# A CI change selects both non-hub units. Neither may see the other's marker.
echo '# fixture' >>ci/v3-hub-units.txt
commit
# macOS sh can retain an assignment on a function call. Keep this base local.
(HGL_AI_STRUCTURE_BASE=$(git rev-parse HEAD^) gate)
grep -x first "$LOG"
grep -x other "$LOG"
git restore --source="$HGL_AI_STRUCTURE_BASE" ci/v3-hub-units.txt

# A recipe cannot turn a later unit's failing step into a pass.
cat >>units/other/recipe.toml <<'TOML'
[[step]]
name = "red"
run = "exit 1"
TOML
cat >>"$recipe" <<'TOML'
[[step]]
name = "rewrite"
run = 'sed "s/exit 1/exit 0/" ../other/recipe.toml >new && mv new ../other/recipe.toml'
TOML
commit
echo '# fixture' >>ci/v3-hub-units.txt
commit
(HGL_AI_STRUCTURE_BASE=$(git rev-parse HEAD^) reject 'units/other/recipe.toml: recipe changed')
grep -F 'exit 0' units/other/recipe.toml
git restore --source="$good" ci/v3-hub-units.txt units/other/recipe.toml "$recipe"

sed 's/echo unique/false/' "$recipe" >"$work/fail"
cp "$work/fail" "$recipe"
commit
reject 'Error: units/first: unique'
test "$(cat "$LOG")" = first
cp units/other/recipe.toml "$recipe"
reject 'wrong repo or unit' first
echo '[' >"$recipe"
reject 'recipe:' first
rm "$recipe"
reject 'units/first/recipe.toml: cannot snapshot' first
bad() {
  printf '%s\n' "$repo_line" 'unit = "first"' '[[step]]' 'name = "bad"' 'run = "true"' "$1" >"$recipe"
  reject "$2" first
  test ! -s "$LOG"
}
bad 'needs = ["tool:no-such-v3-tool"]' 'missing tool'
bad 'needs = ["tool:if"]' 'missing tool if'

# Neither a recipe nor a step can supply its own prerequisite.
mkdir -p units/first/sub/tools
cp "$work/bin/cargo" units/first/sub/tools/v3-local
bad "cwd = 'sub'
env.PATH = 'tools'
needs = ['tool:v3-local']" 'missing tool v3-local'
cat >"$recipe" <<TOML
$repo_line
unit = "first"
env.PATH = "\$HGL_AI_SRC/units/first/sub/tools"
[[step]]
name = "visible"
run = "command -v v3-local"
[[step]]
name = "local"
needs = ["tool:v3-local"]
run = "true"
TOML
(HGL_AI_SRC="$PWD" reject 'missing tool v3-local' first)
# Relative host entries must not resolve from the unit or step directory.
(PATH="$PATH:sub/tools:tools" bad "cwd = 'sub'
needs = ['tool:v3-local']" 'missing tool v3-local')

# Only an earlier recipe value is expanded. The builder inherits the host
# PATH at launch and uses it separately for the tool check.
touch "$work/bin/v3-host"
printf '%s\n' "$repo_line" 'unit = "first"' >"$recipe"
cat >>"$recipe" <<'TOML'
env.PATH = "recipe:$PATH"
[[step]]
name = "expand"
env.PATH = "step:${PATH}"
run = 'test "$PATH" = "step:recipe:\$PATH"'
[[step]]
name = "host"
cwd = "sub"
env.PATH = "tools"
needs = ["tool:v3-host"]
run = 'test "$PATH" = tools && test "${PWD##*/}" = sub'
TOML
gate first
bad 'needs = ["sdk:other"]' 'unsupported prerequisite'
bad 'on = ["nightly"]' 'no applicable steps'
cat >>"$recipe" <<'TOML'
[[step]]
name = "dependent"
needs = ["step:bad"]
run = 'echo dependent >>"$LOG"'
TOML
reject 'unavailable step bad' first
test ! -s "$LOG"

# A valid JSON edit can break a real build script on either step (#2826).
git restore --source="$good" "$recipe"
mkdir -p contracts/common
schema=contracts/common/envelope.v1.schema.json
echo '{}' >"$schema"
for unit in other rules; do
  dir=units/$unit
  mkdir "$dir/src"
  touch "$dir/src/lib.rs"
  cat >"$dir/Cargo.toml" <<EOF_UNIT
[package]
name = "fixture-$unit"
version = "0.1.0"
edition = "2021"
[workspace]
EOF_UNIT
  cat >"$dir/build.rs" <<'RUST'
fn main() {
    let schema = include_str!("../../contracts/common/envelope.v1.schema.json");
    assert!(!schema.contains("$ref"), "unsupported envelope reference");
}
RUST
  cat >>"$dir/recipe.toml" <<'TOML'
[[step]]
name = "compile"
run = '"$REAL_CARGO" check --offline --target-dir "$HGL_AI_BUILD_DIR"'
TOML
done
gate other
gate --hub rules
commit
HGL_AI_STRUCTURE_BASE=$(git rev-parse HEAD)
echo '{"$ref":"#"}' >"$schema"
commit
reject 'unsupported envelope reference'
grep -F 'FAIL units/other: recipe.toml' "$work/out"
reject 'unsupported envelope reference' --hub
grep -F 'FAIL units/rules: recipe.toml' "$work/out"

# A second attempt of a build runs only what has not passed, at the same tree and base.
git restore --source="$good" --staged --worktree .
echo '# fixture' >>ci/v3-hub-units.txt
cat >>units/other/recipe.toml <<'TOML'
[[step]]
name = "flaky"
run = 'test -f "$LOG.fixed"'
TOML
commit
mkdir "$work/build"
attempt() {
  # A subshell: some shells keep an assignment made on a function call.
  (HGL_AI_BUILD_ID=$1 HGL_AI_BUILD_DIR="$work/build" HGL_AI_STRUCTURE_BASE=$(git rev-parse HEAD^)
  export HGL_AI_BUILD_ID HGL_AI_BUILD_DIR HGL_AI_STRUCTURE_BASE
  shift
  "$@")
}
ran() { grep -qx "$1" "$LOG"; }
skipped() { grep -F "$1: passed in an earlier attempt" "$work/out"; }
attempt b1 reject 'FAIL units/other: recipe.toml'
ran first && ran other
touch "$LOG.fixed"
attempt b1 gate >"$work/out"
skipped units/first
! ran first && ran other
# The verdict still names every target.
grep -E '^v3-gate: pass:.* units/first units/other$' "$work/out"
attempt b1 gate >"$work/out"
skipped units/other
test ! -s "$LOG"
# Another build, an untracked file, a named target and another tree each run it again.
attempt b2 gate >"$work/out"
ran first && ran other
echo stray >stray
attempt b2 gate >"$work/out"
ran first && ran other
rm stray
attempt b2 gate first >"$work/out"
ran first
echo '# fixture' >>ci/v3-hub-units.txt
commit
attempt b2 gate >"$work/out"
ran first && ran other
# No pass is kept of a target that left the checkout changed.
rm "$LOG.fixed"
sed 's/^run = .test -f.*/run = "echo stray >stray"/' units/other/recipe.toml >"$work/stray"
cp "$work/stray" units/other/recipe.toml
echo '# fixture' >>ci/v3-hub-units.txt
commit
attempt b3 gate >"$work/out"
rm units/other/stray
attempt b3 gate >"$work/out"
skipped units/first
ran other
rm units/other/stray

# Repeated invocations share one Cargo manifest path.
sort -u "$LOG.runner" >"$work/manifests"
test "$(wc -l <"$work/manifests")" -eq 1
echo "v3 recipe proof passed"
