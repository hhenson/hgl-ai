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
    case "${FAKE_RUNNER:+fake} $*" in
      'fake '*' -- --program '*) echo "$FAKE_RUNNER"; exit ;;
    esac
    exec "$REAL_CARGO" "$@" ;;
  *'--bin v3-recipe') exec "$REAL_CARGO" "$@" ;;
  'clippy --test integration* --all-features --locked -- -D warnings')
    echo "${PWD##*/}: cargo $*" >>"$LOG"
    [ -z "${REAL_CHECKS:-}" ] || exec "$REAL_CARGO" "$@" ;;
  'test '*)
    echo "${PWD##*/}: cargo $*" >>"$LOG"
    [ -z "${REAL_TESTS:-}" ] || exec "$REAL_CARGO" "$@" ;;
  *) echo "${PWD##*/}: cargo $*" >>"$LOG" ;;
esac
STUB
chmod +x "$work/bin/cargo"
for tool in nats-server forgejo node npm sqlite3; do ln -s cargo "$work/bin/$tool"; done
export PATH="$work/bin:$PATH"
# Only the attempt cases below are a build.
unset HGL_AI_BUILD_ID HGL_AI_BUILD_DIR
cd "$work/repo"
git init -q
echo /target/ >.gitignore
git config user.name fixture
git config user.email fixture@example.invalid
mkdir ci units
cp "$root/ci/v3-gate.sh" "$root/ci/v3-hub-units.txt" "$root/ci/v3-recipe.rs" "$root/ci/v3-pack.rs" "$root/ci/v3-silence.rs" ci/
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
  cat >"units/$unit/integration.toml" <<EOF_UNIT
$repo_line
unit = "$unit"
[[step]]
name = "pack"
run = 'touch "$unit".packed'
[[step]]
name = "integration"
needs = ["step:pack"]
run = 'test -f "$unit".packed && rm "$unit".packed && cargo test --locked --no-fail-fast --features integration'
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
# What the last run repeats of the first unit's failed tests.
said() { sed -n '/^v3-gate: units\/first: its failed tests printed/,$p' "$work/out" >"$work/said"; }

recipe=units/first/recipe.toml
gate first
diff - "$LOG" <<'EXPECTED'
first
first: cargo clippy --test integration* --all-features --locked -- -D warnings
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

