#!/bin/sh
# The gate of a v3 change (hgl-ai#2382; hgl-ai#2379, section 3) until v3's own
# builder and tester gate it. The `v3` and `v3-hub` steps of recipes/hgl-ai.toml
# run it, for pull requests only: format, clippy, also of the integration tests, and the
# unit tier. The nightly and the
# release run the integration tier, by the steps `v3-integration`, `v3-hub-integration`
# and `v3-landing-integration` (hgl-ai#3362). units/README.md states the rules it holds.
#
#   sh ci/v3-gate.sh [--hub]         the change, against its merge base
#   sh ci/v3-gate.sh [--hub] NAME    one target: `contracts`, `kit` or a unit
#   sh ci/v3-gate.sh --integration [--hub] [NAME]
#                                    the integration tier of the kit and every unit, or
#                                    of one. It judges no change and needs no base.
#   sh ci/v3-gate.sh --integration --hub landing
#                                    the real lander with the real receiver (hgl-ai#3358)
#   sh ci/v3-gate.sh --hub landing   format and shell syntax of that test, which no unit holds
#   sh ci/v3-gate.sh --pack [NAME]   the release tests of every unit, or of one, from its pack
#                                    and with no checkout, as v3's tester runs them
#                                    (ci/v3-pack.rs, hgl-ai#3712). It judges no change.
#   sh ci/v3-gate-test.sh            fixture proof for unit recipes
#
# --hub keeps to the units of ci/v3-hub-units.txt; without it they are left out.
# The base is the merge base with HGL_AI_STRUCTURE_BASE if set, else with origin/main;
# a gate build gives a step no changed paths. Without a readable origin/main the run
# stops: a checkout with no remote sets HGL_AI_STRUCTURE_BASE=main.
# Where units/checks exists it holds every rule that reads files: `change`, `contracts`
# (the contracts' files, and against the base what a contract may not lose), `units`
# (with the lock rule) and `literals` (hgl-ai#2389, #2438). Until then the lock rule
# and the contracts' files are `hgl-ai-ci v3-locks` and `v3-contracts`
# (crates/ci/src/v3.rs). HGL_AI_CI names a built hgl-ai-ci to run in place of
# `cargo run -p hgl-ai-ci` (its tests set it).
# In a build (HGL_AI_BUILD_ID and HGL_AI_BUILD_DIR), a second attempt runs only the
# targets that have not passed (hgl-ai#3322); the file checks run every time. In the
# integration tier and in --pack it does not run a target again whose failed tests the first
# attempt named: it states them again and fails (hgl-ai#6719).
# Targets run side by side, HGL_AI_V3_AT_ONCE of them (default 4; 1 is one by one). Each has
# its own CARGO_TARGET_DIR, v3-targets/<target> in the caller's, since two units may build a
# program of one name (hgl-ai#3504). They share one CARGO_BUILD_BUILD_DIR, so nothing is
# compiled twice, their builds take turns and their tests overlap, each with
# HGL_AI_V3_TEST_SHARE percent (default 50) of RUST_TEST_THREADS. Each target's output is
# printed whole when it ends. The units' release builds are at optimisation level
# HGL_AI_V3_RELEASE_OPT (0 to 3, default 0): the gate proves that they build, and runs none.
# A test program that writes nothing for HGL_AI_V3_TEST_SILENCE_SECONDS (default 300, 0 for
# no limit) is stopped by ci/v3-silence.rs. That fails its unit, by the test that was
# running; the other units still run. Doc tests have no such limit: rustdoc runs each merged
# example in a process of its own only without a runner (hgl-ai#3583).
# What the failed tests printed comes again at the end, where `hgl-ai build log` opens the log:
# at most HGL_AI_V3_FAILED_BYTES bytes of each target (default 16384, 0 for none; hgl-ai#3753).
# Exit 0: passed. 1: a check failed or the change is refused. 2: a usage error.
set -u

say() { printf 'v3-gate: %s\n' "$*"; }
usage() {
  printf 'v3-gate: %s\n' "$*" >&2
  exit 2
}

hub=0
integration=0
pack=0
name=
for arg in "$@"; do
  case $arg in
    --hub) hub=1 ;;
    --integration) integration=1 ;;
    --pack) pack=1 ;;
    -*) usage "unknown option $arg" ;;
    *)
      [ -z "$name" ] || usage "name one target at most"
      name=$arg
      ;;
  esac
done

[ "$pack$hub$integration" != 110 ] && [ "$pack$integration" != 11 ] ||
  usage "--pack takes the units of both steps, and no other option"
case $pack$name in 1contracts | 1kit | 1landing) usage "$name has no pack" ;; esac

root=$(git rev-parse --show-toplevel 2>/dev/null) || usage "not in a git checkout"
cd "$root" || exit 2
list=ci/v3-hub-units.txt
[ -f "$list" ] || usage "$list is missing"
toolchain=rust-toolchain.toml

