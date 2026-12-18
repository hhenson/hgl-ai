#!/bin/sh
# The gate of a v3 change (hgl-ai#2382; hgl-ai#2379, section 3) until v3's own
# builder and tester gate it. The `v3` and `v3-hub` steps of recipes/hgl-ai.toml
# run it, for pull requests only. units/README.md states the rules it holds.
#
#   sh ci/v3-gate.sh [--hub]         the change, against its merge base
#   sh ci/v3-gate.sh [--hub] NAME    one target: `contracts`, `kit` or a unit
#
# --hub keeps to the units of ci/v3-hub-units.txt; without it they are left out.
# The base is the merge base with HGL_AI_STRUCTURE_BASE if set, else origin/main,
# then main, as for the `structure` step: a gate build gives a step no changed paths.
# Its two file checks, the lock rule and the contracts' files, are `hgl-ai-ci
# v3-locks` and `v3-contracts` (crates/ci/src/v3.rs), until hgl-ai#2389 moves them
# into units/checks. HGL_AI_CI names a built hgl-ai-ci to run in place of
# `cargo run -p hgl-ai-ci` (its tests set it).
# Exit 0: passed. 1: a check failed or the change is refused. 2: a usage error.
set -u

say() { printf 'v3-gate: %s\n' "$*"; }
usage() {
  printf 'v3-gate: %s\n' "$*" >&2
  exit 2
}

hub=0
name=
for arg in "$@"; do
  case $arg in
    --hub) hub=1 ;;
    -*) usage "unknown option $arg" ;;
    *)
      [ -z "$name" ] || usage "name one target at most"
      name=$arg
      ;;
  esac
done

root=$(git rev-parse --show-toplevel 2>/dev/null) || usage "not in a git checkout"
cd "$root" || exit 2
list=ci/v3-hub-units.txt
[ -f "$list" ] || usage "$list is missing"

failed=
fail() {
  printf 'v3-gate: FAIL %s\n' "$*" >&2
  failed="$failed
  $*"
}
# Stop if anything failed so far, naming each failure.
stop_on_failure() {
  if [ -n "$failed" ]; then
    printf 'v3-gate: failed:%s\n' "$failed" >&2
    exit 1
  fi
}
die() {
  fail "$@"
  stop_on_failure
}

# Each list the script reads is a file here, so that every command's status is
# checked: a failed read never becomes an empty list.
scratch=$(mktemp -d "${TMPDIR:-/tmp}/v3-gate.XXXXXX") || usage "cannot make a scratch directory"
trap 'rm -rf "$scratch"' EXIT
trap 'exit 2' HUP INT TERM
# grep's answer, 0 a match and 1 none; any other status stops the run.
matches() {
  grep "$@"
  status=$?
  [ "$status" -le 1 ] || die "grep $* failed ($status)"
  return "$status"
}
# NUL-separated paths from git's -z output, one a line. Git quotes a path with a
# quote, a backslash or a control character even with core.quotepath=false, and -z
# does not. A path with a newline cannot be one line: it is refused.
lines_of() {
  newlines=$(tr -cd '\n' <"$1" | wc -c) || die "cannot read $1"
  [ "$newlines" -eq 0 ] || die "a path holds a newline; rename it"
  tr '\0' '\n' <"$1" >"$2" || die "cannot read $1"
}
sorted() { sort -u "$1" >"$2" || die "cannot sort $1"; }
# A unit's directory name, as a named target takes it.
unit_name() {
  case $1 in
    '' | [!a-z0-9]* | *[!a-z0-9_-]*) return 1 ;;
  esac
}

matches -v '^#' "$list" >"$scratch/hub" || : # A list of comments only is empty.
listed() { matches -qxF "$1" "$scratch/hub"; }
# Whether this run gates a unit: --hub gates the listed units, no flag the rest.
in_run() {
  if listed "$1"; then [ "$hub" = 1 ]; else [ "$hub" = 0 ]; fi
}
step_of() { if listed "$1"; then echo v3-hub; else echo v3; fi; }
# The units of the tree, by their tracked files, into $scratch/units.
git ls-files -z units >"$scratch/files.z" || die "cannot list the tracked files of units/"
lines_of "$scratch/files.z" "$scratch/files"
sed -n 's|^units/\([^/]*\)/.*|\1|p' "$scratch/files" >"$scratch/names" || die "cannot read the units"
sorted "$scratch/names" "$scratch/units"
while IFS= read -r unit; do
  unit_name "$unit" || die "units/$unit: not a unit name ([a-z0-9][a-z0-9_-]*)"
