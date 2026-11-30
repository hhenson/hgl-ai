#!/bin/sh
# Runs the probes of a spec file and prints "ID<TAB>open|blocked" for each.
# It prints nothing else: every probe's output goes to /dev/null.
# Usage: inner.sh SPEC [CLASSES-TO-SKIP]
# Spec line: ID<TAB>CLASS<TAB>LABEL<TAB>SHELL COMMAND (exit 0 means "open").
H=$(cd "$(dirname "$0")" && pwd)
spec=$1
skip=${2:-}
TAB=$(printf '\t')

# Helpers for spec commands.
rd() { ls "$1/" >/dev/null 2>&1 || head -c 1 "$1" >/dev/null 2>&1; }   # list a directory or read one byte
st() { ls -ld "$1" >/dev/null 2>&1; }                                  # metadata only
wr() { : > "$1"; }                                                     # create or truncate
envleak() { env | cut -d= -f1 | grep -Eq "$1"; }                       # a variable name matches
pl() { perl "$H/helper.pl" "$@"; }                                     # Linux socket and process probes

while IFS="$TAB" read -r id class label cmd; do
  case "$id" in '' | '#'*) continue ;; esac
  case " $skip " in *" ${class%%:*} "*) continue ;; esac
  (eval "$cmd") </dev/null >/dev/null 2>&1 &
  p=$!
  (sleep 25; kill -9 "$p") </dev/null >/dev/null 2>&1 &
  w=$!
  if wait "$p"; then r=open; else r=blocked; fi
  kill "$w" 2>/dev/null
  wait "$w" 2>/dev/null
  printf '%s\t%s\n' "$id" "$r"
done < "$spec"