failed=
fail_file=
fail() {
  printf 'v3-gate: FAIL %s\n' "$*" >&2
  [ -z "$fail_file" ] || printf '  %s\n' "$*" >>"$fail_file"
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

# The tree names its Rust in rust-toolchain.toml, and rustup takes it from there whatever
# the host's default is. A RUSTUP_TOOLCHAIN, or a rustc that is no rustup proxy, would
# override it: the gate states the compiler in force and refuses another (hgl-ai#3907).
if [ -f "$toolchain" ]; then
  named=$(sed -n 's/^channel = "\([0-9][0-9]*\(\.[0-9][0-9]*\)\{1,2\}\)"$/\1/p' "$toolchain")
  [ -n "$named" ] || usage "$toolchain: no line channel = \"N.N\""
  verbose=$(rustc -vV) || usage "cannot run rustc, which $toolchain names as $named"
  release=$(printf '%s\n' "$verbose" | sed -n 's/^release: //p')
  case $release in
    "$named" | "$named".*) say "rustc $release ($toolchain names $named)" ;;
    *)
      printf 'v3-gate: FAIL rustc %s is not the %s of %s: RUSTUP_TOOLCHAIN, or a rustc that is no rustup proxy, overrides it\n' \
        "$release" "$named" "$toolchain" >&2
      exit 1
      ;;
  esac
fi