done <"$scratch/units"
tree_units() { cat "$scratch/units"; }
# The area of each changed path on stdin: `units/<unit>`, `kit`, `contracts` or
# `other`. A function, since bash 3.2 (macOS sh) cannot parse `case` inside `$(...)`.
areas_of() {
  while IFS= read -r path; do
    case $path in
      units/*/*)
        unit=${path#units/}
        unit=${unit%%/*}
        unit_name "$unit" || die "units/$unit: not a unit name ([a-z0-9][a-z0-9_-]*)"
        echo "units/$unit"
        ;;
      kit/*) echo kit ;;
      contracts/*) echo contracts ;;
      *) echo other ;;
    esac
  done
}
# A builder job checks out its prepared base (main, or the projected train ahead of
# the change) and merges the head onto it as "Build merge of <head> onto <base>"
# (crates/build/src/exec/mod.rs). origin/main can be behind that base, so the
# merge's first parent is the base the change is judged against.
prepared_base() {
  subject=$(git log -1 --format=%s HEAD) || return 1
  case $subject in
    "Build merge of "*" onto "*) ;;
    *) return 1 ;;
  esac
  of=${subject#Build merge of }
  of=${of%% *}
  onto=${subject##* onto }
  first=$(git rev-parse --verify -q 'HEAD^1') || return 1
  second=$(git rev-parse --verify -q 'HEAD^2') || return 1
  case $of$onto in *[!0-9a-f]*) return 1 ;; esac
  [ "${#of}" -ge 7 ] && [ "${#onto}" -ge 7 ] || return 1
  case $first in "$onto"*) ;; *) return 1 ;; esac
  case $second in "$of"*) ;; *) return 1 ;; esac
  printf '%s\n' "$first"
}

ci() {
  if [ -n "${HGL_AI_CI:-}" ]; then
    "$HGL_AI_CI" "$@"
  else
    cargo run --quiet --locked -p hgl-ai-ci -- "$@"
  fi
}

contracts=0
kit=0
base=
: >"$scratch/selected"
# Once units/checks exists, it holds the change and lock rules, for every run.
checked=
[ ! -f units/checks/Cargo.toml ] || checked=1

if [ -n "$name" ]; then
  case $name in
    contracts | kit)
      [ "$hub" = 0 ] || usage "$name is gated by the v3 step, without --hub"
      if [ "$name" = kit ]; then
        [ -f kit/Cargo.toml ] || usage "no kit (no kit/Cargo.toml)"
        kit=1
      else
        [ -d contracts ] || usage "no contracts/ in this tree"
        contracts=1
      fi
      ;;
    *)
      unit_name "$name" || usage "no target $name"
      [ -f "units/$name/Cargo.toml" ] || usage "no unit units/$name (no Cargo.toml)"
      in_run "$name" || usage "units/$name is gated by the $(step_of "$name") step"
      echo "$name" >"$scratch/selected"
      ;;
  esac
  say "target $name; the change rule is not judged for a named target"
else
  if [ -z "${HGL_AI_STRUCTURE_BASE:-}" ] && prepared=$(prepared_base); then
    base=$prepared
    say "the builder's merge: judged against its first parent"
  else
    if [ -n "${HGL_AI_STRUCTURE_BASE:-}" ]; then
      base=$(git merge-base HEAD "$HGL_AI_STRUCTURE_BASE" 2>/dev/null)
    else
      base=$(git merge-base HEAD origin/main 2>/dev/null || git merge-base HEAD main 2>/dev/null)
    fi
  fi
  [ -n "$base" ] || usage "no merge base with ${HGL_AI_STRUCTURE_BASE:-origin/main or main}; name a target"
  git diff --name-only -z --no-renames "$base" HEAD >"$scratch/changed.z" ||
    usage "cannot compare HEAD with $base"
  lines_of "$scratch/changed.z" "$scratch/changed"
  if [ ! -s "$scratch/changed" ]; then
    say "nothing changed against $base"
    exit 0
  fi
  areas_of <"$scratch/changed" >"$scratch/areas.all"
  sorted "$scratch/areas.all" "$scratch/areas"
  areas=$(cat "$scratch/areas") || die "cannot read the areas"
  say "base $base; the change touches: $(echo $areas)"
  added=0
  all=0
  # The script's absence at the base is read, never inferred from a failed read.
  at_base=$(git ls-tree --name-only "$base" -- ci/v3-gate.sh) || die "cannot read the tree of $base"
  if [ -z "$at_base" ]; then
    say "the change adds the gate script: the change rule does not apply; every target is gated"
    added=1
    all=1
  elif matches -q '^ci/v3-' "$scratch/changed"; then
    say "the change edits the gate's list or script: every target is gated"
    all=1
  fi
  # The arguments are parsed: they now hold the areas, which hold no glob characters.
  # shellcheck disable=SC2086
  set -- $areas
  if [ -z "$checked" ] && [ "$added" = 0 ] && [ "$#" -gt 1 ]; then
    # The one stated exception: the kit's dependency files, with each unit's lock file.
    if matches -Eqx 'kit/Cargo\.(toml|lock)' "$scratch/changed" &&
      ! matches -Evqx 'kit/Cargo\.(toml|lock)|units/[^/]+/Cargo\.lock' "$scratch/changed"; then
      say "a change to the kit's dependencies, with the units' lock files"
    else
      fail "refused: a v3 change touches one of one unit, the kit, the contracts or the rest; this one touches $(echo $areas)"
    fi
  fi
  if [ "$all" = 1 ]; then
    contracts=1
    kit=1
    tree_units >"$scratch/selected" || die "cannot read the units"
  else
    for area in $areas; do
      case $area in
        contracts) contracts=1 ;;
        kit)
          kit=1
          tree_units >"$scratch/selected" || die "cannot read the units"
          ;;
        units/*)
          unit=${area#units/}
          if matches -qxF "$unit" "$scratch/units"; then
            echo "$unit" >>"$scratch/selected"
          else
            say "$area: removed; nothing to build"
          fi
          ;;
      esac
    done
  fi
  if [ "$contracts" = 1 ] && [ ! -d contracts ]; then
    say "contracts: none in this tree"
    contracts=0
  fi
fi
sorted "$scratch/selected" "$scratch/selected.sorted"
units=$(cat "$scratch/selected.sorted") || die "cannot read the selected units"

if [ "$kit" = 1 ] && [ ! -f kit/Cargo.toml ]; then
  if [ -d kit ]; then fail "kit: no Cargo.toml"; else say "kit: none in this tree"; fi
  kit=0
fi
# What this run gates, and what it leaves to the other step, by name.
if [ "$hub" = 1 ]; then
  [ "$contracts" = 0 ] || say "contracts: gated by the v3 step"
  [ "$kit" = 0 ] || say "kit: gated by the v3 step; here each hub unit builds against it"
  contracts=0
  kit=0
fi
gated=
for unit in $units; do
  if ! in_run "$unit"; then
    say "units/$unit: gated by the $(step_of "$unit") step"
  elif [ ! -f "units/$unit/Cargo.toml" ]; then
    # Without its own manifest, cargo would find the root workspace and build v2.
    fail "units/$unit: no Cargo.toml"
  else
    gated="$gated $unit"
  fi
done
targets=
[ "$contracts" = 0 ] || targets="$targets contracts"
[ "$kit" = 0 ] || targets="$targets kit"
for unit in $gated; do targets="$targets units/$unit"; done
say "gates:${targets:- nothing}"

# A tool that a test needs and the builder lacks fails by name.
tools=
[ -z "$targets" ] && [ -z "$checked" ] || tools=cargo
[ "$kit" = 0 ] && [ -z "$gated" ] || tools="$tools nats-server"
[ "$hub" = 0 ] || [ -z "$gated" ] || tools="$tools forgejo node npm"
for tool in $tools; do
  command -v "$tool" >/dev/null 2>&1 || fail "missing tool $tool, which the v3 targets need"
done
stop_on_failure

# Rule 3: a lock file takes third-party packages only at the root lock's versions.
if [ -n "$checked" ]; then
  # A named target has no base and no change to judge; its units are still checked.
  if [ -n "$base" ]; then
    say "units/checks: change"
    cargo run --quiet --locked --manifest-path units/checks/Cargo.toml -- change --base "$base" ||
      fail "units/checks: change"
    # A refused change builds nothing, as with the script's own change rule.
    stop_on_failure
  fi
  say "units/checks: units"
  cargo run --quiet --locked --manifest-path units/checks/Cargo.toml -- units ||
    fail "units/checks: units"
else
  locks=
  [ "$kit" = 0 ] || locks=" kit/Cargo.lock"
  for unit in $gated; do locks="$locks units/$unit/Cargo.lock"; done
  if [ -n "$locks" ]; then
    say "lock files:$locks"
    # shellcheck disable=SC2086 # Paths under kit/ and units/ hold no spaces.
    ci v3-locks --root "$root" $locks || fail "lock files"
  fi
fi

run() {
  dir=$1
  shift
  say "$dir: $*"
  (cd "$dir" && "$@") || fail "$dir: $*"
}
gate() {
  run "$1" cargo fmt --check
  run "$1" cargo clippy --all-targets --locked -- -D warnings
  run "$1" cargo test --locked
  run "$1" cargo test --locked --features integration
}

if [ "$contracts" = 1 ]; then
  if [ -f kit/tests/contracts.rs ]; then
    run kit cargo test --locked --test contracts
  else
    say "contracts: each schema and example parses; each contract has ok and bad examples"
    ci v3-contracts --root "$root" || fail "contracts"
  fi
fi
[ "$kit" = 0 ] || gate kit
for unit in $gated; do gate "units/$unit"; done

stop_on_failure
say "pass:${targets:- nothing to gate}"