# The `v3` and `v3-hub` steps make each link of one runner at once (#3836). The stub holds
# each caller's `ln` until the other's, so both have found the link missing.
mkdir "$work/race"
cat >"$work/race/ln" <<'STUB'
#!/bin/sh
case "$*" in
  */target/v3-gate/*) if mkdir "$MEET/first" 2>/dev/null; then : >"$MEET/turn"; else : <"$MEET/turn"; fi ;;
esac
exec "$REAL_LN" "$@"
STUB
chmod +x "$work/race/ln"
for link in src Cargo.lock; do
  rm "$runner/$link"
  mkdir "$work/meet-$link"
  mkfifo "$work/meet-$link/turn"
  (
    REAL_LN=$(command -v ln) MEET=$work/meet-$link PATH="$work/race:$PATH"
    export REAL_LN MEET PATH
    sh ci/v3-gate.sh first >"$work/out" 2>&1 &
    one=$!
    sh ci/v3-gate.sh --hub rules >"$work/out-hub" 2>&1 &
    two=$!
    status=0
    wait "$one" || status=1
    wait "$two" || status=1
    exit "$status"
  ) || { cat "$work/out" "$work/out-hub"; exit 1; }
  test "$(readlink "$runner/$link")" = "../../units/checks/$link"
done
test ! -e units/checks/src/src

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
first: cargo clippy --test integration* --all-features --locked -- -D warnings
first: cargo test --locked
EXPECTED
# The integration tier runs the separate recipe and judges no change (#3362).
(HGL_AI_V3_AT_ONCE=1 && export HGL_AI_V3_AT_ONCE && gate --integration)
diff - "$LOG" <<'EXPECTED'
kit: cargo test --locked --no-fail-fast --features integration
first: cargo test --locked --no-fail-fast --features integration
other: cargo test --locked --no-fail-fast --features integration
EXPECTED
# With a configured target Cargo puts the runner elsewhere: one left in `debug/` never runs
# (#3554). The target directory is this case's own, and the build directory the caller's.
mkdir -p "$work/hosted/debug"
printf '#!/bin/sh\necho "an old runner"\nexit 1\n' >"$work/hosted/debug/v3-recipe"
chmod +x "$work/hosted/debug/v3-recipe"
(CARGO_BUILD_TARGET=$(rustc -vV | sed -n 's/^host: //p')
CARGO_BUILD_BUILD_DIR=${CARGO_BUILD_BUILD_DIR:-$CARGO_TARGET_DIR} CARGO_TARGET_DIR=$work/hosted
export CARGO_BUILD_TARGET CARGO_BUILD_BUILD_DIR CARGO_TARGET_DIR
gate --integration first) >"$work/out" 2>&1 || { cat "$work/out"; exit 1; }
grep -x 'first: cargo test --locked --no-fail-fast --features integration' "$LOG"
# A runner that exits 0 and runs no recipe is no pass: an empty file, and one that does nothing.
: >"$work/empty"
printf '#!/bin/sh\nexit 0\n' >"$work/idle"
chmod +x "$work/empty" "$work/idle"
for fake in empty idle; do
  (FAKE_RUNNER=$work/$fake && export FAKE_RUNNER &&
    reject 'FAIL units/first: the runner did not finish the recipe' --integration first)
  test ! -s "$LOG"
done
# The program's path is read from Cargo's whole message stream. The scratch path holds a quote.
export RUNNER_MANIFEST="$work/repo/$runner/Cargo.toml"
program() {
  "$REAL_CARGO" run --quiet --offline --locked --manifest-path "$RUNNER_MANIFEST" --bin v3-recipe -- \
    --program "$1" "$2"
}
artifact() {
  printf '{"reason":"compiler-artifact","manifest_path":"%s","target":{"kind":["%s"],"name":"%s"},"executable":"%s"}\n' \
    "$(printf '%s' "$1" | sed 's/["\\]/\\&/g')" "$2" "$3" "$4"
}
finished='{"reason":"build-finished","success":true}'
wanted=$(artifact "$RUNNER_MANIFEST" bin v3-recipe '/a\tb\"c')
{
  artifact "$RUNNER_MANIFEST" bin other /other
  artifact "$RUNNER_MANIFEST" test v3-recipe /test
  artifact "$work/repo/units/first/Cargo.toml" bin v3-recipe /first
  printf '%s\n' "$wanted" "$finished"
} >"$work/messages"
program v3-recipe "$RUNNER_MANIFEST" <"$work/messages" >"$work/out"
printf '/a\tb"c\n' | cmp - "$work/out"
misread() {
  expected=$1
  shift
  printf '%s\n' "$@" >"$work/messages"
  if program v3-recipe "$RUNNER_MANIFEST" <"$work/messages" >"$work/out" 2>&1; then exit 1; fi
  grep -F "$expected" "$work/out" || { cat "$work/out"; exit 1; }
}
misread 'unreadable Cargo message' "${wanted%?}"
misread "Cargo's messages end before the build does" "$wanted"
misread 'the build failed' "$wanted" '{"reason":"build-finished","success":false}'
misread '0 programs v3-recipe, not one' "$finished"
misread '2 programs v3-recipe, not one' "$wanted" "$wanted" "$finished"
# A unit's named programs are built and run by the same recipe expansion.
cp units/first/integration.toml "$work/first.toml"
cat >units/first/integration.toml <<EOF_RECIPE
$repo_line
unit = "first"
[pack]
targets = ["integration_one", "integration_two"]
EOF_RECIPE
gate --integration first >"$work/out"
grep -x 'v3-gate: units/first: clippy: left to the gate of a change' "$work/out"
diff - "$LOG" <<'EXPECTED'
first: cargo test --locked --features integration --no-run --message-format=json --test integration_one --test integration_two
first: cargo test --locked --features integration --no-fail-fast --test integration_one --test integration_two
EXPECTED
# A runner override can turn a test invocation into a silent success.
cat >units/first/integration.toml <<EOF_RECIPE
$repo_line
unit = "first"
[[step]]
name = "pack"
run = "cargo test --no-run"
[[step]]
name = "integration"
run = "cargo test"
env = { CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER = "true" }
EOF_RECIPE
reject 'must use the unit directory and inherited environment' --integration first
test ! -s "$LOG"
# A recipe that only lints cannot report integration success.
cat >units/first/integration.toml <<EOF_RECIPE
$repo_line
unit = "first"
[[step]]
name = "lint"
run = "true"
[[step]]
name = "pack"
on = ["nightly", "release"]
run = "true"
[[step]]
name = "integration"
on = ["nightly", "release"]
run = "true"
EOF_RECIPE
reject 'must run both pack and integration' --integration first
mv "$work/first.toml" units/first/integration.toml
# The nightly recognises integration/landing even when the recipe runs in the root.
mkdir -p integration/landing
touch integration/landing/Cargo.toml
cat >integration.toml <<'RECIPE'
repo = "hgl-ai"
unit = "repository"
[[step]]
name = "pack"
run = "test -f integration/landing/Cargo.toml"
[[step]]
name = "integration"
needs = ["step:pack"]
run = """
echo 'test silent_landing' >"$HGL_AI_V3_SILENT_FILE"
echo 'test lands_a_change ... FAILED'
exit 1
"""
RECIPE
(HGL_AI_V3_TEST_SILENCE_SECONDS=300 && export HGL_AI_V3_TEST_SILENCE_SECONDS &&
  reject 'FAIL integration/landing: test lands_a_change' --integration --hub landing)
grep -F 'FAIL integration/landing: test silent_landing' "$work/out"
(FAKE_RUNNER=$work/empty && export FAKE_RUNNER &&
  reject 'FAIL integration/landing: the runner did not finish the recipe' --integration --hub landing)
rm integration.toml integration/landing/Cargo.toml
gate --hub
test ! -s "$LOG"
gate --hub rules
diff - "$LOG" <<'EXPECTED'
rules
rules: cargo clippy --test integration* --all-features --locked -- -D warnings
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

# The tree's toolchain (hgl-ai#3907): the gate states the compiler in force and refuses
# another, and a change of the file gates every unit. A stub states the release; the real
# compiler and Cargo stay the installed ones.
mkdir "$work/pin"
cat >"$work/pin/rustc" <<'STUB'
#!/bin/sh
[ "$*" != -vV ] || { "$REAL_RUSTC" -vV | sed "s/^release: .*/release: $RELEASE/"; exit; }
exec "$REAL_RUSTC" "$@"
STUB
chmod +x "$work/pin/rustc"
(
  REAL_RUSTC=$(rustup which rustc)
  RUSTUP_TOOLCHAIN=$(rustup show active-toolchain | cut -d' ' -f1) PATH="$work/pin:$PATH" RELEASE=1.777.1
  export REAL_RUSTC RUSTUP_TOOLCHAIN PATH RELEASE
  printf '[toolchain]\nchannel = "1.777"\n' >rust-toolchain.toml
  commit
  (HGL_AI_STRUCTURE_BASE=$(git rev-parse HEAD^) gate >"$work/out" 2>&1) || { cat "$work/out"; exit 1; }
  grep -F 'rustc 1.777.1 (rust-toolchain.toml names 1.777)' "$work/out"
  grep -x first "$LOG"
  grep -x other "$LOG"
  RELEASE=1.7770.0 reject 'rustc 1.7770.0 is not the 1.777 of rust-toolchain.toml'
  test ! -s "$LOG"
  printf '[toolchain]\nchannel = "stable"\n' >rust-toolchain.toml
  reject 'rust-toolchain.toml: no line channel'
)
git rm -qf rust-toolchain.toml
commit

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
one_by_one() { (HGL_AI_V3_AT_ONCE=1 && export HGL_AI_V3_AT_ONCE && gate "$@"); }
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
# No pass is kept of a target that left the checkout changed, or of one that ends after it.
rm "$LOG.fixed"
sed 's/^run = .test -f.*/run = "echo stray >stray"/' units/other/recipe.toml >"$work/stray"
cp "$work/stray" units/other/recipe.toml
echo '# fixture' >>ci/v3-hub-units.txt
commit
attempt b3 one_by_one >"$work/out"
rm units/other/stray
attempt b3 gate >"$work/out"
skipped units/first
ran other
rm units/other/stray