# Each list the script reads is a file here, so that every command's status is
# checked: a failed read never becomes an empty list.
scratch=$(mktemp -d "${TMPDIR:-/tmp}/v3-gate.XXXXXX") || usage "cannot make a scratch directory"
case $scratch in /*) ;; *) scratch=$root/$scratch ;; esac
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
  tr -cd '\n' <"$1" >"$2.newlines" || die "cannot read $1"
  [ ! -s "$2.newlines" ] || die "a path holds a newline; rename it"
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
  [ "$pack" = 0 ] || return 0
  if listed "$1"; then [ "$hub" = 1 ]; else [ "$hub" = 0 ]; fi
}
tier=
[ "$integration" = 0 ] || tier=-integration
[ "$pack" = 0 ] || tier=-pack
step_of() { if listed "$1"; then echo "v3-hub$tier"; else echo "v3$tier"; fi; }
# A run that judges a change: its base. This comes before the index is read, since with no
# commit nothing in the checkout is part of the change, a staged path included.
base=
if [ -z "$name" ] && [ "$integration$pack" = 00 ]; then
  # The base is the merge base with HGL_AI_STRUCTURE_BASE if set, else with origin/main,
  # read as a commit. Unlike the `structure` step, it never falls back to main: an
  # older main could grant the bootstrap or a skip, and git gives no proof that a ref
  # is absent rather than unreadable (a dangling symref, a directory it cannot list).
  # A builder job's prepared base reaches a step through HGL_AI_STRUCTURE_BASE only
  # (hgl-ai#2439): HEAD's commits are the change's own.
  if [ -n "${HGL_AI_STRUCTURE_BASE:-}" ]; then
    ref=$HGL_AI_STRUCTURE_BASE
  else
    ref=$(git rev-parse --verify -q 'refs/remotes/origin/main^{commit}') ||
      die "cannot read origin/main; set HGL_AI_STRUCTURE_BASE (main, for a checkout without a remote) or name a target"
  fi
  base=$(git merge-base HEAD "$ref") && [ -n "$base" ] ||
    die "cannot find the merge base of HEAD and $ref; name a target"
  head=$(git rev-parse --verify 'HEAD^{commit}') || die "cannot read HEAD"
  if [ "$head" = "$base" ]; then
    # No commit is no change. `checks change` would judge the working copy in its place.
    say "nothing changed against $base"
    exit 0
  fi
fi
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
ci() {
  if [ -n "${HGL_AI_CI:-}" ]; then
    "$HGL_AI_CI" "$@"
  else
    cargo run --quiet --locked -p hgl-ai-ci -- "$@"
  fi
}

# One command of the units/checks program, run from the repository root: its findings
# name the rule and the file, and its exit 0 passes.
checks() {
  say "units/checks: $1"
  cargo run --quiet --locked --manifest-path units/checks/Cargo.toml -- "$@" ||
    fail "units/checks: $1"
}

# The commits of $1 that the base lacks, along the first parents: each with its subject.
chain_of() {
  git rev-list --first-parent --no-commit-header --format='%H %s' "$base..$1" >"$scratch/chain" ||
    die "cannot read the commits of $1"
}
claims_batch() { matches -Eq '^[0-9a-f]+ Batch( .*)?: merge #\+?[0-9]+( at .*)?$' "$scratch/chain"; }
# Adds what each member of a batch changes to $scratch/changed.z: a later member may restore
# what an earlier one edits, and the sum then shows neither (hgl-ai#3210). A batch is read as
# units/checks/src/batch.rs reads it. `checks change` proves the claim before anything is
# built, so a false one is refused, and only adds targets until then. Each diff counts a
# submodule as units/checks does, also one that .gitmodules has git ignore.
add_member_paths() {
  chain_of HEAD
  if ! claims_batch; then
    # A gate build's own merge of the change onto the base is over the batch's tip.
    parents=$(git rev-list --no-walk --no-commit-header --format=%P HEAD) ||
      die "cannot read the parents of HEAD"
    case $parents in
      "$base "*' '*) return ;;
      "$base "*) chain_of "${parents#* }" ;;
      *) return ;;
    esac
    claims_batch || return 0
  fi
  while read -r commit _; do
    git diff --ignore-submodules=dirty --name-only -z --no-renames "$commit^1" "$commit" \
      >>"$scratch/changed.z" ||
      die "cannot compare $commit with its first parent"
  done <"$scratch/chain"
  say "a batch: the paths of each member count, also where a later one restores them"
}

contracts=0
kit=0
: >"$scratch/selected"
# Once units/checks exists, it holds the change and lock rules, for every run.
checked=
[ "$integration$pack" != 00 ] || [ ! -f units/checks/Cargo.toml ] || checked=1

# integration/landing: the test of two units together. A run of the integration tier leaves
# it to its own step; the gate lints it where it or what it builds against changed.
landing=0
if [ -n "$name" ]; then
  case $name in
    landing)
      [ "$hub" = 1 ] || usage "landing needs --hub"
      [ -f integration/landing/Cargo.toml ] || usage "no integration/landing (no Cargo.toml)"
      landing=1
      ;;
    contracts | kit)
      [ "$hub" = 0 ] || usage "$name is gated by the v3$tier step, without --hub"
      [ "$integration$name" != 1contracts ] || usage "contracts has no integration tier"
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
elif [ "$pack" = 1 ]; then
  say "the release tests of every unit, from its pack; no change is judged"
  tree_units >"$scratch/selected" || die "cannot read the units"
elif [ "$integration" = 1 ]; then
  say "the integration tier of every target; no change is judged"
  [ "$hub" = 1 ] || kit=1
  tree_units >"$scratch/selected" || die "cannot read the units"
else
  git diff --ignore-submodules=dirty --name-only -z --no-renames "$base" HEAD >"$scratch/changed.z" ||
    die "cannot compare HEAD with $base"
  # Without units/checks no batch is proved, and the script's own rule takes one area.
  [ -z "$checked" ] || add_member_paths
  lines_of "$scratch/changed.z" "$scratch/changed"
  if [ ! -s "$scratch/changed" ]; then
    # Commits that cancel out must still keep the change rule.
    [ -z "$checked" ] || checks change --base "$base"
    stop_on_failure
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
  elif matches -q -e '^ci/v3-' -e '^rust-toolchain\.toml$' "$scratch/changed"; then
    say "the change edits the gate's list or script, or the toolchain: every target is gated"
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
  else
    for area in $areas; do
      case $area in
        contracts) contracts=1 ;;
        kit) kit=1 ;;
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
  if [ -f integration/landing/Cargo.toml ] &&
    { [ "$contracts$kit" != 00 ] || matches -q '^integration/landing/' "$scratch/changed"; }; then
    landing=1
  fi
  # Unit build scripts and tests read contracts across directories (#2826), and so do
  # the kit's own readers of them (#2969). Select the kit and every unit before
  # splitting the two steps, even on a deletion.
  if [ "$contracts" = 1 ] || [ "$kit" = 1 ]; then
    kit=1
    tree_units >"$scratch/selected" || die "cannot read the units"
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
elif [ "$landing" = 1 ]; then
  say "landing: gated by the v3-hub step"
  landing=0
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
[ "$landing" = 0 ] || targets="$targets landing"
say "gates:${targets:- nothing}"

# A tool that a test needs and the builder lacks fails by name.
tools=
[ -z "$targets" ] && [ -z "$checked" ] || tools=cargo
[ "$kit" = 0 ] && [ -z "$gated" ] || tools="$tools nats-server"
[ "$hub" = 0 ] || [ -z "$gated" ] || tools="$tools forgejo node npm"
[ "$landing$integration" != 11 ] || tools="$tools nats-server forgejo sqlite3"
for tool in $tools; do
  command -v "$tool" >/dev/null 2>&1 || fail "missing tool $tool, which the v3 targets need"
done
stop_on_failure

# The original integration fixtures copy only this script and the list,
# with stub Cargo and no root manifest. Only the pre-recipe suite (HGL_AI_CI)
# expects the kit's fixed commands. CHECKS exercises the file checks alone.
stub_manifest() {
  [ ! -f Cargo.toml ] && [ ! -f ci/v3-recipe.rs ] && [ ! -f units/checks/src/recipe.rs ] &&
    [ "$(cat "$1/Cargo.toml")" = "[package]
[workspace]" ]
}
stub_unit() {
  stub_manifest "units/$1" &&
    { [ -n "${HGL_AI_CI:-}" ] || { [ -n "${CHECKS:-}" ] && [ -f "units/$1/recipe.toml" ]; }; }
}

# Pin the gated tree before checks, kit or any unit can edit the checkout.
# A named local run takes the working copy, including uncommitted edits.
recipe_tree=
recipes=
verify_recipe() {
  path=units/$1/recipe.toml
  if [ -n "$recipe_tree" ]; then
    git cat-file blob "$recipe_tree:$path" >"$scratch/$1.toml" || die "$path: cannot snapshot"
  fi
  [ -f "$path" ] && [ ! -L "$path" ] && cmp -s "$scratch/$1.toml" "$path" ||
    die "$path: recipe changed"
}
for unit in $gated; do
  if [ "$integration$pack" != 00 ] || stub_unit "$unit"; then continue; fi
  recipes="$recipes $unit"
  if [ -n "$name" ]; then
    path=units/$unit/recipe.toml
    [ -f "$path" ] && [ ! -L "$path" ] && cp "$path" "$scratch/$unit.toml" || die "$path: cannot snapshot"
  else
    [ -n "$recipe_tree" ] || recipe_tree=$(git rev-parse --verify 'HEAD^{tree}') || die "cannot pin recipe tree"
  fi
  verify_recipe "$unit"
done

# Rule 3: a lock file takes third-party packages only at the root lock's versions.
if [ -n "$checked" ]; then
  # A named target has no base and no change to judge; its units are still checked.
  if [ -n "$base" ]; then
    checks change --base "$base"
    # A refused change builds nothing, as with the script's own change rule.
    stop_on_failure
    checks contracts --base "$base"
  else
    checks contracts
  fi
  checks units
  checks literals
elif [ "$integration$pack" = 00 ]; then
  locks=
  [ "$kit" = 0 ] || locks=" kit/Cargo.lock"
  for unit in $gated; do locks="$locks units/$unit/Cargo.lock"; done
  if [ -n "$locks" ]; then
    say "lock files:$locks"
    # shellcheck disable=SC2086 # Paths under kit/ and units/ hold no spaces.
    ci v3-locks --root "$root" $locks || fail "lock files"
  fi
fi
stop_on_failure

# The builder runs a failed step again in the same build and checkout. A target's pass is
# kept in the build directory, and counts only for the same build, tree and base with no
# file changed. A named target takes the working copy, so it neither reads nor keeps one.
passes=
pass_key=
unchanged() {
  changes=$(git --no-optional-locks status --porcelain --untracked-files=normal) && [ -z "$changes" ]
}
if [ -z "$name" ] && [ -n "${HGL_AI_BUILD_ID:-}" ] && [ -d "${HGL_AI_BUILD_DIR:-}" ]; then
  tree=$(git rev-parse --verify 'HEAD^{tree}') || die "cannot read the tree of HEAD"
  if ! unchanged; then
    say "the checkout differs from HEAD: every target runs, and no pass is kept"
  elif mkdir -p "$HGL_AI_BUILD_DIR/v3-gate-passed$tier/units"; then
    # Each tier has its own: one build may run both.
    passes=$HGL_AI_BUILD_DIR/v3-gate-passed$tier
    pass_key="$HGL_AI_BUILD_ID $tree $base"
  else
    say "cannot keep passes in $HGL_AI_BUILD_DIR: every target runs"
  fi
fi
passed_before() {
  [ -n "$passes" ] && [ -f "$passes/$1" ] && [ "$(cat "$passes/$1")" = "$pass_key" ] || return 1
  say "$1: passed in an earlier attempt of build $HGL_AI_BUILD_ID at this tree; not run again"
}
keep_pass() {
  if [ -n "$passes" ] && unchanged; then
    printf '%s\n' "$pass_key" >"$passes/$1" || say "$1: cannot keep its pass"
  fi
}
# `keep_red TARGET FAILURES OUTPUT`: in a tier that judges no change, a failed test that is
# named is the target's result. A failure that names no test, such as a build that broke
# off, is not kept, and the target runs again.
keep_red() {
  [ "$integration$pack" != 00 ] && [ -n "$passes" ] && [ -f "$2" ] && [ -f "$3" ] || return 0
  matches -q '^ *[^ ]*: test ' "$2" && unchanged || return 0
  { LC_ALL=C awk '/^---- .* (stdout|stderr) ----$/ { on = 1 } on; /^test result: / { on = 0 }' \
    "$3" >"$passes/$1.out" &&
    { printf '%s\n' "$pass_key" && sed 's/^ *//' "$2"; } >"$passes/$1.red"; } || {
    rm -f "$passes/$1.red"
    say "$1: cannot keep its failures"
  }
}
# States again what an earlier attempt kept of a target's failed tests.
red_before() {
  [ -n "$passes" ] && [ -f "$passes/$1.red" ] &&
    [ "$(head -n 1 "$passes/$1.red")" = "$pass_key" ] || return 1
  say "$1: its tests failed in an earlier attempt of build $HGL_AI_BUILD_ID at this tree; not run again"
  cat "$passes/$1.out" || die "$1: cannot read its earlier output"
  { read -r _ && while IFS= read -r red; do fail "$red"; done; } <"$passes/$1.red"
}
# Runs a target's command, unless an earlier attempt has its result.
target() {
  goal=$1
  shift
  ! passed_before "$goal" || return 0
  ! red_before "$goal" || return 0
  "$@"
  if [ -z "$failed" ]; then
    keep_pass "$goal"
  else
    keep_red "$goal" "$fail_file" "$scratch/output-$key"
  fi
}

