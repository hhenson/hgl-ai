#!/bin/sh
# The proof of ci/v3-nightly.sh, with a stub gate in a repository of its own. Run from the
# repository root: sh ci/v3-nightly-test.sh
set -eu
root=$(pwd)
# The nightly takes an absolute path of these characters; a task's TMPDIR may hold others.
tmp=${TMPDIR:-/tmp}
case $tmp in [!/]* | *[!A-Za-z0-9/._-]*) tmp=/tmp ;; esac
work=$(mktemp -d "$tmp/v3-nightly.XXXXXX")
trap 'rm -rf "$work"' EXIT
export GATE_LOG="$work/calls" GATE="$work/gate" MEET="$work/meet"
mkdir -p "$work/repo/ci" "$GATE"
cd "$work/repo"
git init -q -b main
git config user.name fixture
git config user.email fixture@example.invalid
# The stub says what the file of its options holds, and ends with that file's last line.
cat >ci/v3-gate.sh <<'STUB'
echo "$*${HGL_AI_V3_PLATFORM:+ for $HGL_AI_V3_PLATFORM} debug=$CARGO_PROFILE_TEST_DEBUG target=${CARGO_TARGET_DIR##*/} id=${HGL_AI_BUILD_ID:-none}" >>"$GATE_LOG"
file=$GATE/$(echo "$*" | tr -d ' ')
sed '$d' "$file"
status=$(tail -n 1 "$file")
[ "$status" != wait ] || { echo ready >"$MEET"; exec cat "$MEET.never"; }
exit "$status"
STUB
# Two locked packages, and a Cargo that only says what it is to fetch or to check. The units a
# and b are for x86_64 Linux, and mac is not.
mkdir -p units/a units/b units/mac kit "$work/bin" integration/controller
cat >integration/controller/run.sh <<'STUB'
echo "controller debug=$CARGO_PROFILE_TEST_DEBUG target=${CARGO_TARGET_DIR##*/} id=${HGL_AI_BUILD_ID:-none}" >>"$GATE_LOG"
[ -z "${NO_CONTROLLER:-}" ] || { echo 'test roll ... FAILED'; exit 1; }
STUB
touch units/a/Cargo.lock kit/Cargo.lock
cp "$root/ci/unit-platforms.sh" ci/
echo 'platforms = ["linux-x86_64", "macos-arm64"]' >units/a/unit.toml
echo 'platforms = ["linux-x86_64"]' >units/b/unit.toml
echo 'platforms = ["macos-arm64"] # not "linux-x86_64"' >units/mac/unit.toml
cat >"$work/bin/cargo" <<'STUB'
#!/bin/sh
if [ "$1" = test ]; then
  echo "$* debug=$CARGO_PROFILE_TEST_DEBUG target=${CARGO_TARGET_DIR##*/} id=${HGL_AI_BUILD_ID:-none}" >>"$GATE_LOG"
  PATH="$work/bin" command -v claude >/dev/null || { echo 'test real::cli ... FAILED'; exit 1; }
  exit 0
fi
if [ "$1" = check ]; then
  echo "$* cc=$CC_x86_64_unknown_linux_musl target=${CARGO_TARGET_DIR#"$work/dir/"}" >>"$MUSL_LOG"
  # It starts a compiler, and both stay.
  [ -z "${HOLDS:-}" ] || { cat "$MEET.never" >"$MEET.compiler" & echo ready >"$MEET"; wait; }
  for bad in ${NO_MUSL:-}; do [ "${*##* }" != "$bad/Cargo.toml" ] || exit 101; done
  exit 0
fi
echo "${*##*/src/}" >>"$FETCH_LOG"
[ "${*##*/src/}" != "${NO_FETCH:-}" ]
STUB
cat >"$work/bin/rustup" <<'STUB'
#!/bin/sh
echo "rustup $*" >>"$MUSL_LOG"
[ -z "${NO_TARGET:-}" ]
STUB
# A host of either kind. lockf is that of macOS, with the lock of this host.
cat >"$work/bin/uname" <<'STUB'
#!/bin/sh
case $1 in
  -s) echo "${HOST_OS:-Linux}" ;;
  -m) echo "${HOST_ARCH:-x86_64}" ;;
  *) echo fixture-host ;;