# In a tier that judges no change a second attempt states the failed tests that the first one
# named, with what they printed, and runs none of that target again (#6719).
git restore --source="$good" --staged --worktree .
cat >>units/first/integration.toml <<'TOML'
[[step]]
name = "red"
run = '''
echo 'running red' >>"$LOG"
test ! -f "$LOG.broken" || exit 1
printf -- '---- deep::red stdout ----\nwhy it failed\ntest deep::red ... FAILED\ntest result: FAILED.\n'
exit 1
'''
TOML
echo '# fixture' >>ci/v3-hub-units.txt
commit
touch "$LOG.broken"
attempt b4 reject 'FAIL units/first: ' --integration
if grep -F ': test deep::red' "$work/out"; then exit 1; fi
# No test was named: it runs again, and what passed does not.
rm "$LOG.broken"
attempt b4 reject 'FAIL units/first: test deep::red' --integration
skipped units/other
ran 'running red'
for again in 1 2; do
  attempt b4 reject 'FAIL units/first: test deep::red' --integration
  grep -F 'units/first: its tests failed in an earlier attempt of build b4' "$work/out"
  said
  grep -x '    why it failed' "$work/said"
  test ! -s "$LOG"
done
# Another build runs it, and so does a run of the one target.
attempt b5 reject 'FAIL units/first: test deep::red' --integration
ran 'running red'
attempt b5 reject 'FAIL units/first: test deep::red' --integration first
ran 'running red'

