#!/bin/sh
# `hgl-ai checks change` as the tests play it, by cmd.checks.change.v1: the areas
# of the request's paths. Two areas pass only as the kit's dependencies with locks
# of units. `checks-answer` beside it replaces the answer.
set -eu
request=$(cat)
[ "$*" = 'change --json --request -' ] || exit 1
here=${0%/*}
if [ -f "$here/checks-answer" ]; then
  cat "$here/checks-answer"
  exit 0
fi
paths=$(printf '%s\n' "$request" | grep -oE '"([^"\\]|\\.)*":"(before|after)"' |
  sed 's/":".*//; s/^"//' | sort -u)
areas=$(printf '%s\n' "$paths" | sed -n \
  -e 's|^units/\([^/]*\)/.*|units/\1|p;t' -e 's|^\(kit\)/.*|\1|p;t' \
  -e 's|^\(contracts\)/.*|\1|p;t' -e 's|..*|other|p' | sort -u)
list=$(printf '%s\n' "$areas" | sed -n 's|..*|"&"|p' | paste -sd, -)
if [ "$(printf '%s\n' "$areas" | wc -l)" -gt 1 ] &&
  printf '%s\n' "$paths" | grep -Evq '^kit/Cargo\.(toml|lock)$|^units/[^/]*/Cargo\.lock$'; then
  printf '{"areas":[%s],"findings":[{"rule":"one-area","file":"x","message":"two areas"}]}\n' "$list"
  exit 3
fi
printf '{"areas":[%s],"findings":[]}\n' "$list"