esac
STUB
cat >"$work/bin/lockf" <<'STUB'
#!/bin/sh
[ "$*" = "-s -t 0 9" ] || exit 64
exec flock -n 9
STUB
chmod +x "$work/bin/uname" "$work/bin/lockf"
printf '#!/bin/sh\n' >"$work/bin/musl-gcc"
printf '#!/bin/sh\n' >"$work/bin/claude"
chmod +x "$work/bin/claude"
chmod +x "$work/bin/cargo" "$work/bin/rustup" "$work/bin/musl-gcc"
export PATH="$work/bin:$PATH" FETCH_LOG="$work/fetched" MUSL_LOG="$work/checked" work
git add -A
git commit -qm fixture
commit=$(git rev-parse HEAD)
export HGL_AI_NIGHTLY_REPO="$work/repo" HGL_AI_BUILD_ID=another

passes() {
  printf 'v3-gate: gates: units/a units/b units/seat-claude\nv3-gate: pass: units/a units/b units/seat-claude\n0\n' >"$GATE/--integration"
  printf 'v3-gate: gates: units/hub\nv3-gate: pass: units/hub\n0\n' >"$GATE/--integration--hub"
  printf 'v3-gate: gates: landing\nv3-gate: pass: landing\n0\n' >"$GATE/--integration--hublanding"
  printf 'v3-gate: gates: units/a units/b units/hub units/seat-claude\nv3-gate: pass: units/a units/b units/hub units/seat-claude\n0\n' >"$GATE/--pack"
}
# `night STATUS`: one run, which must end so.
night() {
  : >"$GATE_LOG"
  : >"$MUSL_LOG"
  status=0
  sh "$root/ci/v3-nightly.sh" "$work/dir" >"$work/out" 2>&1 || status=$?
  [ "$status" = "$1" ] || { echo "status $status, not $1"; cat "$work/out"; exit 1; }
}
has() { grep -Fx -- "$1" "$work/dir/result" || { cat "$work/dir/result"; exit 1; }; }

passes
night 0
has 'v3 nightly: passed'
has "commit:  $commit (main)"
has 'host:    Linux x86_64'
grep -Ex 'minutes: [0-9]+, musl [0-9]+, integration [0-9]+, hub [0-9]+, landing [0-9]+, controller [0-9]+, claude [0-9]+, pack [0-9]+' "$work/dir/result"
printf 'kit/Cargo.toml\nunits/a/Cargo.toml\n' | cmp - "$FETCH_LOG"
for target in units/a units/b units/hub landing integration/controller units/seat-claude; do has "pass  $target"; done
if grep Failures "$work/dir/result"; then exit 1; fi
# One target directory for all steps, no debug information, and nothing of another build.
sed 's/^\(.*\)$/\1 debug=false target=target id=none/' >"$work/wanted" <<'CALLS'
--integration
--integration --hub
--integration --hub landing
controller
test --locked --manifest-path units/seat-claude/Cargo.toml --features integration --test integration_seat -- --ignored real::
--pack
CALLS
cmp "$work/wanted" "$GATE_LOG"
# The two rehearsals fail independently, and the pack still runs. Hide even a host's CLI.
mv "$work/bin/claude" "$work/cli"
(NO_CONTROLLER=1 && export NO_CONTROLLER && night 1)
mv "$work/cli" "$work/bin/claude"
has 'FAIL  integration/controller  (controller)'
has 'controller: integration/controller: test roll'
has 'FAIL  units/seat-claude  (claude)'
has 'claude: units/seat-claude: test real::cli'
cmp "$work/wanted" "$GATE_LOG"
# The musl step adds the target, then checks each unit for x86_64 Linux and no other.
cat >"$work/wanted" <<'CALLS'
rustup target add x86_64-unknown-linux-musl
check --bins --locked --target x86_64-unknown-linux-musl --manifest-path units/a/Cargo.toml cc=musl-gcc target=target/musl
check --bins --locked --target x86_64-unknown-linux-musl --manifest-path units/b/Cargo.toml cc=musl-gcc target=target/musl
CALLS
cmp "$work/wanted" "$MUSL_LOG"

# Each unit that does not compile for musl is named, and the other steps run.
(NO_MUSL="units/a units/b" && export NO_MUSL && night 1)
has 'FAIL  units/a  (musl)'
has 'FAIL  units/b  (musl)'
has 'pass  units/hub'
has 'musl: units/a: does not compile for x86_64-unknown-linux-musl'
has 'musl: units/b: does not compile for x86_64-unknown-linux-musl'
test "$(wc -l <"$GATE_LOG")" -eq 6
(NO_MUSL=units/a && export NO_MUSL && night 1)
has 'FAIL  units/a  (musl)'
has 'pass  units/b'
# Without the target no unit is checked, and none has passed.
(NO_TARGET=1 && export NO_TARGET && night 1)
has 'FAIL  units/a  (musl not run)'
has 'musl: rustup cannot add the target x86_64-unknown-linux-musl'
test "$(wc -l <"$MUSL_LOG")" -eq 1