# Two units run side by side: each waits for the other, so one by one they never end.
git restore --source="$good" --staged --worktree .
mkfifo "$work/one" "$work/two"
export ONE="$work/one" TWO="$work/two"
meet() {
  cat >>"units/$1/recipe.toml" <<TOML
[[step]]
name = "meet"
run = '''$2'''
TOML
}
meet first 'echo "threads $RUST_TEST_THREADS"; echo go >"$ONE" && read -r x <"$TWO"'
meet other 'read -r x <"$ONE" && echo go >"$TWO"; echo "failed late"; exit 1'
echo '# fixture' >>ci/v3-hub-units.txt
commit
base=$(git rev-parse HEAD^)
(HGL_AI_STRUCTURE_BASE=$base HGL_AI_V3_AT_ONCE=2 RUST_TEST_THREADS=5
export HGL_AI_STRUCTURE_BASE HGL_AI_V3_AT_ONCE RUST_TEST_THREADS
reject '  units/other: recipe.toml')
# Each unit gets half of the test threads. One unit's failure keeps the other's result.
grep -x 'threads 3' "$work/out"
grep -x 'v3-gate: units/first: ends' "$work/out"
if grep -x 'v3-gate: units/other: ends' "$work/out"; then exit 1; fi
# Each target's output is whole: no line of another one is inside it.
sed -n '/^v3-gate: units\/other: recipe.toml$/,/^failed late$/p' "$work/out" >"$work/block"
if grep units/first "$work/block"; then exit 1; fi
# Two units build a program of one name side by side: each runs its own (#3504), and both
# compile in one directory. Each has built before either runs.
git restore --source="$good" --staged --worktree .
for unit in first other; do
  mkdir -p "units/$unit/src"
  printf '[package]\nname = "fixture-%s"\nversion = "0.1.0"\nedition = "2021"\n[[bin]]\nname = "same"\npath = "src/main.rs"\n[workspace]\n' \
    "$unit" >"units/$unit/Cargo.toml"
  echo "fn main() { println!(\"program of $unit\"); }" >"units/$unit/src/main.rs"
