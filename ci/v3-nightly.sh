#!/bin/sh
# The nightly run of v3 (hgl-ai#6719): the integration tier and the release tests of a clean
# copy of main, by that copy's own ci/v3-gate.sh, and before them whether the units compile for
# musl, as the release builds them (hgl-ai#7125). It needs no build service and no hub of the
# fleet: a test starts the servers it uses. ci/v3-nightly.service and .timer start it.
#
# On a Mac it runs the integration tier alone, of the units whose unit.toml lists macos-arm64
# (hgl-ai#8238). ci/v3-nightly.plist starts it there, and ci/v3-nightly-check.plist tells.
#
#   sh ci/v3-nightly.sh DIR          the run
#   sh ci/v3-nightly.sh --tell DIR   tells of a failed run: gives its result to the command in
#                                    HGL_AI_NIGHTLY_TELL (ci/v3-nightly-failed.service)
#   sh ci/v3-nightly.sh --check DIR  tells so too, unless a run passed in the last 24 hours: also
#                                    where none ran or none has ended (ci/v3-nightly-check.plist)
#
# DIR is this program's own directory, by a path of letters, digits and / . _ -. It is made if
# absent, and one that holds anything else is refused. Keep the path short: tests make sockets
# below it. In it:
#   result      what the run found: the commit, each target, each failed test, the minutes
#   logs/STEP   the whole output of each step
#   src target tmp   the copy, the one Cargo target directory and the scratch files. The next
#               run removes them first, so each run compiles from nothing.
#
# The steps run one after another. Each runs once, and a failed one does not stop the next.
# Settings, from the environment:
#   HGL_AI_NIGHTLY_REPO   what to clone (default: `origin` of the checkout with this script)
#   HGL_AI_NIGHTLY_REF    the branch to test (default: main)
#   HGL_AI_NIGHTLY_JOBS   compile jobs, and test threads before the gate's share (default: 16)
#   HGL_AI_NIGHTLY_TELL   for --tell and --check: a shell command that reads the text on its stdin
# The tools of the integration tier must be on PATH, on Linux including systemd-run and claude.
# The musl step needs rustup and musl-gcc (musl-tools), and adds the Rust target itself.
# Exit 0: every target passed. 1: one failed or did not run. 2: a usage error, or another run
# has DIR.
set -u

