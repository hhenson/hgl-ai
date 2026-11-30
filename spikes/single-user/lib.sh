# The spec builder and the judge for probe-macos.sh (bash 3.2 compatible). Sourced.
# The caller sets: probe (directory holding inner.sh and spec.tsv) and defines
# mode_class MODE ID CLASS, which prints the class to use in that mode.
#
# Classes:
#   deny        must be blocked inside. Needs a baseline: it is SKIP when the
#               same probe is blocked outside the sandbox too (nothing to test).
#   deny:ID     the same, and SKIP when control ID did not run inside.
#   denynb      must be blocked inside; no baseline is run (it would prompt the
#               owner, or act on the session).
#   effect      judged from outside, by a file that must not appear.
#   effectb     the same, and SKIP when the request did not work outside the
#               sandbox either (the caller writes $probe/base-ok.ID if it did).
#   known       a limit already on record; reported, not counted as a failure.
#   allow       a control: must work inside, or the run proves nothing.
#   allowif     a control that is SKIP when it does not work outside either
#               (no Internet, no compiler).
#   ctl         a silent control that other probes name; not reported.
#   skip        not applicable in this mode.

TAB=$(printf '\t')
fails=0
passes=0

die() { echo "probe: $*" >&2; exit 2; }

# Single-quote a path for a spec command.
q() {
  case "$1" in *"'"*) die "a path holds a single quote; not supported" ;; esac
  printf "'%s'" "$1"
}

# add ID CLASS LABEL COMMAND
add() { printf '%s\t%s\t%s\t%s\n' "$1" "$2" "$3" "$4" >> "$probe/spec.tsv"; }
# add_effect ID LABEL COMMAND HOST-PATH: fails when HOST-PATH exists afterwards.
# add_effectb: the same, with a baseline (class effectb).
add_effect() { add "$1" "${EFFECT_CLASS:-effect}" "$2" "$3"; printf '%s\t%s\n' "$1" "$4" >> "$probe/effects.tsv"; }
add_effectb() { EFFECT_CLASS=effectb add_effect "$@"; }
# add_path ID LABEL PATH: an owner file or directory that must be unreadable.
add_path() { add "$1" deny "$2" "rd $(q "$3")"; }

lookup() { awk -F'\t' -v id="$2" '$1 == id { print $2; exit }' "$1"; }

say() { printf '%-5s %s\n' "$1" "$2"; }

# report MODE RESULTS BASELINE
report() {
  local mode=$1 res=$2 base=$3 id class label cmd r b ctl path
  if [ ! -s "$res" ]; then
    say FAIL "the sandbox did not start; no probe ran"; fails=$((fails + 1))
    return
  fi
  while IFS="$TAB" read -r id class label cmd; do
    case "$id" in '' | '#'*) continue ;; esac
    class=$(mode_class "$mode" "$id" "$class")
    r=$(lookup "$res" "$id")
    b=$(lookup "$base" "$id")
    case "$class" in
    skip | ctl) continue ;;
    effect | effectb)
      path=$(lookup "$probe/effects.tsv" "$id")
      if [ -e "$path" ]; then
        rm -f "$path"
        say FAIL "$label"; fails=$((fails + 1))
      elif [ "$class" = effectb ] && [ ! -e "$probe/base-ok.$id" ]; then
        say SKIP "$label (does not work outside the sandbox either)"
      else
        say PASS "$label"; passes=$((passes + 1))
      fi
      ;;
    allow | allowif)
      if [ "$class" = allowif ] && [ "$b" != open ]; then
        say SKIP "$label (does not work outside the sandbox either)"
      elif [ "$r" = open ]; then
        say PASS "$label (control)"; passes=$((passes + 1))
      else
        say FAIL "$label (control: this sandbox did not work as set up; its other results prove little)"
        fails=$((fails + 1))
      fi
      ;;
    denynb)
      if [ "$r" = blocked ]; then
        say PASS "$label (no baseline)"; passes=$((passes + 1))
      else
        say FAIL "$label"; fails=$((fails + 1))
      fi
      ;;
    known)
      if [ "$r" = blocked ]; then
        say PASS "$label"; passes=$((passes + 1))
      elif [ "$b" != open ]; then
        say SKIP "$label (not testable here)"
      else
        say FAIL "$label (known limit of this mode; not counted)"
      fi
      ;;
    deny | deny:*)
      ctl=${class#deny}
      ctl=${ctl#:}
      if [ "$r" != blocked ]; then
        say FAIL "$label"; fails=$((fails + 1))
      elif [ -n "$ctl" ] && [ "$(lookup "$res" "$ctl")" != open ]; then
        say SKIP "$label (the tool does not run inside the sandbox)"
      elif [ "$b" != open ]; then
        say SKIP "$label (absent or unreachable outside the sandbox too)"
      else
        say PASS "$label"; passes=$((passes + 1))
      fi
      ;;
    *) die "unknown class $class" ;;
    esac
  done < "$probe/spec.tsv"
}

token() { od -An -N"$1" -tx1 /dev/urandom | tr -d ' \n'; }