done
# The program is where Cargo says, and each lane brings its build's status to the meeting: a
# failed build ends both lanes, and neither waits for the other (#3554).
own() {
  cat <<'STEP'
"$REAL_CARGO" build --offline --message-format=json-render-diagnostics >"$HGL_AI_BUILD_DIR/built"
mine=$?
STEP
  printf '%s\n' "$1"
  cat <<'STEP'
test "$mine $peer" = "0 0" || { echo "the builds ended with $mine and $peer"; exit 1; }
program=$("$REAL_CARGO" run --quiet --offline --locked --manifest-path "$RUNNER_MANIFEST" --bin v3-recipe -- \
  --program same Cargo.toml <"$HGL_AI_BUILD_DIR/built") &&
"$program" && echo "compiled in $CARGO_BUILD_BUILD_DIR"
STEP
}
meet first "$(own 'echo "$mine" >"$ONE"; read -r peer <"$TWO"')"
meet other "$(own 'read -r peer <"$ONE"; echo "$mine" >"$TWO"')"
echo '# fixture' >>ci/v3-hub-units.txt
commit
(HGL_AI_STRUCTURE_BASE=$(git rev-parse HEAD^) HGL_AI_V3_AT_ONCE=2
export HGL_AI_STRUCTURE_BASE HGL_AI_V3_AT_ONCE
gate) >"$work/out" 2>&1 || { cat "$work/out"; exit 1; }
for unit in first other; do
  sed -n "/^v3-gate: units\/$unit: recipe.toml$/,/^compiled in /p" "$work/out" >"$work/block"
  grep -x "program of $unit" "$work/block" || { cat "$work/out"; exit 1; }
done
test "$(grep '^compiled in ' "$work/out" | sort -u | wc -l)" -eq 1
echo 'fn main() { missing() }' >units/other/src/main.rs
echo '# fixture' >>ci/v3-hub-units.txt
commit
(HGL_AI_STRUCTURE_BASE=$(git rev-parse HEAD^) HGL_AI_V3_AT_ONCE=2
export HGL_AI_STRUCTURE_BASE HGL_AI_V3_AT_ONCE
reject '  units/other: recipe.toml')
grep -x 'the builds ended with 0 and 101' "$work/out"
grep -x 'the builds ended with 101 and 0' "$work/out"

# A bad figure gives the default, and says so.
git restore --source="$good" "$recipe"
for bad in 0 x 101 ''; do
  (HGL_AI_V3_AT_ONCE=$bad && export HGL_AI_V3_AT_ONCE && gate first) >"$work/out"
  grep -x 'v3-gate: runs 4 at once (HGL_AI_V3_AT_ONCE).*' "$work/out"
done
(HGL_AI_V3_TEST_SHARE=no RUST_TEST_THREADS=8 && export HGL_AI_V3_TEST_SHARE RUST_TEST_THREADS &&
  gate first) >"$work/out"
grep -F ', each with 4 test threads (HGL_AI_V3_TEST_SHARE=50)' "$work/out"
# A recipe step sees nothing of the runner's own package.
cat >"$recipe" <<TOML
$repo_line
unit = "first"
[[step]]
name = "clean"
run = "! env | grep -E '^CARGO(_PKG_.*|_MANIFEST_.*)?='"
TOML
gate first
# The release profile is not optimised, unless the setting says so.
cat >>"$recipe" <<'TOML'
[[step]]
name = "profile"
run = 'echo "opt $CARGO_PROFILE_RELEASE_OPT_LEVEL units ${CARGO_PROFILE_RELEASE_CODEGEN_UNITS:-own}"'
TOML
gate first >"$work/out"
grep -x 'opt 0 units 256' "$work/out"
for level in 3 fast; do
  (HGL_AI_V3_RELEASE_OPT=$level && export HGL_AI_V3_RELEASE_OPT && gate first) >"$work/out"
  grep -E '^opt|release builds at|not a number' "$work/out" >>"$work/levels"
done
diff - "$work/levels" <<'EXPECTED'
v3-gate: release builds at optimisation level 3 (HGL_AI_V3_RELEASE_OPT)
opt 3 units own
v3-gate: HGL_AI_V3_RELEASE_OPT=fast is not a number from 0 to 3: the default, 0, is used
v3-gate: release builds at optimisation level 0 (HGL_AI_V3_RELEASE_OPT)
opt 0 units 256
EXPECTED