usage() {
  printf 'v3-nightly: %s\n' "$*" >&2
  exit 2
}
tell=
case ${1:-} in --tell | --check) tell=$1; shift ;; esac
[ "$#" = 1 ] || usage "usage: sh ci/v3-nightly.sh [--tell | --check] DIR"
case $1 in
  '' | -* | *[!A-Za-z0-9/._-]*) usage "DIR: a path of letters, digits and / . _ -" ;;
  /*) dir=$1 ;;
  *) dir=$PWD/$1 ;;
esac
# Only a run that ended with 1 wrote the result that is there. Of a run that systemd watched it
# says how that ended, and a run that did not start has no exit status: the result is an older
# one. By hand neither is set, and the result that is there is told.
# launchd says nothing of a run that ended, so --check goes by the age of the result: a run
# removes the older one when it starts.
if [ -n "$tell" ]; then
  [ -n "${HGL_AI_NIGHTLY_TELL:-}" ] || usage "set HGL_AI_NIGHTLY_TELL"
  missing=
  if [ "$tell" = --check ]; then
    unset MONITOR_SERVICE_RESULT MONITOR_EXIT_STATUS
    if [ -z "$(find "$dir/result" -mmin -1440 2>/dev/null)" ]; then
      missing=1
    elif [ "$(head -n 1 "$dir/result")" = "v3 nightly: passed" ]; then
      exit 0
    fi
  fi
  {
    echo "The nightly run of v3 failed on $(uname -n)."
    echo
    ended=${MONITOR_EXIT_STATUS:-}
    [ -n "${MONITOR_SERVICE_RESULT:-}$ended" ] || ended=1
    if [ -n "$missing" ]; then
      echo "No run came to a result in the last 24 hours."
      echo "See: $dir.out and $dir/logs"
    elif [ -s "$dir/result" ] && [ "$ended" = 1 ]; then
      sed 's/^/    /' "$dir/result"
    else
      echo "It came to no result (${MONITOR_SERVICE_RESULT:-unknown}, status ${MONITOR_EXIT_STATUS:-unknown})."
      echo "See: journalctl --user -u v3-nightly.service"
    fi
  } | sh -c "$HGL_AI_NIGHTLY_TELL"
  exit
fi
jobs=${HGL_AI_NIGHTLY_JOBS:-16}
case $jobs in '' | 0* | *[!0-9]*) usage "HGL_AI_NIGHTLY_JOBS=$jobs is not a number of jobs" ;; esac
ref=${HGL_AI_NIGHTLY_REF:-main}
repo=${HGL_AI_NIGHTLY_REPO:-$(git -C "$(dirname "$0")" remote get-url origin)} ||
  usage "set HGL_AI_NIGHTLY_REPO: this script is in no checkout with an origin"

# The platform by its name in a unit.toml. Linux runs every unit.
platform=
case $(uname -s)/$(uname -m) in
  Linux/*) ;;
  Darwin/arm64) platform=macos-arm64 ;;
  *) usage "no nightly run for $(uname -s) on $(uname -m)" ;;
esac

# The run removes what is in DIR, so only a directory that it made itself will do.
if [ ! -f "$dir/.v3-nightly" ]; then
  mkdir -p "$dir" || usage "cannot make $dir"
  held=$(ls -A "$dir") || usage "cannot read $dir"
  [ -z "$held" ] || usage "$dir holds something else"
  : >"$dir/.v3-nightly" || usage "cannot write in $dir"
fi
exec 9>"$dir/.v3-nightly" || usage "cannot write in $dir"
# macOS has no flock, and its lockf takes a descriptor as well.
if [ -n "$platform" ]; then lockf -s -t 0 9; else flock -n 9; fi || usage "another run has $dir"

began=$(date +%s)
start=$(date '+%Y-%m-%d %H:%M %z')
commit='not known'
tmp=$dir/tmp
child=
bad=0
: >"$dir/result.new" || usage "cannot write in $dir"
rm -rf "$dir/src" "$dir/target" "$tmp" "$dir/logs" "$dir/result" || usage "cannot clear $dir"
mkdir "$dir/logs" "$tmp" || usage "cannot write in $dir"
: >"$tmp/targets"
: >"$tmp/failures"
: >"$tmp/minutes"

minutes() { echo $((($(date +%s) - $1 + 30) / 60)); }
# `finish`: writes the result, whole or not at all, and ends. It has passed only if each step
# said so and nothing else speaks against it.
finish() {
  trap '' HUP INT TERM
  # Each unit has a release test, and an integration run of one of the two kinds. A step that
  # named no target, or did not start, leaves a gap here. A Mac runs no release test.
  awk -v packs="${platform:-all}" '$1 ~ /^units\// { unit[$1] = 1; ran[$1, $2 == "hub" ? "integration" : $2] = 1 }
    END { for (u in unit) {
      if (!((u, "integration") in ran)) print u, "integration", "not-run"
      if (packs == "all" && !((u, "pack") in ran)) print u, "pack", "not-run"
    } }' "$tmp/targets" >"$tmp/gaps" && cat "$tmp/gaps" >>"$tmp/targets" || bad=1
  verdict=passed
  if [ "$bad" = 1 ] || [ -s "$tmp/failures" ] || [ ! -s "$tmp/targets" ] || grep -qv ' pass$' "$tmp/targets"; then
    verdict=FAILED
  fi
  {
    echo "v3 nightly: $verdict"
    echo "commit:  $commit ($ref)"
    echo "host:    $(uname -s) $(uname -m)"
    echo "started: $start"
    echo "minutes: $(minutes "$began")$(cat "$tmp/minutes")"
    echo
    # A target's line has the steps it did not pass.
    awk '{ if (!($1 in seen)) { seen[$1] = 1; order[++n] = $1 } }
      $3 != "pass" { why[$1] = why[$1] (why[$1] ? ", " : "") $2 ($3 == "fail" ? "" : " not run") }
      END { for (i = 1; i <= n; i++) print (order[i] in why ? "FAIL  " order[i] "  (" why[order[i]] ")" : "pass  " order[i]) }' \
      "$tmp/targets"
    if [ -s "$tmp/failures" ]; then
      echo
      echo "Failures:"
      sort -u "$tmp/failures"
      echo
      echo "The whole output: logs/ beside this file."
    fi
  } >"$dir/result.new" && mv "$dir/result.new" "$dir/result" || {
    echo "v3-nightly: cannot write $dir/result" >&2
    exit 1
  }
  cat "$dir/result"
  # With the status: in a trap a bare `exit` gives the one from before it.
  [ "$verdict" = passed ] || exit 1
  exit 0
}
# The gate runs beside this shell, so that a stop is answered at once.
stopped() {
  trap '' HUP INT TERM
  [ -z "$child" ] || { kill "$child" 2>/dev/null && wait "$child" 2>/dev/null; }
  [ -z "${step:-}" ] || judge "$step" 143
  echo "the run was stopped" >>"$tmp/failures"
  finish
}
trap stopped HUP INT TERM

# `judge STEP STATUS`: each target's result, from the gate's own end. A test's output can hold
# lines like the gate's, so nothing before the last `failed:` counts. A target has passed only
# if the gate reached its end, and named there all its targets as passed, or those that failed.
judge() {
  [ "$2" = 0 ] || bad=1
  LC_ALL=C awk -v step="$1" -v status="$2" -v targets="$tmp/targets" -v failures="$tmp/failures" '
    !gates && sub(/^v3-gate: gates: /, "") { gates = $0; next }
    /^v3-gate: failed:$/ { said = 1; n = 0; next }
    { said_last = $0 }
    said && /^  / { line[++n] = substr($0, 3) }
    END {
      count = split(gates, list, " ")
      if (list[1] == "nothing") count = 0
      for (i = 1; i <= count; i++) known[list[i]] = 1
      whole = status == 0 ? said_last == "v3-gate: pass: " gates : status == 1 && n > 0
      if (status == 0) n = 0
      for (i = 1; i <= n; i++) {
        goal = line[i]
        sub(/:.*/, "", goal)
        if (goal == "integration/landing") goal = "landing"
        if (goal in known) red[goal] = 1
        else whole = 0
        by[i] = goal
      }
      # The command of a target that named its failed tests says nothing more. They follow it.
      for (i = 1; i <= n; i++)
        if (index(line[i], ": test ") || line[i] ~ /signal/ || by[i + 1] != by[i] || !index(line[i + 1], ": test "))
          print step ": " line[i] >>failures
      if (!count) print step ": the gate named no target (status " status "): " said_last >>failures
      else if (!whole) print step ": the gate did not judge every target (status " status ")" >>failures
      for (i = 1; i <= count; i++)
        print list[i], step, (list[i] in red ? "fail" : whole ? "pass" : "not-run") >>targets
    }' "$dir/logs/$1" || {
    bad=1
    echo "$1: its output could not be judged" >>"$tmp/failures"
  }
}
# The commands of the steps. Each runs in the copy, in a shell of its own.
gate() { exec sh ci/v3-gate.sh "$@"; }
# One command in a process group of its own, so that a stop ends the compilers it started too.
apart() {
  check=
  trap '[ -z "$check" ] || { kill -- "-$check" || kill "$check"; wait "$check"; }; exit 143' HUP INT TERM
  setsid "$@" &
  check=$!
  wait "$check"
  status=$?
  trap - HUP INT TERM
  return "$status"
}
# These tests run outside the gate. Give judge the same report for their single target.
rehearsal() {
  goal=$1
  shift
  echo "v3-gate: gates: $goal"
  if apart "$@"; then
    echo "v3-gate: pass: $goal"
  else
    echo "v3-gate: failed:"
    echo "  $goal: $*"
    sed -n -e "s|^test \(.*\) \.\.\. FAILED$|  $goal: test \1|p" \
      -e "/^failures:$/,/^test result:/s|^    \([A-Za-z_][A-Za-z0-9_:]*\)$|  $goal: test \1|p" \
      <"$dir/logs/$step"
    exit 1
  fi
}
# Whether each unit that the release packs for x86_64 Linux compiles for musl, where libc has
# other types than in the regular builds. A unit that does not stops no other. It ends as the
# gate does, for `judge`. The target is added here and not in rust-toolchain.toml, by which
# every Mac would install it too.
musl() {
  target=x86_64-unknown-linux-musl
  goals=
  red=
  . ci/unit-platforms.sh
  for manifest in units/*/unit.toml; do
    goal=${manifest%/unit.toml}
    if names=$(platforms "$manifest"); then
      printf '%s\n' "$names" | grep -Fqx linux-x86_64 || continue
    else
      red="$red
  $goal: cannot read the platforms of its unit.toml"
    fi
    goals="$goals $goal"
  done
  echo "v3-gate: gates:$goals"
  lacks=
  command -v musl-gcc || lacks="
  missing tool musl-gcc, which the musl step needs"
  apart rustup target add "$target" || lacks="$lacks
  rustup cannot add the target $target"
  if [ -n "$lacks" ]; then
    printf 'v3-gate: failed:%s\n' "$lacks$red"
    exit 1
  fi
  # One directory for all units, so that what they share is checked once.
  export CC_x86_64_unknown_linux_musl=musl-gcc CARGO_TARGET_DIR="$dir/target/musl"
  for goal in $goals; do
    echo "v3-nightly: musl: $goal"
    apart cargo check --bins --locked --target "$target" --manifest-path "$goal/Cargo.toml" || red="$red
  $goal: does not compile for $target"
  done
  if [ -n "$red" ]; then
    printf 'v3-gate: failed:%s\n' "$red"
    exit 1
  fi
  echo "v3-gate: pass:$goals"
}
# `run STEP COMMAND...`: one step. It is not run again, whatever it says.
run() {
  step=$1
  shift
  since=$(date +%s)
  (cd "$dir/src" && "$@") >"$dir/logs/$step" 2>&1 </dev/null 9>&- &
  child=$!
  wait "$child"
  status=$?
  child=
  judge "$step" "$status"
  echo "v3-nightly: $step ended with status $status after $(minutes "$since") min"
  printf ', %s %s' "$step" "$(minutes "$since")" >>"$tmp/minutes"
  step=
}

if ! git clone --quiet --single-branch --branch "$ref" "$repo" "$dir/src" >"$dir/logs/clone" 2>&1 ||
  ! commit=$(git -C "$dir/src" rev-parse --verify HEAD); then
  commit='not known'
  echo "clone: cannot copy the branch $ref" >>"$tmp/failures"
  finish
fi
echo "v3-nightly: $commit"

# What a build or a caller's shell set for another tree has no place here.
unset HGL_AI_BUILD_ID HGL_AI_BUILD_DIR HGL_AI_STRUCTURE_BASE HGL_AI_CI RUSTUP_TOOLCHAIN \
  CARGO_BUILD_BUILD_DIR HGL_AI_V3_PLATFORM
# No debug information, as in the units' pack.sh: `install` packs in its integration tests, and
# `landing` builds programs with the dev profile.
export TMPDIR="$tmp" CARGO_TARGET_DIR="$dir/target" CARGO_BUILD_JOBS="$jobs" RUST_TEST_THREADS="$jobs" \
  CARGO_PROFILE_TEST_DEBUG=false CARGO_PROFILE_DEV_DEBUG=false CARGO_TERM_COLOR=never
# The gate builds the units offline. What cannot be fetched is named, and the tests run.
for lock in "$dir"/src/kit/Cargo.lock "$dir"/src/units/*/Cargo.lock "$dir"/src/integration/*/Cargo.lock; do
  [ -f "$lock" ] || continue
  cargo fetch --quiet --locked --manifest-path "${lock%lock}toml" >>"$dir/logs/fetch" 2>&1 </dev/null 9>&- &
  child=$!
  wait "$child" || {
    lock=${lock#"$dir/src/"}
    echo "fetch: ${lock%/*}: cannot fetch its packages" >>"$tmp/failures"
  }
  child=
done
if [ -n "$platform" ]; then
  export HGL_AI_V3_PLATFORM="$platform"
  run integration gate --integration
  run hub gate --integration --hub
  finish
fi
run musl musl
run integration gate --integration
run hub gate --integration --hub
run landing gate --integration --hub landing
run controller rehearsal integration/controller sh integration/controller/run.sh
# hgl-ai#3870: run the ignored real:: tests against the installed CLI and their local API.
# The tests require claude on PATH and fail if it is missing. No account is needed.
run claude rehearsal units/seat-claude cargo test --locked --manifest-path units/seat-claude/Cargo.toml \
  --features integration --test integration_seat -- --ignored real::
run pack gate --pack
finish