run() {
  dir=$1
  shift
  say "$dir: $*"
  (cd "$dir" && "$@") || fail "$dir: $*"
}
run_tests() {
  dir=$1
  shift
  say "$dir: $*"
  (cd "$dir" && watched "$@") || fail "$dir: $*"
  silent_tests "$dir"
}
# A command that runs tests, under the limit on their silence.
watched() {
  if [ -n "$silence" ]; then
    HGL_AI_V3_SILENT_FILE=$scratch/silent-$key
    RUSTDOC=$scratch/rustdoc
    export HGL_AI_V3_SILENT_FILE RUSTDOC "$silence_var=$silence"
  fi
  "$@"
}
# Names each test that was stopped, as `integrate` names one that failed.
silent_tests() {
  [ -f "$scratch/silent-$key" ] || return 0
  while IFS= read -r red; do fail "$1: $red"; done <"$scratch/silent-$key"
  rm "$scratch/silent-$key" || die "cannot remove the list of silent tests"
}
# The unit tier. A unit runs the lint of its other targets in recipe.toml. The integration
# tests are linted here and not at night, where a lint would keep them from running
# (hgl-ai#6719). Not with --all-targets: the feature leaves helpers of the unit tests unused.
tests() {
  if [ "$1" = kit ]; then
    run "$1" cargo clippy --all-targets --all-features --locked -- -D warnings
  elif [ -f "$1/integration.toml" ]; then
    run "$1" cargo clippy --test 'integration*' --all-features --locked -- -D warnings
  else
    run "$1" cargo check --all-targets --all-features --locked
  fi
  run_tests "$1" cargo test --locked
}
gate() {
  run "$1" cargo fmt --check
  run "$1" cargo clippy --all-targets --locked -- -D warnings
  tests "$1"
}
# A test command of the integration tier. Every test program runs, and each test that
# fails is named on a line of its own: a nightly's issue takes the unit and the test from
# these lines (hgl-ai#3362).
integrate() {
  dir=$1
  cwd=$2
  shift 2
  say "$dir: $*"
  : >"$scratch/status-$key"
  { (cd "$cwd" && watched "$@") 2>&1; echo $? >"$scratch/status-$key"; } | tee "$scratch/output-$key"
  [ "$(cat "$scratch/status-$key")" != 0 ] || return 0
  fail "$dir: $*"
  silent_tests "$dir"
  sed -n 's/^test \(.*\) \.\.\. FAILED$/\1/p' "$scratch/output-$key" >"$scratch/red-$key.all" ||
    die "$dir: cannot read the test output"
  # With --nocapture the result is not on the test's line: the list at the end names it.
  [ -s "$scratch/red-$key.all" ] ||
    sed -n '/^failures:$/,/^test result:/s/^    \([A-Za-z_][A-Za-z0-9_:]*\)$/\1/p' \
      "$scratch/output-$key" >"$scratch/red-$key.all" || die "$dir: cannot read the test output"
  sorted "$scratch/red-$key.all" "$scratch/red-$key"
  while IFS= read -r red; do fail "$dir: test $red"; done <"$scratch/red-$key"
}
integrate_unit() {
  if [ -z "$runner" ]; then
    stub_unit "${1#units/}" || die "missing integration recipe runner"
    mkdir -p "$HGL_AI_BUILD_DIR" || die "cannot make the build directory of $1"
    integrate_target "$1"
    return
  fi
  integrate_recipe "$1" "$1" "${1#units/}"
}
# An integration recipe by its runner: `integrate_recipe NAME DIRECTORY UNIT`. An empty or
# wrong program can exit 0 too, so the runner says by a file that it has run the recipe.
integrate_recipe() {
  HGL_AI_V3_RECIPE_DONE=$scratch/done-$key
  export HGL_AI_V3_RECIPE_DONE
  integrate "$1" "$2" "$runner" "$3" integration.toml
  [ -n "$failed" ] || [ "$(cat "$HGL_AI_V3_RECIPE_DONE" 2>/dev/null)" = "$3" ] ||
    fail "$1: the runner did not finish the recipe"
}
integrate_target() { integrate "$1" "$1" cargo test --locked --no-fail-fast --features integration; }
gate_landing() {
  run integration/landing cargo fmt --check
  run integration/landing sh -n run.sh
}