# The watcher of one test program. $NEVER has no writer: a read of it waits for ever.
rustc --edition 2024 -o "$work/silence" ci/v3-silence.rs
mkfifo "$work/never"
export NEVER="$work/never" PIDS="$work/pids"
watch() {
  seconds=$1 expected=$2
  rm -f "$work/silent"
  status=0
  HGL_AI_V3_TEST_SILENCE_SECONDS=$seconds HGL_AI_V3_SILENT_FILE="$work/silent" \
    "$work/silence" /bin/sh -c "$3" >"$work/out" 2>&1 || status=$?
  test "$status" -eq "$expected" || { echo "status $status"; cat "$work/out"; exit 1; }
}
watch 60 3 'echo one; echo two >&2; printf three; exit 3'
printf 'one\ntwo\nthree' | cmp - "$work/out"
test ! -e "$work/silent"
watch 60 143 'kill -TERM $$'
# A program that leaves a child with its output ends when it ends itself.
watch 60 0 'cat <>"$NEVER" & echo $! >"$PIDS"; echo done'
grep -x done "$work/out"
kill "$(cat "$PIDS")"
# The slow tests are named, without those that have ended. What it started ends with it.
watch 1 124 'echo "test a::slow has been running for over 60 seconds"
echo "test a::late has been running for over 60 seconds"
echo "test a::late ... ok"
cat <>"$NEVER" & echo $! >"$PIDS"; wait'
echo 'test a::slow' | cmp - "$work/silent"
grep -F 'wrote nothing for 1 s (HGL_AI_V3_TEST_SILENCE_SECONDS) and is stopped. It was running: test a::slow' "$work/out"
if kill -0 "$(cat "$PIDS")" 2>/dev/null; then echo "a child was left"; exit 1; fi
watch 1 124 'echo "test a::done ... ok"; printf "test a::now - should panic ... "; read -r x <>"$NEVER"'
echo 'test a::now' | cmp - "$work/silent"
watch 1 124 'echo hello; read -r x <>"$NEVER"'
echo 'program sh' | cmp - "$work/silent"

# In the gate: a silent test fails its unit by name, and everything else still runs.
git restore --source="$good" --staged --worktree .
for unit in first other; do
  mkdir -p "units/$unit/src" "units/$unit/tests"
  printf '[package]\nname = "silent-%s"\nversion = "0.1.0"\nedition = "2021"\n[features]\nintegration = []\n[workspace]\n' \
    "$unit" >"units/$unit/Cargo.toml"
  echo '#[test] fn after() { println!("after"); }' >"units/$unit/tests/after.rs"
  echo '#[test] fn quick() {}' >"units/$unit/src/lib.rs"
  (cd "units/$unit" && "$REAL_CARGO" generate-lockfile --offline)
done
cat >units/first/src/lib.rs <<'RUST'
mod deep {
    #[test]
    fn stuck() {
        let never = std::env::var_os("NEVER").unwrap();
        let mut pipe = std::fs::OpenOptions::new().read(true).write(true).open(never).unwrap();
        std::io::Read::read(&mut pipe, &mut [0]).unwrap();
    }
}
RUST
echo '# fixture' >>ci/v3-hub-units.txt
commit
export REAL_TESTS=1
(HGL_AI_STRUCTURE_BASE=$(git rev-parse HEAD^) HGL_AI_V3_TEST_SILENCE_SECONDS=1 RUST_TEST_THREADS=1
export HGL_AI_STRUCTURE_BASE HGL_AI_V3_TEST_SILENCE_SECONDS RUST_TEST_THREADS
reject 'v3-gate: FAIL units/first: test deep::stuck')
grep -x 'v3-gate: a test program is stopped after 1 s of silence (HGL_AI_V3_TEST_SILENCE_SECONDS)' "$work/out"
grep -x 'v3-gate: units/other: ends' "$work/out"
(HGL_AI_V3_TEST_SILENCE_SECONDS=1 RUST_TEST_THREADS=1
export HGL_AI_V3_TEST_SILENCE_SECONDS RUST_TEST_THREADS
reject 'v3-gate: FAIL units/first: test deep::stuck' --integration first)
grep -x 'test after ... ok' "$work/out"
# A doc example that exits 0 does not hide a failing one after it, in either tier (#3583).
# Rust 2024 merges the examples into one program; one thread runs them by name.
sed 's/2021/2024/' units/first/Cargo.toml >"$work/manifest"
cp "$work/manifest" units/first/Cargo.toml
cat >units/first/src/lib.rs <<'RUST'
/// ```
/// std::process::exit(0);
/// ```
pub fn a_exits() {}
/// ```
/// assert_eq!(1, 2);
/// ```
pub fn b_fails() {}
RUST
for tier in '' --integration; do
  # shellcheck disable=SC2086 # No tier is no argument.
  (RUST_TEST_THREADS=1 && export RUST_TEST_THREADS &&
    reject 'v3-gate: FAIL units/first:' $tier first)
  grep -x 'test src/lib.rs - a_exits (line 1) ... ok' "$work/out"
  grep -x 'test src/lib.rs - b_fails (line 5) ... FAILED' "$work/out"
  said
  grep -x '    ---- src/lib.rs - b_fails (line 5) stdout ----' "$work/said"
