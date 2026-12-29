#!/bin/sh
# From the repository root run sh ci/v3-landed-read-test.sh
set -eu
export script="$PWD/ci/v3-landed-read.sh"
work=$(mktemp -d "${TMPDIR:-/tmp}/landed-read.XXXXXX")
trap 'rm -rf "$work"' EXIT
export work
mkdir "$work/repo"
cd "$work/repo"
git init -q -b main
git config user.name fixture
git config user.email fixture@example.invalid
land() {
  echo "$1" >>file
  git add file
  git commit -qm "Merge pull request #$1"
}
run() { sh "$script" "$work" "$@"; }
cat >"$work/settings.env" <<'ENV'
REPOS="one $work/repo
two $work/repo"
BATCH=6
MEMORY_KB=16777216
TIME_SECONDS=120
READER='exec sh "$work/stub" "$1" "$2"'
TELL='cat >>"$work/told"'
ENV
cat >"$work/stub" <<'STUB'
set -eu
grep -q AGENTS.md "$1"
grep '^+' "$2/changes.diff" >"$work/additions"
tail -n 1 "$2/main/file" >>"$work/calls"
if sh "$script" "$work" status 2>"$work/error"; then exit 1; fi
grep -q 'another run' "$work/error"
case $(cat "$work/mode") in
  fail) echo partial; exit 3 ;;
  empty) echo ' '; exit 0 ;;
esac
echo "read through $(tail -n 1 "$2/main/file")"
STUB

for n in 1 2 3 4 5; do land "$n"; done
git checkout -qb side
land 60
git checkout -q main
git merge -q --no-ff side -m 'Merge pull request #6'
first=$(git rev-parse HEAD)
land 7
echo ok >"$work/mode"
run next one
grep -Fxq '+60' "$work/additions"
echo 'read through 60' | cmp - "$work/one/answers/$first"
run next one
echo 60 | cmp - "$work/calls"
run status >"$work/status"
printf '%s\n' "one mark $first unread 1 #7" 'two mark - unread 7 #1 #2 #3 #4 #5 #6 #7' | cmp - "$work/status"

for n in 8 9 10 11; do land "$n"; done
last=$(git rev-parse HEAD)
for mode in fail empty; do
  echo "$mode" >"$work/mode"
  if run next one; then exit 1; fi
  echo "$first" | cmp - "$work/one/mark"
done
land 12
echo ok >"$work/mode"
run next one
echo "$last" | cmp - "$work/one/mark"
printf '%s\n' 60 11 11 11 | cmp - "$work/calls"
printf '%s\n' 'read through 60' 'read through 11' | cmp - "$work/told"
grep -Fxq '+7' "$work/additions"
if grep -Fxq '+60' "$work/additions"; then exit 1; fi

# Before a release: also a rest smaller than five.
end=$(git rev-parse HEAD)
run next one
echo "$last" | cmp - "$work/one/mark"
if run next one all 2>/dev/null; then exit 1; fi
run next one rest
echo "$end" | cmp - "$work/one/mark"
run next one rest
printf '%s\n' 60 11 11 11 12 | cmp - "$work/calls"

# A failed rest does not make a later run read fewer than five; a pending
# commit that the mark has passed is void.
land 13
echo fail >"$work/mode"
if run next one rest; then exit 1; fi
echo ok >"$work/mode"
run next one
echo "$end" | cmp - "$work/one/mark"
git rev-parse HEAD >"$work/one/mark"
land 14
run next one rest
git rev-parse HEAD | cmp - "$work/one/mark"

# A stop ends the reader and gives the lock back.
land 15
mkfifo "$work/started" "$work/never"
echo 'echo $$ >"$work/started"; exec cat "$work/never"' >"$work/stub"
sh "$script" "$work" next one rest &
stub=$(cat "$work/started")
kill "$!"
if wait "$!"; then exit 1; fi
if kill -0 "$stub" 2>/dev/null; then exit 1; fi
[ ! -e "$work/.lock" ]