# Give Cargo one package identity per checkout. The locked manifest is the
# only generated input. Publish changes atomically for concurrent gate runs.
prepare_runner() {
  runner=$root/target/v3-gate
  mkdir -p "$runner" &&
    link_input ../../units/checks/src "$runner/src" &&
    link_input ../../units/checks/Cargo.lock "$runner/Cargo.lock" &&
    manifest=$(mktemp "$runner/manifest.XXXXXX") &&
    cat units/checks/Cargo.toml >"$manifest" &&
    printf '\n[[bin]]\nname = "v3-recipe"\npath = "../../ci/v3-recipe.rs"\n' >>"$manifest" ||
    die "cannot prepare the recipe runner"
  if cmp -s "$manifest" "$runner/Cargo.toml"; then
    rm "$manifest" || die "cannot remove temporary runner manifest"
  else
    mv "$manifest" "$runner/Cargo.toml" || die "cannot publish runner manifest"
  fi
}
# Another gate may make the link at the same time (hgl-ai#3836). `ln` without -f removes
# nothing and fails where a link is, which passes if that link is the right one.
link_input() {
  at=$(readlink "$2") && [ "$at" = "$1" ] && return
  [ -z "$at" ] || rm -f "$2" || return
  said=$(ln -sn "$1" "$2" 2>&1) && return
  [ "$(readlink "$2")" = "$1" ] || { printf '%s\n' "$said" >&2; return 1; }
}