done
unset REAL_TESTS
git restore --source="$good" --staged --worktree .

# A feature-gated integration target is linted, and its test body never runs (#6719).
commit
mkdir -p units/first/src units/first/tests
touch units/first/src/lib.rs
cat >units/first/Cargo.toml <<'TOML'
[package]
name = "integration-check"
version = "0.1.0"
edition = "2021"
[features]
integration = []
[[test]]
name = "integration_case"
required-features = ["integration"]
[workspace]
TOML
cat >units/first/tests/integration_case.rs <<'RUST'
#[test]
fn integration_case() {
    panic!("the ordinary gate must not run this test");
}
RUST
(cd units/first && "$REAL_CARGO" generate-lockfile --offline)
commit
(HGL_AI_STRUCTURE_BASE=$(git rev-parse HEAD^) REAL_CHECKS=1 REAL_TESTS=1
export HGL_AI_STRUCTURE_BASE REAL_CHECKS REAL_TESTS
gate) >"$work/out" 2>&1 || { cat "$work/out"; exit 1; }
sed 's/^    panic/    let unused = 1;\n&/' units/first/tests/integration_case.rs >"$work/case"
cp "$work/case" units/first/tests/integration_case.rs
commit
(HGL_AI_STRUCTURE_BASE=$(git rev-parse HEAD^) REAL_CHECKS=1 REAL_TESTS=1
export HGL_AI_STRUCTURE_BASE REAL_CHECKS REAL_TESTS
reject 'error: unused variable')
echo 'compile_error!("broken integration target");' >>units/first/tests/integration_case.rs
commit
(HGL_AI_STRUCTURE_BASE=$(git rev-parse HEAD^) REAL_CHECKS=1 REAL_TESTS=1
export HGL_AI_STRUCTURE_BASE REAL_CHECKS REAL_TESTS
reject 'error: broken integration target')
grep -F 'FAIL units/first: cargo clippy --test integration* --all-features --locked -- -D warnings' "$work/out"
git restore --source="$good" --staged --worktree .

for bad in x 05 100000; do
  (HGL_AI_V3_TEST_SILENCE_SECONDS=$bad && export HGL_AI_V3_TEST_SILENCE_SECONDS && gate first) >"$work/out"
  grep -F 'is stopped after 300 s of silence' "$work/out"
done
(HGL_AI_V3_TEST_SILENCE_SECONDS=0 && export HGL_AI_V3_TEST_SILENCE_SECONDS && gate first) >"$work/out"
grep -F "no limit on a test's silence (HGL_AI_V3_TEST_SILENCE_SECONDS=0)" "$work/out"

# The release tests run from the pack, with the sources and the build away (#3712).
mkdir -p units/first/src units/first/tests contracts/first
echo '"read"' >contracts/first/one.json
printf '[package]\nname = "packed"\nversion = "0.1.0"\nedition = "2024"\n[workspace]\n' >units/first/Cargo.toml
echo 'fn main() {}' >units/first/src/main.rs
printf '%s\nunit = "first"\n[[step]]\nname = "compile"\nrun = "%s"\n' "$repo_line" \
  '\"$REAL_CARGO\" build --release --locked --tests --message-format=json' >units/first/recipe.toml