# A failed step runs once and stops no other. Only the gate's own end counts: what a test
# printed before it does not.
cat >"$GATE/--integration" <<'SAID'
v3-gate: gates: units/a units/b
v3-gate: failed:
  units/b: test printed_by_a_test
v3-gate: failed:
  units/a: /path/v3-recipe a integration.toml
  units/a: test deep::red
  units/a: tests.toml: other: exit status: 3
  units/a: tests.toml: third: signal: 9 (SIGKILL)
  units/a: test deep::red
1
SAID
printf 'v3-gate: gates: landing\nv3-gate: failed:\n  integration/landing: test lands\n1\n' >"$GATE/--integration--hublanding"
echo old >"$work/dir/src/left"
night 1
has 'v3 nightly: FAILED'
has 'FAIL  units/a  (integration)'
has 'pass  units/b'
has 'FAIL  landing  (landing)'
has 'integration: units/a: test deep::red'
has 'integration: units/a: tests.toml: other: exit status: 3'
has 'integration: units/a: tests.toml: third: signal: 9 (SIGKILL)'
# `--tell` gives this result to the command. A run that wrote none is not told by an older one.
export HGL_AI_NIGHTLY_TELL='cat >"$TOLD"' TOLD="$work/told"
sh "$root/ci/v3-nightly.sh" --tell "$work/dir"
grep -Fx '    integration: units/a: test deep::red' "$TOLD"
MONITOR_SERVICE_RESULT=exit-code MONITOR_EXIT_STATUS=2 sh "$root/ci/v3-nightly.sh" --tell "$work/dir"
grep -Fx 'It came to no result (exit-code, status 2).' "$TOLD"
if grep deep::red "$TOLD"; then exit 1; fi
MONITOR_SERVICE_RESULT=exit-code MONITOR_EXIT_STATUS=1 sh "$root/ci/v3-nightly.sh" --tell "$work/dir"
grep -Fx '    integration: units/a: test deep::red' "$TOLD"
# A run that systemd could not start has no exit status. Nothing of the older result is told.
MONITOR_SERVICE_RESULT=resources sh "$root/ci/v3-nightly.sh" --tell "$work/dir"
cat >"$work/wanted" <<SAID
The nightly run of v3 failed on $(uname -n).

It came to no result (resources, status unknown).
See: journalctl --user -u v3-nightly.service
SAID
cmp "$work/wanted" "$TOLD"
# A command that fails is no success.
if HGL_AI_NIGHTLY_TELL='cat >/dev/null; exit 3' sh "$root/ci/v3-nightly.sh" --tell "$work/dir"; then exit 1; fi
if grep -e printed_by_a_test -e v3-recipe "$work/dir/result"; then exit 1; fi
test "$(wc -l <"$GATE_LOG")" -eq 6
test ! -e "$work/dir/src/left"

# A gate that breaks off, says no end, or fails before its targets proves none of them.
passes
printf 'v3-gate: gates: units/a units/b\nv3-gate: units/a: ends\n0\n' >"$GATE/--integration"
printf 'v3-gate: gates: units/hub\nv3-gate: failed:\n  missing tool forgejo, which the v3 targets need\n1\n' >"$GATE/--integration--hub"
printf 'cannot run rustc\n2\n' >"$GATE/--pack"
night 1
has 'FAIL  units/a  (integration not run, pack not run)'
has 'FAIL  units/hub  (hub not run, pack not run)'
has 'hub: missing tool forgejo, which the v3 targets need'
has 'pack: the gate named no target (status 2): cannot run rustc'