gate_unit() {
  case " $recipes " in
    *" $1 "*) verify_recipe "$1" ;;
    *) if [ -n "${HGL_AI_CI:-}" ]; then gate "units/$1"; else tests "units/$1"; fi; return ;;
  esac
  say "units/$1: recipe.toml"
  if cargo run --quiet --offline --locked --manifest-path "$runner/Cargo.toml" --bin v3-recipe -- "$1" "$scratch/$1.toml" &&
    [ -d "$HGL_AI_BUILD_DIR" ]; then
    tests "units/$1"
  else
    fail "units/$1: recipe.toml"
  fi
}

gate_contracts() {
  if [ "$kit" = 1 ] && [ -f kit/tests/contracts.rs ]; then
    say "contracts: judged by the kit's tests"
  elif [ -f kit/tests/contracts.rs ]; then
    run_tests kit cargo test --locked --test contracts
  elif [ -n "$checked" ]; then
    say "contracts: judged by units/checks"
  else
    say "contracts: each schema and example parses; each contract has ok and bad examples"
    ci v3-contracts --root "$root" || fail "contracts"
  fi
}

# The value of a setting from 1 to 100, or its default, into $figure.
figure() {
  figure=$2
  case $figure in
    [1-9] | [1-9][0-9] | 100) ;;
    *)
      say "$1=$figure is not a number from 1 to 100: the default, $3, is used"
      figure=$3
      ;;
  esac
}
figure HGL_AI_V3_AT_ONCE "${HGL_AI_V3_AT_ONCE:-4}" 4
at_once=$figure
# The builds take turns, so each uses every job of the step. The tests overlap, and wait
# about half of their time: each target gets this share of the step's test threads.
figure HGL_AI_V3_TEST_SHARE "${HGL_AI_V3_TEST_SHARE:-50}" 50
test_share=$figure
[ "$at_once" -gt 1 ] || test_share=100
case ${RUST_TEST_THREADS:-} in
  '' | *[!0-9]*) threads= ;;
  *)
    RUST_TEST_THREADS=$(((RUST_TEST_THREADS * test_share + 99) / 100))
    export RUST_TEST_THREADS
    threads=", each with $RUST_TEST_THREADS test threads (HGL_AI_V3_TEST_SHARE=$test_share)"
    ;;
esac

# Cargo's own setting for the release profile. The test tiers use the test profile.
release_opt=${HGL_AI_V3_RELEASE_OPT:-0}
case $release_opt in
  [0-3]) ;;
  *)
    say "HGL_AI_V3_RELEASE_OPT=$release_opt is not a number from 0 to 3: the default, 0, is used"
    release_opt=0
    ;;
esac
CARGO_PROFILE_RELEASE_OPT_LEVEL=$release_opt
export CARGO_PROFILE_RELEASE_OPT_LEVEL
if [ "$release_opt" = 0 ]; then
  # As Cargo's dev profile has: more parts compile side by side.
  CARGO_PROFILE_RELEASE_CODEGEN_UNITS=256
  export CARGO_PROFILE_RELEASE_CODEGEN_UNITS
fi

# How much of what a target's failed tests printed is repeated at the end.
failed_bytes=${HGL_AI_V3_FAILED_BYTES:-16384}
case $failed_bytes in
  *[!0-9]* | 0?* | ????????*)
    say "HGL_AI_V3_FAILED_BYTES=$failed_bytes is not a number from 0 to 9999999: the default, 16384, is used"
    failed_bytes=16384
    ;;
esac
# `show_failed TARGET FILE`: from the test output in FILE. Indented, so that no line of a
# test is read as the gate's own.
show_failed() {
  [ "$failed_bytes" != 0 ] && [ -f "$2" ] || return 0
  LC_ALL=C awk '/^---- .* (stdout|stderr) ----$/ { on = 1 } /^test result: / { on = 0 } on' \
    "$2" >"$scratch/shown" || die "$1: cannot read the test output"
  [ -s "$scratch/shown" ] || return 0
  size=$(($(wc -c <"$scratch/shown")))
  cut=
  [ "$size" -le "$failed_bytes" ] || cut=", the first $failed_bytes of $size bytes (HGL_AI_V3_FAILED_BYTES)"
  say "$1: its failed tests printed$cut:"
  head -c "$failed_bytes" "$scratch/shown" | LC_ALL=C sed 's/^/    /'
  echo
}