(cd units/first && "$REAL_CARGO" generate-lockfile --offline)
# One test, and the line of tests.toml that runs it.
packed() {
  printf 'use std::{fs::read, path::Path};\n#[test] fn reads() { %s }\n' "$1" >units/first/tests/reads.rs
  printf '%s\nunit = "first"\n[[step]]\nname = "reads"\nrun = "%s"\nparser = "cargo"\n' \
    "$repo_line" "$2" >units/first/tests.toml
  git add -A
}
embedded='let _ = (read("x"), Path::new("x")); assert!(include_str!("../../../contracts/first/one.json").contains("read"));'
packed "$embedded" tests/reads
gate --pack first >"$work/out" 2>&1 || { cat "$work/out"; exit 1; }
grep -x 'v3-gate: pass: units/first' "$work/out"
beside='let exe = std::env::current_exe().unwrap(); assert!(Path::new(&exe).parent().unwrap().with_file_name("bin").join("packed").is_file()); let _ = read("x");'
packed "$beside" tests/reads
gate --pack first >"$work/out" 2>&1 || { cat "$work/out"; exit 1; }
for faulty in 'read("../../contracts/first/one.json").unwrap(); let _ = Path::new("x");' \
  'read(Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml")).unwrap();' \
  'assert!(Path::new(env!("CARGO_BIN_EXE_packed")).is_file()); let _ = read("x");'; do
  # In a checkout it passes, as in every other step.
  packed "$faulty" tests/reads
  (cd units/first && "$REAL_CARGO" test --quiet --locked --test reads)
  reject 'v3-gate: FAIL units/first: test reads' --pack first
done
# What a failed test printed is at the end too, below the units that ended after it (#3753).
packed "$embedded"' println!("v3-gate: FAIL a test"); panic!("{}", "why ".repeat(9));' tests/reads
reject 'v3-gate: FAIL units/first: test reads' --pack first
said
grep -x '    v3-gate: FAIL a test' "$work/said"
grep -x '    why why why why why why why why why ' "$work/said"
(HGL_AI_V3_FAILED_BYTES=9 && export HGL_AI_V3_FAILED_BYTES &&
  reject 'v3-gate: FAIL units/first: test reads' --pack first)
grep -E '^v3-gate: units/first: its failed tests printed, the first 9 of [0-9]+ bytes \(HGL_AI_V3_FAILED_BYTES\):$' "$work/out"
grep -x '    ---- read' "$work/out"
(HGL_AI_V3_FAILED_BYTES=0 && export HGL_AI_V3_FAILED_BYTES &&
  reject 'v3-gate: FAIL units/first: test reads' --pack first)
if grep 'its failed tests printed' "$work/out"; then exit 1; fi
(HGL_AI_V3_FAILED_BYTES=x && export HGL_AI_V3_FAILED_BYTES &&
  reject 'v3-gate: FAIL units/first: test reads' --pack first)
grep -F 'HGL_AI_V3_FAILED_BYTES=x is not a number from 0 to 9999999: the default, 16384, is used' "$work/out"
# A second attempt of the packs keeps each unit's result too (#6719).
for unit in other rules; do
  mkdir -p "units/$unit/src" "units/$unit/tests"
  sed "s/\"packed\"/\"packed-$unit\"/" units/first/Cargo.toml >"units/$unit/Cargo.toml"
  cp units/first/src/main.rs "units/$unit/src/"
  echo '#[test] fn passes() {}' >"units/$unit/tests/reads.rs"
  for file in recipe.toml tests.toml; do sed "s/\"first\"/\"$unit\"/" "units/first/$file" >"units/$unit/$file"; done
  (cd "units/$unit" && "$REAL_CARGO" generate-lockfile --offline)
done
git rm -q --cached units/checks
echo /units/checks >>.gitignore
commit
attempt b6 reject 'v3-gate: FAIL units/first: test reads' --pack
grep -x 'v3-gate: units/other: pack' "$work/out"
attempt b6 reject 'v3-gate: FAIL units/first: test reads' --pack
skipped units/other
skipped units/rules
grep -F 'units/first: its tests failed in an earlier attempt of build b6' "$work/out"
if grep -E '^v3-gate: units/[a-z]*: pack$' "$work/out"; then exit 1; fi
said
grep -x '    v3-gate: FAIL a test' "$work/said"
packed "$embedded" tests/unit
reject 'v3-gate: FAIL units/first: tests.toml: reads: exit status: 127' --pack first
packed "$embedded" 'tests/reads --format=json'
reject 'v3-gate: FAIL units/first: tests.toml: reads: exit status: 101' --pack first
packed "$embedded" 'tests/reads nothing'
reject 'v3-gate: FAIL units/first: tests.toml: reads: ran no test' --pack first
git restore --source="$good" --staged --worktree .

# Repeated invocations share one Cargo manifest path.
sort -u "$LOG.runner" >"$work/manifests"
test "$(wc -l <"$work/manifests")" -eq 1
echo "v3 recipe proof passed"
