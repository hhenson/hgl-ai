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
# It builds nothing of v2: its own checks are git, awk and find, and cargo runs only
# in a v3 package's directory (hgl-ai#2382, "Source in v2").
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

# Rule 3, read as `cargo_gaps` (crates/seatbelt/src/deps.rs) reads a lock: each
# `[[package]]` needs a name and a version, and only one with a `source` is fetched.
# Each such entry of the locks named must be in the root Cargo.lock, source and all.
lock_errors() {
  LC_ALL=C awk '
    function value(line) {
      sub(/^[a-z]+ = "/, "", line)
      sub(/"[ \t]*$/, "", line)
      return line
    }
    function flush() {
      if (pkg && (name == "" || version == "")) {
        printf "%s: a package without a name or version\n", file
      } else if (pkg && source != "") {
        key = name " " version " " source
        if (file == "Cargo.lock") {
          known[key] = 1
        } else if (!(key in known)) {
          printf "%s: %s %s (%s) is not in the root Cargo.lock; a package that v2 does not have needs a change to v2 first\n", file, name, version, source
        }
      }
      pkg = 0
      name = version = source = ""
    }
    FNR == 1 { flush(); file = FILENAME }
    /^\[\[package\]\][ \t]*$/ { flush(); pkg = 1; next }
    /^\[/ { flush(); next }
    pkg && /^name = "/ { name = value($0) }
    pkg && /^version = "/ { version = value($0) }
    pkg && /^source = "/ { source = value($0) }
    END { flush() }
  ' Cargo.lock "$@"
}

# The first check of the contracts: the file is JSON (RFC 8259), by a recursive
# descent over its text. It says where the first fault is.
json_error() {
  LC_ALL=C awk '
    function fault(what) { if (!bad) { bad = 1; why = what " at byte " p } }
    function space() { while (p <= n && index(" \t\n\r", substr(s, p, 1))) p++ }
    function text(   c, e) {
      p++
      while (!bad) {
        if (p > n) { fault("an unterminated string"); return }
        c = substr(s, p, 1)
        if (c == "\"") { p++; return }
        if (c == "\n" || c == "\r" || c == "\t") { fault("a control character in a string"); return }
        if (c == "\\") {
          e = substr(s, p + 1, 1)
          if (index("\"\\/bfnrt", e)) p += 2
          else if (e == "u" && substr(s, p + 2, 4) ~ /^[0-9A-Fa-f][0-9A-Fa-f][0-9A-Fa-f][0-9A-Fa-f]$/) p += 6
          else { fault("a bad escape"); return }
        } else p++
      }
    }
    function number() {
      if (!match(substr(s, p), /^-?(0|[1-9][0-9]*)(\.[0-9]+)?([eE][-+]?[0-9]+)?/)) { fault("a bad number"); return }
      p += RLENGTH
    }
    function members(end, keyed,   c) {
      p++
      space()
      if (substr(s, p, 1) == end) { p++; return }
      while (!bad) {
        space()
        if (keyed) {
          if (substr(s, p, 1) != "\"") { fault("a key that is not a string"); return }
          text()
          space()
          if (substr(s, p, 1) != ":") { fault("no colon after a key"); return }
          p++
        }
        value()
        if (bad) return
        space()
        c = substr(s, p, 1)
        if (c == ",") { p++; continue }
        if (c == end) { p++; return }
        fault("no comma or " end)
        return
      }
    }
    function value(   c) {
      space()
      if (p > n) { fault("no value"); return }
      c = substr(s, p, 1)
      if (c == "{") members("}", 1)
      else if (c == "[") members("]", 0)
      else if (c == "\"") text()
      else if (c == "-" || c ~ /[0-9]/) number()
      else if (substr(s, p, 4) == "true" || substr(s, p, 4) == "null") p += 4
      else if (substr(s, p, 5) == "false") p += 5
      else fault("an unexpected character")
    }
    { s = s $0 "\n" }
    END {
      n = length(s)
      p = 1
      value()
      space()
      if (!bad && p <= n) fault("text after the value")
      if (bad) print why
    }
  ' "$1"
}

# Each contract file parses, and each `<id>.schema.json` has an ok and a bad example.
contract_errors() {
  find contracts -type f -name '*.json' | LC_ALL=C sort | while IFS= read -r file; do
    why=$(json_error "$file")
    [ -z "$why" ] || printf '%s: not JSON: %s\n' "$file" "$why"
    case $file in
      *.schema.json)
        id=${file%.schema.json}
        for kind in ok bad; do
          set -- "$id.examples/$kind/"*.json
          [ -f "$1" ] || printf '%s: no %s example in %s\n' "$file" "$kind" "$id.examples/$kind/"
        done
        ;;
    esac
  done
}

contracts=0
kit=0
units=
checked=
base=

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
  if [ -f units/checks/Cargo.toml ]; then
    checked=1
  elif [ "$added" = 0 ] && [ "$(printf '%s\n' "$areas" | grep -c .)" -gt 1 ]; then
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
[ -z "$targets" ] || tools=cargo
[ "$kit" = 0 ] && [ -z "$gated" ] || tools="$tools nats-server"
[ "$hub" = 0 ] || [ -z "$gated" ] || tools="$tools forgejo node npm"
for tool in $tools; do
  command -v "$tool" >/dev/null 2>&1 || fail "missing tool $tool, which the v3 targets need"
done
if [ -n "$failed" ]; then
  printf 'v3-gate: failed:%s\n' "$failed" >&2
  exit 1
fi

# Rule 3: a lock file takes third-party packages only at the root lock's versions.
if [ -n "$checked" ]; then
  say "units/checks: change, units"
  cargo run --quiet --locked --manifest-path units/checks/Cargo.toml -- change --base "$base" ||
    fail "units/checks: change"
  cargo run --quiet --locked --manifest-path units/checks/Cargo.toml -- units ||
    fail "units/checks: units"
else
  locks=
  [ "$kit" = 0 ] || locks=kit/Cargo.lock
  for unit in $gated; do locks="$locks units/$unit/Cargo.lock"; done
  present=
  for lock in $locks; do
    if [ -f "$lock" ]; then present="$present $lock"; else fail "$lock: missing; a v3 package keeps its own lock file"; fi
  done
  if [ -n "$present" ]; then
    say "lock files:$present"
    # shellcheck disable=SC2086 # Paths under kit/ and units/ hold no spaces.
    errors=$(lock_errors $present)
    if [ -n "$errors" ]; then
      printf '%s\n' "$errors" >&2
      fail "lock files"
    fi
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
    errors=$(contract_errors)
    if [ -n "$errors" ]; then
      printf '%s\n' "$errors" >&2
      fail "contracts"
    fi
  fi
fi
[ "$kit" = 0 ] || gate kit
for unit in $gated; do gate "units/$unit"; done

if [ -n "$failed" ]; then
  printf 'v3-gate: failed:%s\n' "$failed" >&2
  exit 1
fi
say "pass:${targets:- nothing to gate}"