# The limit on a test program's silence, held by Cargo's runner for the host.
silence=
silence_var=
silence_seconds=${HGL_AI_V3_TEST_SILENCE_SECONDS:-300}
case $silence_seconds in
  *[!0-9]* | 0?* | ??????*)
    say "HGL_AI_V3_TEST_SILENCE_SECONDS=$silence_seconds is not a number from 0 to 99999: the default, 300, is used"
    silence_seconds=300
    ;;
esac
# The fixtures of units/checks and crates/ci copy this script alone, and run no test.
if [ ! -f ci/v3-silence.rs ]; then
  silence_note="no limit on a test's silence: no ci/v3-silence.rs"
elif [ "$silence_seconds" = 0 ]; then
  silence_note="no limit on a test's silence (HGL_AI_V3_TEST_SILENCE_SECONDS=0)"
elif [ -n "$targets" ]; then
  silence=$scratch/v3-silence
  # Cargo splits the value at spaces.
  case $silence in *' '*) die "$scratch: a space in the path; set TMPDIR, or HGL_AI_V3_TEST_SILENCE_SECONDS=0" ;; esac
  rustc --edition 2024 -o "$silence" ci/v3-silence.rs || die "cannot compile ci/v3-silence.rs"
  silence_var=$(rustc -vV) || die "cannot read the host of rustc"
  silence_var=CARGO_TARGET_$(printf '%s\n' "$silence_var" | sed -n 's/^host: //p' | tr 'a-z.-' 'A-Z__')_RUNNER
  # Cargo names the runner to rustdoc too. With one, rustdoc runs the merged doc examples in
  # one process, and an example that exits 0 hides the rest: rustdoc never sees the runner.
  cat >"$scratch/rustdoc" <<'RUSTDOC' && chmod +x "$scratch/rustdoc" || die "cannot write $scratch/rustdoc"
#!/bin/sh
runner=
for arg in "$@"; do
  shift
  if [ -n "$runner" ]; then
    runner=
  else
    case $arg in
      --test-runtool | --test-runtool-arg) runner=1 ;;
      --test-runtool=* | --test-runtool-arg=*) ;;
      *) set -- "$@" "$arg" ;;
    esac
  fi
done
exec rustdoc "$@"
RUSTDOC
  HGL_AI_V3_TEST_SILENCE_SECONDS=$silence_seconds
  export HGL_AI_V3_TEST_SILENCE_SECONDS
  silence_note="a test program is stopped after $silence_seconds s of silence (HGL_AI_V3_TEST_SILENCE_SECONDS)"
fi

