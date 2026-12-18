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

listed() { grep -v '^#' "$list" | grep -qxF "$1"; }
# Whether this run gates a unit: --hub gates the listed units, no flag the rest.
in_run() {
  if listed "$1"; then [ "$hub" = 1 ]; else [ "$hub" = 0 ]; fi
}
step_of() { if listed "$1"; then echo v3-hub; else echo v3; fi; }
# The units of the tree, by their tracked files.
tree_units() { git ls-files units | sed -n 's|^units/\([^/]*\)/.*|\1|p' | sort -u; }
# The area of each changed path on stdin: `units/<unit>`, `kit`, `contracts` or
# `other`. A function, since bash 3.2 (macOS sh) cannot parse `case` inside `$(...)`.
areas_of() {
  while IFS= read -r path; do
    case $path in
      units/*/*)
        unit=${path#units/}
        echo "units/${unit%%/*}"
        ;;
      kit/*) echo kit ;;
      contracts/*) echo contracts ;;
      *) echo other ;;
    esac
  done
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
units=
base=
# Once units/checks exists, it holds the change and lock rules, for every run.
checked=
[ ! -f units/checks/Cargo.toml ] || checked=1

if [ -n "$name" ]; then
  case $name in
    contracts | kit)
      [ "$hub" = 0 ] || usage "$name is gated by the v3 step, without --hub"
      if [ "$name" = kit ]; then kit=1; else contracts=1; fi
      ;;
    *)
      printf '%s\n' "$name" | grep -qx '[a-z0-9][a-z0-9_-]*' || usage "no target $name"
      [ -f "units/$name/Cargo.toml" ] || usage "no unit units/$name (no Cargo.toml)"
      in_run "$name" || usage "units/$name is gated by the $(step_of "$name") step"
      units=$name
      ;;
  esac
  say "target $name; the change rule is not judged for a named target"
else
  if [ -n "${HGL_AI_STRUCTURE_BASE:-}" ]; then
    base=$(git merge-base HEAD "$HGL_AI_STRUCTURE_BASE" 2>/dev/null)
  else
    base=$(git merge-base HEAD origin/main 2>/dev/null || git merge-base HEAD main 2>/dev/null)
  fi
  [ -n "$base" ] || usage "no merge base with ${HGL_AI_STRUCTURE_BASE:-origin/main or main}; name a target"
  changes=$(git -c core.quotepath=false diff --name-only --no-renames "$base" HEAD) ||
    usage "cannot compare HEAD with $base"
  if [ -z "$changes" ]; then
    say "nothing changed against $base"
    exit 0
  fi
  areas=$(printf '%s\n' "$changes" | areas_of | sort -u)
  say "base $base; the change touches: $(echo $areas)"
  added=0
  all=0
  if ! git cat-file -e "$base:ci/v3-gate.sh" 2>/dev/null; then
    say "the change adds the gate script: the change rule does not apply; every target is gated"
    added=1
    all=1
  elif printf '%s\n' "$changes" | grep -q '^ci/v3-'; then
    say "the change edits the gate's list or script: every target is gated"
    all=1
  fi
  if [ -z "$checked" ] && [ "$added" = 0 ] && [ "$(printf '%s\n' "$areas" | grep -c .)" -gt 1 ]; then
    # The one stated exception: the kit's dependencies, with each unit's lock file.
    if printf '%s\n' "$changes" | grep -Eqx 'kit/Cargo\.(toml|lock)' &&
      ! printf '%s\n' "$changes" | grep -Evq '^kit/|^units/[^/]+/Cargo\.lock$'; then
      say "a change to the kit's dependencies, with the units' lock files"
    else
      fail "refused: a v3 change touches one of one unit, the kit, the contracts or the rest; this one touches $(echo $areas)"
    fi
  fi
  if [ "$all" = 1 ]; then
    contracts=1
    kit=1
    units=$(tree_units)
  else
    for area in $areas; do
      case $area in
        contracts) contracts=1 ;;
        kit)
          kit=1
          units=$(tree_units)
          ;;
        units/*)
          unit=${area#units/}
          if tree_units | grep -qxF "$unit"; then
            units="$units
$unit"
          else
            say "$area: removed; nothing to build"
          fi
          ;;
      esac
    done
  fi
  units=$(printf '%s\n' "$units" | grep . | sort -u)
fi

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
  if in_run "$unit"; then
    gated="$gated $unit"
  else
    say "units/$unit: gated by the $(step_of "$unit") step"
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