# A pass counts for the targets that it names, and those must be all.
passes
printf 'v3-gate: gates: units/a units/b\nv3-gate: pass: units/a\n0\n' >"$GATE/--integration"
night 1
has 'FAIL  units/b  (integration not run)'
# A target list with a gap: the packs passed, and no integration run named units/b.
passes
printf 'v3-gate: gates: units/a\nv3-gate: pass: units/a\n0\n' >"$GATE/--integration"
night 1
has 'pass  units/a'
has 'FAIL  units/b  (integration not run)'
# A result that cannot be worked out is no pass.
passes
cat >"$work/bin/awk" <<'STUB'
#!/bin/sh
case "$*" in *step=hub*) exit 2 ;; esac
exec "$REAL_AWK" "$@"
STUB
chmod +x "$work/bin/awk"
(REAL_AWK=$(PATH=${PATH#*:} command -v awk) && export REAL_AWK && night 1)
rm "$work/bin/awk"
has 'hub: its output could not be judged'
# Packages that cannot be fetched are named, and the tests run.
(NO_FETCH=units/a/Cargo.toml && export NO_FETCH && night 1)
has 'fetch: units/a: cannot fetch its packages'
has 'pass  units/a'

# A stop, as systemd's time limit gives it, still leaves a result.
passes
mkfifo "$MEET" "$MEET.never"
printf 'v3-gate: gates: units/hub\nwait\n' >"$GATE/--integration--hub"
sh "$root/ci/v3-nightly.sh" "$work/dir" >"$work/out" 2>&1 &
night=$!
read -r _ <"$MEET"
# The directory has one run at a time.
if sh "$root/ci/v3-nightly.sh" "$work/dir" >"$work/second" 2>&1; then exit 1; fi
grep -F "another run has $work/dir" "$work/second"
kill "$night"
status=0
wait "$night" || status=$?
test "$status" -eq 1
has 'FAIL  units/a  (pack not run)'
has 'FAIL  units/hub  (hub not run, pack not run)'
has 'the run was stopped'

# A stop in the musl step ends the compilers that Cargo started too. The reader ends with the
# last of them.
passes
mkfifo "$MEET.compiler"
timeout 60 cat "$MEET.compiler" &
reader=$!
HOLDS=1 sh "$root/ci/v3-nightly.sh" "$work/dir" >"$work/out" 2>&1 &
night=$!
read -r _ <"$MEET"
kill "$night"
status=0
wait "$night" || status=$?
test "$status" -eq 1
wait "$reader"
has 'the run was stopped'

# A Mac runs the integration tier of its units, and nothing else. No release test is missed.
mac() {
  (HOST_OS=Darwin HOST_ARCH=arm64 && export HOST_OS HOST_ARCH && "$@")
}
passes
mac night 0
has 'v3 nightly: passed'
has 'host:    Darwin arm64'
grep -Ex 'minutes: [0-9]+, integration [0-9]+, hub [0-9]+' "$work/dir/result"
for target in units/a units/b units/hub; do has "pass  $target"; done
cat >"$work/wanted" <<'CALLS'
--integration for macos-arm64 debug=false target=target id=none
--integration --hub for macos-arm64 debug=false target=target id=none
CALLS
cmp "$work/wanted" "$GATE_LOG"
test ! -s "$MUSL_LOG"
(HOST_OS=Darwin && export HOST_OS && night 2)
grep -F 'no nightly run for Darwin on x86_64' "$work/out"
# `--check` says nothing of a pass of the last day. It tells of a failed run, of an old one and
# of none, and ends as the command does.
check() { rm -f "$TOLD"; sh "$root/ci/v3-nightly.sh" --check "$work/dir"; }
check
test ! -e "$TOLD"
touch -t 202601010000 "$work/dir/result"
check
grep -Fx 'No run came to a result in the last 24 hours.' "$TOLD"
if HGL_AI_NIGHTLY_TELL='cat >/dev/null; exit 3' sh "$root/ci/v3-nightly.sh" --check "$work/dir"; then exit 1; fi
rm "$work/dir/result"
check
grep -Fx 'No run came to a result in the last 24 hours.' "$TOLD"
printf 'v3-gate: gates: units/a\nv3-gate: failed:\n  units/a: test deep::red\n1\n' >"$GATE/--integration"
mac night 1
has 'FAIL  units/a  (integration)'
check
grep -Fx '    integration: units/a: test deep::red' "$TOLD"

# No copy, no pass. A directory of something else is left alone.
passes
(HGL_AI_NIGHTLY_REF=absent && export HGL_AI_NIGHTLY_REF && night 1)
has 'clone: cannot copy the branch absent'
mkdir -p "$work/other/src"
status=0
sh "$root/ci/v3-nightly.sh" "$work/other" >"$work/out" 2>&1 || status=$?
test "$status" -eq 2
test -d "$work/other/src"
# Nor is one whose content cannot be listed taken for empty. Root can list it.
chmod 300 "$work/other"
status=0
sh "$root/ci/v3-nightly.sh" "$work/other" >"$work/out" 2>&1 || status=$?
chmod 700 "$work/other"
test "$status" -eq 2
test -d "$work/other/src"
test ! -e "$work/other/.v3-nightly"
echo "v3 nightly proof passed"