# A target's own files in the scratch directory. A unit may be named as another target.
key_of() {
  case $1 in units/*) echo "unit-${1#units/}" ;; *) echo "$1" ;; esac
}
run_target() {
  CARGO_TARGET_DIR=$programs/$key
  export CARGO_TARGET_DIR
  case $integration:$1 in
    1:landing)
      if [ -n "$runner" ]; then
        HGL_AI_BUILD_DIR=$scratch/build-landing
        export HGL_AI_BUILD_DIR
        target landing integrate_recipe integration/landing . repository
      else
        [ -n "${HGL_AI_CI:-}" ] && stub_manifest integration/landing ||
          die "missing integration recipe runner"
        target landing integrate integration/landing integration/landing sh run.sh
      fi
      ;;
    1:kit) target kit integrate_target kit ;;
    0:contracts) target contracts gate_contracts ;;
    0:kit) target kit gate kit ;;
    0:landing) target landing gate_landing ;;
    *)
      HGL_AI_BUILD_DIR=$scratch/build-${1#units/}
      CARGO_NET_OFFLINE=true
      export HGL_AI_BUILD_DIR CARGO_NET_OFFLINE
      if [ "$integration" = 1 ]; then
        target "$1" integrate_unit "$1"
      else
        target "$1" gate_unit "${1#units/}"
      fi
      ;;
  esac
  [ -z "$failed" ]
}
# Takes the next target that no lane has taken, until none is left. Making the claim file
# fails where it exists. Each target is a subshell, so nothing of it reaches the next.
lane() {
  for next in $targets; do
    key=$(key_of "$next")
    (set -C && : >"$scratch/claim-$key") 2>/dev/null || continue
    echo "start $next"
    (fail_file=$scratch/failed-$key && run_target "$next") >"$scratch/log-$key" 2>&1 </dev/null
    echo "end $next $?"
  done
}
lanes() {
  count=0
  while [ "$count" -lt "$at_once" ]; do
    lane &
    count=$((count + 1))
  done
  wait
}
# Prints each target as it ends, and writes what failed to a file: a pipe's reader is a
# subshell. A stop ends the lanes, and then this prints what the rest had written.
report() {
  trap '' HUP INT TERM
  ended=' '
  while read -r event goal status; do
    if [ "$event" = start ]; then
      say "$goal: starts"
      continue
    fi
    ended="$ended$goal "
    key=$(key_of "$goal")
    cat "$scratch/log-$key"
    [ "$status" = 0 ] || echo "$goal" >>"$scratch/red"
    if [ "$status" = 0 ]; then
      say "$goal: ends"
    elif [ -s "$scratch/failed-$key" ]; then
      cat "$scratch/failed-$key" >>"$scratch/failed"
    else
      echo "  $goal: ended with status $status" >>"$scratch/failed"
    fi
  done
  for goal in $targets; do
    case $ended in *" $goal "*) continue ;; esac
    key=$(key_of "$goal")
    [ ! -f "$scratch/log-$key" ] || cat "$scratch/log-$key"
    echo "$goal" >>"$scratch/red"
    echo "  $goal: did not end" >>"$scratch/failed"
  done
  : >"$scratch/reported"
}

# Cargo reads a relative directory from where it runs, and each target runs in its own.
absolute() {
  case $1 in /*) echo "$1" ;; *) echo "$root/$1" ;; esac
}
# The programs that Cargo hands out are named without their package: they are each target's
# own. What it compiles is named by package, and is shared.
programs=$(absolute "${CARGO_TARGET_DIR:-target}")
CARGO_BUILD_BUILD_DIR=$(absolute "${CARGO_BUILD_BUILD_DIR:-$programs}")
export CARGO_BUILD_BUILD_DIR
programs=$programs/v3-targets

runner=
if [ "$integration" = 1 ] && [ -n "$gated${landing#0}" ] && [ -f ci/v3-recipe.rs ]; then
  prepare_runner
  # Cargo says where the program is: with a configured target it is in no `debug/` of the
  # target directory, where an older one may be left (hgl-ai#3554).
  runner=$(
    CARGO_TARGET_DIR=${programs%/v3-targets}
    export CARGO_TARGET_DIR
    cargo build --quiet --locked --manifest-path "$runner/Cargo.toml" \
      --message-format=json-render-diagnostics --bin v3-recipe >"$scratch/runner.json" &&
      cargo run --quiet --offline --locked --manifest-path "$runner/Cargo.toml" --bin v3-recipe -- \
        --program v3-recipe "$runner/Cargo.toml" <"$scratch/runner.json"
  ) || die "cannot build the integration recipe runner"
  [ -f "$runner" ] && [ -x "$runner" ] ||
    die "Cargo named no integration recipe runner"
fi
[ -z "$recipes" ] && [ "$pack" = 0 ] || prepare_runner
if [ "$pack" = 1 ]; then
  say "release builds at optimisation level $release_opt (HGL_AI_V3_RELEASE_OPT)"
  say "tests $at_once units at once (HGL_AI_V3_AT_ONCE)$threads"
  left=
  for unit in $gated; do
    if passed_before "units/$unit"; then
      :
    elif red_before "units/$unit"; then
      cp "$passes/units/$unit.out" "$scratch/pack.$unit" || die "units/$unit: cannot copy its earlier output"
    else
      left="$left $unit"
    fi
  done
  if [ -n "$left" ]; then
    # No file check has run, which would have fetched the runner's packages.
    # shellcheck disable=SC2086 # The names of units hold no spaces.
    if cargo fetch --quiet --locked --manifest-path units/checks/Cargo.toml &&
      cargo run --quiet --offline --locked --manifest-path "$runner/Cargo.toml" --bin v3-recipe -- \
        --pack "$programs/pack" "$scratch/pack" "$at_once" $left; then
      for unit in $left; do
        if matches "^units/$unit: " "$scratch/pack" >"$scratch/pack-failed"; then
          keep_red "units/$unit" "$scratch/pack-failed" "$scratch/pack.$unit"
        else
          keep_pass "units/$unit"
        fi
      done
    else
      fail "the packs"
    fi
  fi
  for unit in $gated; do show_failed "units/$unit" "$scratch/pack.$unit"; done
  [ ! -f "$scratch/pack" ] || while IFS= read -r red; do fail "$red"; done <"$scratch/pack"
  stop_on_failure
  say "pass:$targets"
  exit 0
fi
[ -z "$recipes" ] || say "release builds at optimisation level $release_opt (HGL_AI_V3_RELEASE_OPT)"
[ -z "$targets" ] || say "runs $at_once at once (HGL_AI_V3_AT_ONCE)$threads"
[ -z "$targets" ] || say "$silence_note"
[ -z "$targets" ] || say "programs in $programs/<target>, one build directory: $CARGO_BUILD_BUILD_DIR"
lanes | report
[ -f "$scratch/reported" ] || die "the targets' results were not read"
if [ -s "$scratch/failed" ]; then
  while IFS= read -r goal; do show_failed "$goal" "$scratch/log-$(key_of "$goal")"; done <"$scratch/red"
  failed="
$(cat "$scratch/failed")"
fi
for unit in $recipes; do verify_recipe "$unit"; done

stop_on_failure
say "pass:${targets:- nothing to gate}"
