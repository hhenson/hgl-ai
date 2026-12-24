#!/usr/bin/env bash
# release-run.sh against a scripted `gh`, `curl`, `sleep` and `date` and local git
# repositories: no network, no sign-in, no real time. The operator's three scripts are
# stand-ins with their interface: the arguments, the last line and the exit status.
#   TMPDIR=... bash tooling/test-release-run.sh [GROUP ...]   (no GROUP: all, side by side)
set -euo pipefail
tooling=$(cd "$(dirname "$0")" && pwd)
root=$(mktemp -d "${TMPDIR:?Set TMPDIR for the test}/release-run-test.XXXXXX")
trap 'rm -rf "$root"' EXIT

export STUB=$root/stub REAL_DATE REAL_PATH=$PATH
REAL_DATE=$(command -v date)
export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1
export GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=t@example.invalid GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=t@example.invalid
mkdir -p "$root/bin" "$root/kit" "$root/install"

# --- What stands in for GitHub ---------------------------------------------------------------
# $STUB/github/REPO.git   the repositories; tap pull requests are in $STUB/pulls.json
# $STUB/releases/REPO-V   a published release        $STUB/runs/REPO   workflow runs
# $STUB/log               each change, in order      $STUB/clock       the time
# $STUB/on-gh, on-sync    what else happens at a call of gh, or at the end of a sync
# $STUB/crash             the change after which release-run.sh is killed
cat > "$root/bin/lib.sh" <<'LIB'
set -euo pipefail
clock() { cat "$STUB/clock"; }
hub() { git -C "$STUB/github/$1.git" "${@:2}"; }
sha() { sha256sum | cut -d' ' -f1; }
# changed WHAT: log it, and end the run under test there if the test asks for it.
changed() {
  echo "$1" >> "$STUB/log"
  if [[ -f $STUB/crash && $(cat "$STUB/crash") == "$1" ]]; then
    rm "$STUB/crash"
    kill -9 "$(cat "$STUB/pid")"
    exit 137
  fi
}
# start_run REPO EVENT V COMMIT: a workflow run that starts later and ends later still.
start_run() {
  local id
  id=$(($(cat "$STUB/next") + 1))
  echo "$id" > "$STUB/next"
  echo "$id $2 $3 $4 $(($(clock) + 60)) $(($(clock) + 1500))" >> "$STUB/runs/$1"
}
publish() { # publish REPO V NAMES...
  local repo=$1 v=$2 name assets='[]' digest
  shift 2
  for name in "$@"; do
    digest=$(printf '%s' "$name" | sha)
    [[ ! -f $STUB/lost || $(cat "$STUB/lost") != "$name" ]] || continue
    assets=$(jq -c --arg n "$name" --arg d "sha256:$digest" --arg u "https://hub.example/$repo/$v/$name" \
      '. + [{name: $n, digest: $d, state: "uploaded", size: 7, browser_download_url: $u}]' <<< "$assets")
  done
  jq -n --argjson a "$assets" '{draft: false, assets: $a}' > "$STUB/releases/$repo-$v"
}
formula() { # formula NAME V WRONG: a formula of the compiler
  local name=$1 v=$2 asset
  digest() { printf '%s' "$1" | sha; }
  echo "class X < Formula"
  echo '  homepage "https://hub.example/hgl-compiler"'
  for asset in "$name-$v-macos-arm64.tar.gz" "$name-$v-linux-x86_64.tar.gz"; do
    echo "    url \"https://hub.example/hgl-compiler/$v/$asset\""
    echo "    sha256 \"$(digest "$asset$3")\""
  done
  if [[ $name == hgl ]]; then
    echo "  bottle do"
    echo "    root_url \"https://hub.example/hgl-compiler/$v\""
    echo "    sha256 cellar: :any, arm64_tahoe: \"$(digest "hgl-$v.arm64_tahoe.bottle.tar.gz$4")\""
    echo "  end"
  fi
  echo end
}
# commit REPO PARENT FILE=TEXTFILE...: prints a commit with those files over its parent's.
commit() {
  local repo=$1 parent=$2 f index
  shift 2
  index=$(mktemp -u "$STUB/index.XXXXXX")
  export GIT_INDEX_FILE=$index
  hub "$repo" read-tree "$parent"
  for f in "$@"; do
    hub "$repo" update-index --add --cacheinfo "100644,$(hub "$repo" hash-object -w "${f#*=}"),${f%%=*}"
  done
  hub "$repo" commit-tree "$(hub "$repo" write-tree)" -p "$parent" -m change
  rm "$index"
  unset GIT_INDEX_FILE
}
# pull V FILE=TEXTFILE...: the tap's open pull request has those files at a new head.
pull() {
  local head
  head=$(commit homebrew-hgraph main "${@:2}")
  jq -nc --arg h "$head" --arg b "example:codex/hgl-$1" \
    '[{number: 7, state: "open", merged_at: null, merge_commit_sha: null, head: {sha: $h, label: $b}}]' > "$STUB/pulls.json"
}
# files_of HEAD: the files that a head of the tap changes, as GitHub lists them.
files_of() {
  hub homebrew-hgraph diff -z --name-only "$1^" "$1" |
    jq -Rsc 'split("\u0000") | map(select(. != "") | {filename: ., status: "modified"})'
}
# settle: what the finished runs have published by now.
settle() {
  local repo id event v commit start end a files=()
  for repo in hgraph hgl-compiler hgl_jetbrains_plugin; do
    [[ -f $STUB/runs/$repo ]] || continue
    while read -r id event v commit start end; do
      [[ $(clock) -ge $end && ! -f $STUB/settled-$id && ! -f $STUB/fail-run ]] || continue
      : > "$STUB/settled-$id"
      case $repo in
        hgraph) echo "$v" > "$STUB/index" ;;
        hgl_jetbrains_plugin) publish "$repo" "$v" "hgl-jetbrains-plugin-$v.zip" ;;
        hgl-compiler)
          files=("hgl-$v.arm64_tahoe.bottle.tar.gz")
          for a in hgl hgl-debug; do
            for p in macos-arm64 linux-x86_64; do files+=("$a-$v-$p.tar.gz" "$a-$v-$p.tar.gz.sha256"); done
          done
          publish "$repo" "$v" "${files[@]}"
          formula hgl "$v" '' "$(cat "$STUB/wrong-bottle" 2> /dev/null || true)" > "$STUB/hgl.rb"
          formula hgl-debug "$v" "$(cat "$STUB/wrong-sum" 2> /dev/null || true)" '' > "$STUB/hgl-debug.rb"
          files=(Formula/hgl.rb="$STUB/hgl.rb" Formula/hgl-debug.rb="$STUB/hgl-debug.rb")
          [[ ! -f $STUB/extra-file ]] || files+=("$(cat "$STUB/extra-file")=$STUB/hgl.rb")
          pull "$v" "${files[@]}" ;;
      esac
    done < "$STUB/runs/$repo"
  done
}
LIB
cat > "$root/bin/sleep" <<'BIN'
#!/usr/bin/env bash
. "$(dirname "$0")/lib.sh"
echo $(($(clock) + $1)) > "$STUB/clock"
if [[ -f $STUB/on-sleep ]]; then . "$STUB/on-sleep"; fi
BIN
cat > "$root/bin/date" <<'BIN'
#!/usr/bin/env bash
exec "$REAL_DATE" -d "@$(cat "$STUB/clock")" "$@"
BIN
cat > "$root/bin/curl" <<'BIN'
#!/usr/bin/env bash
. "$(dirname "$0")/lib.sh"
url=${*: -1}
v=${url%/json} v=${v##*/}
project=${url%/"$v"/json} project=${project##*/}
: > "$STUB/index-read"
[[ $(cat "$STUB/index" 2> /dev/null) == "$v" && ! -f $STUB/no-index ]] || { echo 'curl: (22) 404' >&2; exit 22; }
n=${project//-/_}
jq -n --arg n "$n-$v" '{urls: [{filename: "\($n).tar.gz"}, {filename: "\($n)-cp312-abi3-manylinux_2_28_x86_64.whl"},
  {filename: "\($n)-cp312-abi3-macosx_26_0_arm64.whl"}, {filename: "\($n)-cp312-abi3-win_amd64.whl"}]}' |
  if [[ -f $STUB/no-windows ]]; then jq 'del(.urls[3])'; else cat; fi
BIN
cat > "$root/bin/gh" <<'BIN'
#!/usr/bin/env bash
. "$(dirname "$0")/lib.sh"
[[ -z ${GH_TOKEN:-}${GITHUB_TOKEN:-} ]] || { echo 'gh: a token of the shell reached gh' >&2; exit 1; }
absent() { echo 'gh: Not Found (HTTP 404)' >&2; exit 1; }
if [[ -f $STUB/gh-down ]]; then
  n=$(cat "$STUB/gh-down")
  if [[ $n -gt 0 ]]; then echo $((n - 1)) > "$STUB/gh-down"; echo 'error connecting to api' >&2; exit 1; fi
fi
settle
if [[ -f $STUB/on-gh ]]; then . "$STUB/on-gh"; fi
case "$1 $2" in
  'auth status') [[ ! -f $STUB/signed-out ]] ;;
  'run list')
    declare -A o=()
    shift 2
    while (($#)); do o[$1]=$2; shift 2; done
    repo=${o[-R]#example/}
    out='[]'
    while read -r id event v commit start end; do
      [[ $event == "${o[--event]}" && $v == "${o[--branch]}" && $(clock) -ge $start ]] || continue
      status=in_progress conclusion=''
      if [[ $(clock) -ge $end ]]; then status=completed conclusion=success; [[ ! -f $STUB/fail-run ]] || conclusion=failure; fi
      out=$(jq -c --argjson i "$id" --arg v "$v" --arg c "$commit" --arg s "$status" --arg x "$conclusion" \
        '. + [{databaseId: $i, headBranch: $v, headSha: $c, status: $s, conclusion: $x}]' <<< "$out")
    done < <(cat "$STUB/runs/$repo" 2> /dev/null)
    echo "$out" ;;
  'pr merge')
    [[ "$*" == "pr merge 7 -R example/homebrew-hgraph --merge --admin --match-head-commit "* ]]
    head=$(jq -r '.[0].head.sha' "$STUB/pulls.json")
    if [[ -f $STUB/head-moves || ${*: -1} != "$head" ]]; then echo 'Head branch was modified' >&2; exit 1; fi
    m=$(hub homebrew-hgraph commit-tree "$head^{tree}" -p main -p "$head" -m merge)
    hub homebrew-hgraph update-ref refs/heads/main "$m"
    jq -c --arg m "$m" '.[0] += {state: "closed", merged_at: "now", merge_commit_sha: $m}' "$STUB/pulls.json" > "$STUB/pulls.new"
    mv "$STUB/pulls.new" "$STUB/pulls.json"
    changed 'tap merged' ;;
  'api '*)
    if [[ $2 == -X ]]; then
      [[ $3 == POST && $4 == repos/example/*/git/refs && $5 == -f && $6 == ref=refs/tags/* && $7 == -f && $8 == sha=* ]]
      repo=${4#repos/example/} repo=${repo%%/*} v=${6##*/} c=${8#sha=}
      hub "$repo" update-ref "refs/tags/$v" "$c" "$(printf '0%.0s' {1..40})"
      start_run "$repo" push "$v" "$c"
      changed "$repo tagged"
      exit
    fi
    path=${*: -1}
    case $path in
      user) echo '{"login": "example"}'; exit ;;
      repos/example/*) path=${path#repos/example/} ;;
      *) echo "gh: unscripted $path" >&2; exit 1 ;;
    esac
    repo=${path%%/*} path=${path#*/}
    case $path in
      git/matching-refs/tags/*)
        hub "$repo" for-each-ref --format='{"ref":"%(refname)","object":{"sha":"%(objectname)"}}' "refs/tags/${path##*/}*" | jq -s . ;;
      "$repo") jq -n --arg u "$STUB/github/$repo.git" '{clone_url: $u}' ;;
      compare/*)
        if [[ $repo == homebrew-hgraph ]]; then
          [[ ! -f $STUB/files ]] || { cat "$STUB/files"; exit; }
          files_of "${path#compare/main...}" | jq -c '{status: "ahead", files: .}'
          exit
        fi
        c=${path#compare/} c=${c%%...*}
        hub "$repo" cat-file -e "$c" 2> /dev/null || absent
        if hub "$repo" merge-base --is-ancestor "$c" main; then echo '{"status": "ahead"}'; else echo '{"status": "diverged"}'; fi ;;
      releases/tags/*)
        [[ ! -f $STUB/no-release ]] || absent
        cat "$STUB/releases/$repo-${path##*/}" 2> /dev/null || absent ;;
      pulls\?*)
        head=${path#*head=} head=${head%%&*}
        jq -c --arg h "$head" '[.[] | select(.head.label == $h)]' "$STUB/pulls.json" ;;
      pulls/7/files*)
        # While it is open, these are the files of the branch as it is now, not of the head
        # that was read: here the branch has just moved to a harmless one.
        if [[ $(jq -r '.[0].state' "$STUB/pulls.json") == open ]]; then
          echo '[{"filename": "Formula/hgl.rb", "status": "modified"}]'
          exit
        fi
        # Two pages, as gh prints them: one array after the other.
        files_of "$(jq -r '.[0].head.sha' "$STUB/pulls.json")" | jq -c '.[] | [.]' ;;
      commits/*/check-runs*)
        # They end a minute after the first look at this head.
        c=${path#commits/} c=${c%%/*}
        [[ -f $STUB/check-$c ]] || echo $(($(clock) + 60)) > "$STUB/check-$c"
        status=in_progress conclusion=null
        if [[ $(clock) -ge $(cat "$STUB/check-$c") ]]; then : > "$STUB/checked"; status=completed conclusion='"success"'; [[ ! -f $STUB/fail-check ]] || conclusion='"failure"'; fi
        [[ ! -f $STUB/stuck-check ]] || status=in_progress conclusion=null
        # Two pages. An older run, the run that counts, one of another name, and two later ones
        # that passed and do not count: from another app, and at another head.
        jq -n --arg h "$c" --arg s "$status" --argjson x "$conclusion" '
          def run($id; $name; $app; $head; $status; $end):
            {id: $id, name: $name, app: {slug: $app}, head_sha: $head, status: $status, conclusion: $end};
          {check_runs: [run(1; "linux-formula"; "github-actions"; $h; "completed"; "cancelled"),
            run(9; "other"; "github-actions"; $h; "queued"; null)]},
          {check_runs: [run(2; "linux-formula"; "github-actions"; $h; $s; $x),
            run(50; "linux-formula"; "another"; $h; "completed"; "success"),
            run(60; "linux-formula"; "github-actions"; "0" * 40; "completed"; "success")]}' |
          if [[ -f $STUB/no-check ]]; then jq '.check_runs |= map(select(.id > 2))'; else cat; fi ;;
      contents/*) hub "$repo" show "${path##*ref=}:$(p=${path#contents/}; echo "${p%%\?*}")" ;;
      *) echo "gh: unscripted $path" >&2; exit 1 ;;
    esac ;;
  *) echo "gh: unscripted $*" >&2; exit 1 ;;
esac
BIN

# --- What stands in for the operator's three scripts -------------------------------------------
cat > "$root/kit/release-forge.sh" <<'KIT'
#!/usr/bin/env bash
. "$(dirname "$0")/../bin/lib.sh"
die() { echo "STOP: $*"; exit 1; }
R=$1 V=$2 SHA=${4:-}
if read -r; then die 'it was given an answer'; fi
[[ ! -f $STUB/forge-refuses ]] || die "the version bump is not landed$(cat "$STUB/forge-refuses")"
hub "$R" rev-parse -q --verify "refs/tags/$V" > /dev/null && die "the tag $V already exists on GitHub"
git -C "$STUB/forge/$R.git" merge-base --is-ancestor "$SHA" main || die "the expected cut $SHA is not on the forge"
[[ $3 != --go ]] || die 'its --go tags the sync commit, not the cut'
hub "$R" fetch -q "$STUB/forge/$R.git" main
for c in $(hub "$R" rev-list "$SHA..main"); do
  p=$(hub "$R" rev-parse -q --verify "$c^2") || die "GitHub's main holds ${c:0:8}, which is not a sync merge"
  hub "$R" merge-base --is-ancestor "$p" "$SHA" || die "${c:0:8}'s forge parent is not on the forge's main"
done
echo 'dry run: add --go to sync and tag'
KIT
cat > "$root/kit/github-sync.sh" <<'KIT'
#!/usr/bin/env bash
. "$(dirname "$0")/../bin/lib.sh"
[[ $1 == --go ]]
moved=0 refused=0
for R in hgraph hgl-compiler hgl_jetbrains_plugin; do
  if [[ -f $STUB/no-sync ]]; then echo "$R: REFUSED: GitHub moved on its own"; refused=$((refused + 1)); continue; fi
  hub "$R" fetch -q "$STUB/forge/$R.git" main
  f=$(hub "$R" rev-parse FETCH_HEAD)
  if hub "$R" merge-base --is-ancestor "$f" main; then echo "$R: in sync"; continue; fi
  hub "$R" update-ref refs/heads/main "$(hub "$R" commit-tree "$f^{tree}" -p main -p "$f" -m sync)"
  echo "$R: synced"
  moved=$((moved + 1))
done
[[ $moved == 0 ]] || changed 'mains synced'
if [[ -f $STUB/on-sync ]]; then . "$STUB/on-sync"; fi
echo "done: $moved synced, $refused need attention"
KIT
cat > "$root/kit/release-plugin.sh" <<'KIT'
#!/usr/bin/env bash
. "$(dirname "$0")/../bin/lib.sh"
die() { echo "STOP: $*"; exit 1; }
R=hgl_jetbrains_plugin V=$1 GO=0
shift
if [[ $1 == --go ]]; then GO=1; shift; fi
[[ ! -f $STUB/plugin-refuses ]] || die "the forge's main does not record $V: run next_release.py, then run github-sync.sh --go, then again"
hub "$R" merge-base --is-ancestor "$1" main 2> /dev/null || die "GitHub main does not contain $1: run bash ~/x/github-sync.sh --go first, then again"
if t=$(hub "$R" rev-parse -q --verify "refs/tags/$V"); then
  [[ $t == "$1" && ! -f $STUB/releases/$R-$V ]] || die "the tag $V already exists"
fi
[[ $GO == 1 ]] || { echo 'dry run: nothing changed'; exit 0; }
if [[ -z $t ]]; then hub "$R" update-ref "refs/tags/$V" "$1"; changed "$R tagged"; fi
publish "$R" "$V"
start_run "$R" release "$V" "$1"
changed "$R released"
echo "published release $V. Tell the operator."
KIT
chmod +x "$root"/bin/*

# --- The test's own -------------------------------------------------------------------------------
cp "$tooling/release-run.sh" "$tooling/release-run.conf" "$root/install/"
run_sh=$root/install/release-run.sh
declare -A cut
fresh() { # each repository: a base on both sides, then the cut and a later landing on the forge
  local r w=$root/work
  rm -rf "$STUB" "$w" "$root/install/release-run.log"
  mkdir -p "$STUB/github" "$STUB/forge" "$STUB/releases" "$STUB/runs"
  echo 1800000000 > "$STUB/clock"
  echo 100 > "$STUB/next"
  echo '[]' > "$STUB/pulls.json"
  : > "$STUB/log"
  for r in hgraph hgl-compiler hgl_jetbrains_plugin homebrew-hgraph; do
    git init -q -b main "$w"
    mkdir "$w/Formula"
    echo old | tee "$w/Formula/hgl.rb" "$w/Formula/hgl-debug.rb" "$w/Formula/other.rb" > "$w/file"
    git -C "$w" add . && git -C "$w" commit -qm base
    git clone -q --bare "$w" "$STUB/github/$r.git"
    if [[ $r == homebrew-hgraph ]]; then
      git clone -q --bare "$w" "$STUB/forge/$r.git"
      printf '#!/usr/bin/env bash\n. "%s/bin/lib.sh"\nchanged "tap on the forge"\n' "$root" > "$STUB/forge/$r.git/hooks/post-receive"
      chmod +x "$STUB/forge/$r.git/hooks/post-receive"
      rm -rf "$w"
      continue
    fi
    echo cut > "$w/file" && git -C "$w" commit -qam cut
    cut[$r]=$(git -C "$w" rev-parse HEAD)
    echo later > "$w/file" && git -C "$w" commit -qam later
    git clone -q --bare "$w" "$STUB/forge/$r.git"
    printf '#!/usr/bin/env bash\n. "%s/bin/lib.sh"\nchanged "%s tag back"\n' "$root" "$r" > "$STUB/forge/$r.git/hooks/post-receive"
    # shellcheck disable=SC2016 # the hook expands it
    printf '#!/usr/bin/env bash\n[[ ! -f $STUB/no-tag-back ]] || { echo "no tags today" >&2; exit 1; }\n' > "$STUB/forge/$r.git/hooks/pre-receive"
    chmod +x "$STUB/forge/$r.git/hooks/"{post,pre}-receive
    rm -rf "$w"
  done
  printf 'scripts_dir = %s\nforge_url = %s\n' "$root/kit" "$STUB/forge" > "$root/install/release-run.local.conf"
}
# go ARGS: run it; its exit is in rc, what it said in $STUB/out.
go() {
  rc=0
  # shellcheck disable=SC2016 # the inner shell writes its own process
  { GH_TOKEN=agent PATH="$root/bin:$REAL_PATH" bash -c 'echo $$ > "$STUB/pid"; exec bash "$@"' _ "$run_sh" "$@" > "$STUB/out" 2>&1; } 2> /dev/null || rc=$?
  # A stand-in that outlives a killed run has the lock: this waits for its end.
  flock "$root/install" true
}
fail() { echo "FAIL: $case: $*"; echo '--- said'; cat "$STUB/out"; echo '--- changes'; cat "$STUB/log"; exit 1; }
ok() { [[ $rc == 0 ]] || fail "exit $rc"; }
said() { grep -qF -- "$1" "$STUB/out" || fail "it did not say: $1"; }
stopped() { # stopped TEXT: one line with it and the command to go on with
  [[ $rc == 1 ]] || fail "exit $rc, not 1"
  [[ $(grep -c '^STOP: ' "$STUB/out") == 1 ]] || fail 'not one STOP line'
  grep '^STOP: ' "$STUB/out" | grep -F -- "$1" | grep -qF "Go on with: " || fail "the STOP line does not say: $1"
  grep '^STOP: ' "$STUB/out" | grep -qF "bash $run_sh --go ${args[*]}" || fail 'the STOP line has not the command'
}
at_cut() { # at_cut REPO V: the tag is at the cut itself, on both sides
  local side
  for side in github forge; do
    [[ $(git -C "$STUB/$side/$1.git" rev-parse "refs/tags/$2") == "${cut[$1]}" ]] || fail "the tag of $1 on $side is not at the cut"
  done
}
changes() { # changes LINE...: exactly these, in this order
  [[ $(cat "$STUB/log") == "$(printf '%s\n' "$@")" ]] || fail "changes are not: $*"
}
logged() { # logged REPO STEP...: one line each
  local r=$1 s
  shift
  for s in "$@"; do
    [[ $(grep -cE "^2027-[0-9T:-]+Z $r [0-9.]+ [0-9a-f]+ $s: " "$root/install/release-run.log") == 1 ]] || fail "the log has not one line for $r $s"
  done
}
begin() { case=$1; fresh; args=(); }
hgraph() { args+=("hgraph=0.9.42@${cut[hgraph]}"); }
compiler() { args+=("hgl-compiler=2026.12.11@${cut[hgl-compiler]}"); }
plugin() { args+=("hgl_jetbrains_plugin=2026.12.12@${cut[hgl_jetbrains_plugin]}"); }
steps=(forge-release workflow files tag-back)
all_compiler=('mains synced' 'hgl-compiler tagged' 'tap merged' 'tap on the forge' 'hgl-compiler tag back')
all_plugin=('mains synced' 'hgl_jetbrains_plugin tagged' 'hgl_jetbrains_plugin released' 'hgl_jetbrains_plugin tag back')
all_hgraph=('mains synced' 'hgraph tagged' 'hgraph tag back')
# The first release syncs every main, so the others find GitHub's past their cut.
all_three=("${all_hgraph[@]}" "${all_compiler[@]:1}" "${all_plugin[@]:1}")

whole() {
  begin 'a fresh release of all three, in the order given'
  hgraph; compiler; plugin
  # The tag of another release, which is not published yet.
  git -C "$STUB/github/hgl_jetbrains_plugin.git" update-ref refs/tags/2026.12.1 main
  go --go "${args[@]}"
  ok
  changes "${all_three[@]}"
  [[ $(git -C "$STUB/forge/hgl_jetbrains_plugin.git" tag) == 2026.12.12 ]] || fail 'the forge has the tag of another release'
  at_cut hgraph 0.9.42
  at_cut hgl-compiler 2026.12.11
  at_cut hgl_jetbrains_plugin 2026.12.12
  [[ $(git -C "$STUB/forge/homebrew-hgraph.git" rev-parse main) == $(git -C "$STUB/github/homebrew-hgraph.git" rev-parse main) ]] ||
    fail 'the forge has not the tap'
  logged hgraph github-sync "${steps[@]}"
  logged hgl-compiler "${steps[@]}" tap tap-back
  logged hgl_jetbrains_plugin plugin-release workflow files tag-back
  said 'run_minutes = 120, poll_seconds = 30'
  said 'waiting: the check linux-formula of pull request #7 of homebrew-hgraph is in_progress (run_minutes = 120'

  case='again after the end: nothing is done twice'
  go --go "${args[@]}"
  ok
  changes "${all_three[@]}"
  logged hgl-compiler "${steps[@]}" tap tap-back

  begin 'a dry run changes nothing'
  compiler; plugin
  go "${args[@]}"
  ok
  changes ''
  [[ ! -e $root/install/release-run.log ]] || fail 'it wrote the log'
  said 'forge-release: would: tag the cut'
  said 'before it: bring GitHub'
  said 'tap-back: would follow'
  : > "$STUB/forge-refuses"
  go "${args[@]}"
  [[ $rc == 1 ]] || fail "exit $rc of a dry run that found a stop"
  said 'the version bump is not landed'
  said 'hgl_jetbrains_plugin 2026.12.12, plugin-release: would'
}

killed_compiler() {
  # Killed right after each change, it goes on where it was, and each change is made once.
  for point in "${all_compiler[@]}"; do
    begin "killed after '$point'"
    compiler
    echo "$point" > "$STUB/crash"
    go --go "${args[@]}"
    [[ $rc == 137 ]] || fail "exit $rc: it was not killed"
    go --go "${args[@]}"
    ok
    changes "${all_compiler[@]}"
    logged hgl-compiler "${steps[@]}" tap tap-back
  done
}

killed_plugin() {
  for point in "${all_plugin[@]}"; do
    begin "killed after '$point'"
    plugin
    echo "$point" > "$STUB/crash"
    go --go "${args[@]}"
    [[ $rc == 137 ]] || fail "exit $rc: it was not killed"
    go --go "${args[@]}"
    ok
    changes "${all_plugin[@]}"
    logged hgl_jetbrains_plugin plugin-release workflow files tag-back
  done
}

past_the_cut() {
  begin "GitHub's main is past the cut"
  compiler
  hub=$STUB/github/hgl-compiler.git
  git -C "$hub" fetch -q "$STUB/forge/hgl-compiler.git" main
  later=$(git -C "$hub" rev-parse FETCH_HEAD)
  git -C "$hub" update-ref refs/heads/main "$(git -C "$hub" commit-tree "$later^{tree}" -p main -p "$later" -m sync)"
  go "${args[@]}"
  ok
  said "GitHub's main is past the cut and holds it"
  changes ''
  go --go "${args[@]}"
  ok
  changes "${all_compiler[@]:1}"
  at_cut hgl-compiler 2026.12.11

  begin "GitHub's main has other commits and not the cut"
  compiler
  hub=$STUB/github/hgl-compiler.git
  git -C "$hub" update-ref refs/heads/main "$(git -C "$hub" commit-tree 'main^{tree}' -p main -m foreign)"
  go --go "${args[@]}"
  stopped 'which is not a sync merge'
  changes ''

  begin 'a sync that does not bring the cut'
  compiler
  : > "$STUB/no-sync"
  go --go "${args[@]}"
  stopped "GitHub's main does not hold the cut"
  stopped 'REFUSED: GitHub moved on its own'
  changes ''

  begin 'past the cut, and the cut is refused for another reason'
  compiler
  git -C "$STUB/github/hgl-compiler.git" fetch -q "$STUB/forge/hgl-compiler.git" +main:main
  : > "$STUB/forge-refuses"
  go --go "${args[@]}"
  stopped 'the version bump is not landed'
  changes ''

  begin "the forge's tap has a commit of its own"
  compiler
  tap=$STUB/forge/homebrew-hgraph.git
  git -C "$tap" update-ref refs/heads/main "$(git -C "$tap" commit-tree 'main^{tree}' -p main -m own)"
  go --go "${args[@]}"
  stopped 'no fast-forward is possible'
  changes "${all_compiler[@]:0:3}"
}

wrong_tag() {
  begin 'killed while it waits for the workflow'
  compiler
  # shellcheck disable=SC2016 # the scripted sleep expands it
  echo 'rm "$STUB/on-sleep"; kill -9 "$(cat "$STUB/pid")"' > "$STUB/on-sleep"
  go --go "${args[@]}"
  [[ $rc == 137 ]] || fail "exit $rc: it was not killed"
  go --go "${args[@]}"
  ok
  changes "${all_compiler[@]}"

  begin 'a tag at the wrong commit'
  compiler
  hub=$STUB/github/hgl-compiler.git
  git -C "$hub" update-ref refs/tags/2026.12.11 main
  go --go "${args[@]}"
  stopped 'on GitHub, not at the cut'
  changes ''

  begin 'a tag at another commit with the files of the cut'
  compiler
  hub=$STUB/github/hgl-compiler.git
  git -C "$hub" fetch -q "$STUB/forge/hgl-compiler.git" main
  git -C "$hub" update-ref refs/tags/2026.12.11 "$(git -C "$hub" commit-tree "${cut[hgl-compiler]}^{tree}" -p "${cut[hgl-compiler]}" -m sync)"
  go --go "${args[@]}"
  stopped 'on GitHub, not at the cut'
  changes ''

  begin 'another tag of that version on the forge'
  compiler
  git -C "$STUB/forge/hgl-compiler.git" update-ref refs/tags/2026.12.11 main
  go --go "${args[@]}"
  stopped 'the forge has the tag 2026.12.11 at'
  changes ''
  go "${args[@]}"
  [[ $rc == 1 ]] || fail "exit $rc of a dry run"
  said 'the forge has the tag 2026.12.11 at'
  begin 'the same for the plugin, whose own script tags and publishes'
  plugin
  git -C "$STUB/forge/hgl_jetbrains_plugin.git" update-ref refs/tags/2026.12.12 main
  go --go "${args[@]}"
  stopped 'the forge has the tag 2026.12.12 at'
  changes ''

  begin 'another tag of that version comes to the forge during the sync'
  compiler
  # shellcheck disable=SC2016 # the scripted sync expands it
  echo 'git -C "$STUB/forge/hgl-compiler.git" update-ref refs/tags/2026.12.11 main' > "$STUB/on-sync"
  go --go "${args[@]}"
  stopped 'the forge has the tag 2026.12.11 at'
  changes 'mains synced'
  begin 'the same for the plugin'
  plugin
  # shellcheck disable=SC2016 # the scripted sync expands it
  echo 'git -C "$STUB/forge/hgl_jetbrains_plugin.git" update-ref refs/tags/2026.12.12 main' > "$STUB/on-sync"
  go --go "${args[@]}"
  stopped 'the forge has the tag 2026.12.12 at'
  changes 'mains synced'

  begin 'another tag of that version comes to the forge during the release'
  compiler
  # shellcheck disable=SC2016 # the scripted sleep expands it
  echo 'git -C "$STUB/forge/hgl-compiler.git" update-ref refs/tags/2026.12.11 main' > "$STUB/on-sleep"
  go --go "${args[@]}"
  stopped 'the forge has the tag 2026.12.11 at'
  changes "${all_compiler[@]:0:2}"
  begin 'and during the checks of the tap'
  compiler
  # shellcheck disable=SC2016 # the scripted sleep expands it
  echo 'if compgen -G "$STUB/check-*" > /dev/null; then git -C "$STUB/forge/hgl-compiler.git" update-ref refs/tags/2026.12.11 main; fi' > "$STUB/on-sleep"
  go --go "${args[@]}"
  stopped 'the forge has the tag 2026.12.11 at'
  changes "${all_compiler[@]:0:2}"
}

scripts() {
  begin 'a forge that takes no tag'
  compiler
  : > "$STUB/no-tag-back"
  go --go "${args[@]}"
  stopped 'the forge did not take the tag 2026.12.11: remote: no tags today'
  rm "$STUB/no-tag-back"
  go --go "${args[@]}"
  ok
  begin 'a sync that was refused'
  plugin
  : > "$STUB/no-sync"
  go --go "${args[@]}"
  stopped 'REFUSED: GitHub moved on its own'
  changes ''

  begin 'a script that refuses, and no sync for another reason'
  compiler
  : > "$STUB/forge-refuses"
  go --go "${args[@]}"
  stopped 'release-forge.sh: the version bump is not landed'
  args=() && plugin
  : > "$STUB/plugin-refuses"
  go --go "${args[@]}"
  stopped 'does not record 2026.12.12'
  changes ''
}

tag_gone() {
  # The tag goes from GitHub after the files were seen: at the check of tag-back, and at its push.
  for look in 1 2; do
    begin "GitHub's tag is gone at look $look of tag-back"
    hgraph
    echo "$look" > "$STUB/looks"
    cat > "$STUB/on-gh" <<'GH'
if [[ -f $STUB/index-read && "$*" == *hgraph/git/matching-refs/* ]]; then
  n=$(($(cat "$STUB/looks") - 1))
  echo "$n" > "$STUB/looks"
  if [[ $n == 0 ]]; then hub hgraph update-ref -d refs/tags/0.9.42; fi
fi
GH
    go --go "${args[@]}"
    stopped 'tag-back: GitHub has no tag 0.9.42'
    # The STOP line alone: an absent tag is not taken for something to do.
    [[ $(grep -c 'tag-back: GitHub has no tag' "$STUB/out") == 1 ]] || fail 'it began to act without the tag'
    changes "${all_hgraph[@]:0:2}"
    [[ -z $(git -C "$STUB/forge/hgraph.git" tag) ]] || fail 'the forge has the tag'
  done
}

workflow() {
  begin 'a failed workflow, then its rerun'
  compiler
  : > "$STUB/fail-run"
  go --go "${args[@]}"
  stopped 'run 101 of release.yml ended as failure'
  said 'Go on with: gh run rerun 101 --failed -R example/hgl-compiler && bash'
  rm "$STUB/fail-run"
  go --go "${args[@]}"
  ok
  changes "${all_compiler[@]}"

  begin 'a run that never starts, and one that never ends'
  compiler
  echo 'sed -i "s/ [0-9]* [0-9]*$/ 9999999999 9999999999/" "$STUB/runs/hgl-compiler"' > "$STUB/on-sleep"
  go --go "${args[@]}"
  stopped 'lists no run of release.yml for 2026.12.11 yet after 10 minutes (run_start_minutes = 10)'
  echo 'sed -i "s/ [0-9]* [0-9]*$/ 1 9999999999/" "$STUB/runs/hgl-compiler"' > "$STUB/on-sleep"
  echo 'hgl-compiler.run_minutes = 30' >> "$root/install/release-run.local.conf"
  go --go "${args[@]}"
  stopped 'is in_progress after 30 minutes (run_minutes = 30)'
}

published() {
  begin 'a file that is not published'
  compiler
  echo hgl-debug-2026.12.11-linux-x86_64.tar.gz > "$STUB/lost"
  go --go "${args[@]}"
  stopped 'not published: hgl-debug-2026.12.11-linux-x86_64.tar.gz after 15 minutes'
  changes "${all_compiler[@]:0:2}"

  begin 'a version that is not on the package index'
  hgraph
  : > "$STUB/no-index"
  go --go "${args[@]}"
  stopped 'all of hgraph-web after 15 minutes (files_minutes = 15)'
  rm "$STUB/no-index"
  : > "$STUB/no-windows"
  go --go "${args[@]}"
  stopped 'not published: hgraph:*-0.9.42-*win_amd64.whl hgraph-kafka:'
  rm "$STUB/no-windows"
  go --go "${args[@]}"
  ok
  changes "${all_hgraph[@]}"

  begin 'a wrong checksum in the tap'
  compiler
  echo x > "$STUB/wrong-sum"
  go --go "${args[@]}"
  stopped 'Formula/hgl-debug.rb has the checksum'
  changes "${all_compiler[@]:0:2}"
  begin 'a wrong checksum of the bottle'
  compiler
  echo x > "$STUB/wrong-bottle"
  go --go "${args[@]}"
  stopped 'which is not that of a published file'
  changes "${all_compiler[@]:0:2}"
}

# formula_line LINE: the tap's pull request gets a new head, with LINE in Formula/hgl-debug.rb.
formula_line() (
  . "$root/bin/lib.sh"
  { sed '$d' "$STUB/hgl-debug.rb"; printf '%s\nend\n' "$1"; } > "$STUB/odd.rb"
  pull 2026.12.11 Formula/hgl.rb="$STUB/hgl.rb" Formula/hgl-debug.rb="$STUB/odd.rb"
)
tap() {
  begin 'a tap change that touches another file'
  compiler
  echo Formula/other.rb > "$STUB/extra-file"
  go --go "${args[@]}"
  stopped 'changes more than the formulas of 2026.12.11: "Formula/other.rb" (modified)'
  changes "${all_compiler[@]:0:2}"

  begin 'one file whose name is two allowed names with a line break'
  compiler
  printf 'Formula/hgl.rb\nFormula/hgl-debug.rb' > "$STUB/extra-file"
  go --go "${args[@]}"
  stopped 'changes more than the formulas of 2026.12.11: "Formula/hgl.rb\nFormula/hgl-debug.rb" (modified)'
  case='a list of files that cannot be read'
  for list in '{"status": "ahead"}' '{"files": []}' '{"files": ['; do
    echo "$list" > "$STUB/files"
    go --go "${args[@]}"
    stopped 'the files of pull request #7 of homebrew-hgraph could not be read'
  done
  changes "${all_compiler[@]:0:2}"

  begin 'a tap branch that moves after the check'
  compiler
  : > "$STUB/head-moves"
  go --go "${args[@]}"
  stopped 'was not merged: Head branch was modified'
  changes "${all_compiler[@]:0:2}"

  begin 'no published release, and no step that looked before'
  compiler
  echo 'hgl-compiler.steps = forge-release workflow tap tap-back tag-back' >> "$root/install/release-run.local.conf"
  : > "$STUB/no-release"
  go --go "${args[@]}"
  stopped 'tap: GitHub has no published release 2026.12.11'
  changes "${all_compiler[@]:0:2}"
}

lines() {
  local line sum url=https://hub.example/hgl-compiler/2026.12.11/hgl-debug-2026.12.11-macos-arm64.tar.gz
  sum=$(printf x | sha256sum | cut -d' ' -f1)
  begin 'lines of a formula that name an address or a checksum in another form'
  compiler
  : > "$STUB/fail-check"
  go --go "${args[@]}"
  stopped 'the check linux-formula'
  for line in "url(\"$url\")" "sha256(\"$sum\")" "  url \"$url\", using: :nounzip" "url \"$url\"; url \"https://other.example/x\"" \
    'mirror "https://other.example/x"' "root_url \"${url%/*}\", using: X" 'url' 'version "1"; url "https://other.example/x"' \
    'x "#{url "https://other.example/x"}"' '#{url "https://other.example/x"}'; do
    case="a formula with the line: $line"
    formula_line "$line"
    go "${args[@]}"
    [[ $rc == 1 ]] || fail "exit $rc"
    said 'Formula/hgl-debug.rb has a line that cannot be checked: '
  done
  case='control characters in a line of GitHub'
  formula_line "$(printf 'url "\033]0;x\007\302\233\342\200\256\r"  x')"
  go "${args[@]}"
  said 'cannot be checked: url "]0;x " x. Go on with: '
  case='control characters in what a script says'
  args=() && hgraph
  printf ' \033[2K\302\233' > "$STUB/forge-refuses"
  go "${args[@]}"
  said '  | STOP: the version bump is not landed [2K'
  ! LC_ALL=C grep -qP '[\x00-\x08\x0b-\x1f\x7f]|\xc2[\x80-\x9f]|\xe2\x80[\xaa-\xae]' "$STUB/out" || fail 'a control character is shown'
  case='words that are no address'
  args=() && compiler
  rm "$STUB/fail-check"
  formula_line "$(printf '# the url and its sha256\n  hgl-ai client install --hub <hub-url-from-server-install>')"
  go --go "${args[@]}"
  ok
  changes "${all_compiler[@]}"
}

checks() {
  begin "a check of the tap's pull request that failed"
  compiler
  : > "$STUB/fail-check"
  go --go "${args[@]}"
  stopped 'the check linux-formula of pull request #7 of homebrew-hgraph ended as failure (see: gh pr checks 7 -R example/homebrew-hgraph)'
  changes "${all_compiler[@]:0:2}"
  case='one that does not end, and one that does not start'
  mv "$STUB/fail-check" "$STUB/stuck-check"
  go --go "${args[@]}"
  stopped 'is in_progress after 120 minutes (run_minutes = 120)'
  mv "$STUB/stuck-check" "$STUB/no-check"
  go --go "${args[@]}"
  stopped 'GitHub lists no check linux-formula of pull request #7'
  stopped 'yet after 10 minutes (run_start_minutes = 10)'
  changes "${all_compiler[@]:0:2}"
  case='it says so in a dry run'
  go "${args[@]}"
  ok
  said 'these checks of that head must pass: linux-formula'

  begin 'a pull request that moves during its checks'
  compiler
  cat > "$STUB/on-sleep" <<'SLEEP'
if compgen -G "$STUB/check-*" > /dev/null; then
  rm "$STUB/on-sleep"
  echo '# more' >> "$STUB/hgl.rb"
  pull 2026.12.11 Formula/hgl.rb="$STUB/hgl.rb" Formula/hgl-debug.rb="$STUB/hgl-debug.rb"
fi
SLEEP
  go --go "${args[@]}"
  stopped 'pull request #7 of homebrew-hgraph moved from'
  changes "${all_compiler[@]:0:2}"
  go --go "${args[@]}"
  ok
  changes "${all_compiler[@]}"
}

checks_again() {
  # On the same head, while the rest is looked at once more after the first pass.
  for again in stuck fail; do
    begin "a check that is started again after it passed: $again"
    compiler
    echo "if [[ -f \$STUB/checked && \"\$*\" == *contents/* ]]; then : > \"\$STUB/$again-check\"; fi" > "$STUB/on-gh"
    go --go "${args[@]}"
    if [[ $again == stuck ]]; then
      stopped 'the check linux-formula of pull request #7 of homebrew-hgraph is in_progress. Go on with'
    else
      stopped 'the check linux-formula of pull request #7 of homebrew-hgraph ended as failure'
    fi
    changes "${all_compiler[@]:0:2}"
    rm "$STUB/on-gh" "$STUB/$again-check"
    go --go "${args[@]}"
    ok
    changes "${all_compiler[@]}"
  done
}

waits() {
  begin 'GitHub is away for some looks, then for too many'
  compiler
  # shellcheck disable=SC2016 # the scripted sleep expands it
  echo 'rm "$STUB/on-sleep"; echo 3 > "$STUB/gh-down"' > "$STUB/on-sleep"
  go --go "${args[@]}"
  ok
  begin 'GitHub is away for too many looks'
  compiler
  # shellcheck disable=SC2016 # the scripted sleep expands it
  echo 'echo 99 > "$STUB/gh-down"' > "$STUB/on-sleep"
  go --go "${args[@]}"
  stopped '5 times in a row; read_failures = 5'

  begin 'a setting changes during a wait; a bad value keeps the last good one'
  compiler
  conf=$root/install/release-run.local.conf
  echo 'poll_seconds = 45' >> "$conf"
  # The whole value: the file names the test's folder too, and that may hold any digits.
  cat > "$STUB/on-sleep" <<SLEEP
if grep -q '= 45\$' '$conf'; then sed -i 's/= 45\$/= soon/' '$conf'; else sed -i 's/= soon\$/= 90/' '$conf'; fi
SLEEP
  go --go "${args[@]}"
  ok
  said "'poll_seconds = soon' is no good value and is not used"
  said 'poll_seconds = 45)'
  said 'poll_seconds = 90)'
  [[ $(grep -c 'poll_seconds = 30)' "$STUB/out") == 0 ]] || fail 'the bad value brought the default back'
}

refused() {
  begin 'two runs at once'
  compiler
  exec 8< "$root/install"
  flock 8
  rc=0
  PATH="$root/bin:$REAL_PATH" bash "$run_sh" --go "${args[@]}" > "$STUB/out" 2>&1 || rc=$?
  stopped 'another release-run is at work'
  case='a dry run beside another run'
  rc=0
  PATH="$root/bin:$REAL_PATH" bash "$run_sh" "${args[@]}" > "$STUB/out" 2>&1 || rc=$?
  exec 8<&-
  [[ $rc == 1 ]] || fail "exit $rc"
  said 'STOP: another release-run is at work'
  changes ''
  [[ ! -e $root/install/release-run.log ]] || fail 'it wrote the log'

  begin 'refused before the first change'
  compiler
  sed -i '/forge_url/d' "$root/install/release-run.local.conf"
  go --go "${args[@]}"
  stopped 'forge_url is not set'
  echo "forge_url = $STUB/forge" >> "$root/install/release-run.local.conf"
  : > "$STUB/signed-out"
  go --go "${args[@]}"
  stopped 'gh is not signed in'
  rm "$STUB/signed-out"
  for bad in hgl-compiler=2026.12.11 other=1.2.3@abcdef1 'hgl-compiler=v1@abcdef1' "hgl-compiler=1.2.3@main" "hgl-compiler=1.2.3@${cut[hgl-compiler]:0:12}"; do
    go --go "${args[@]}" "$bad"
    [[ $rc == 2 ]] || fail "exit $rc for $bad"
  done
  changes ''
}

if [[ $# -gt 0 ]]; then
  for group in "$@"; do "$group"; done
  echo "release-run: passed: $*"
  exit
fi
# Each group has a folder of its own, so four run side by side.
# The longest first.
printf '%s\n' killed_compiler published checks checks_again killed_plugin tap wrong_tag whole tag_gone workflow lines waits past_the_cut scripts refused |
  xargs -P 4 -n 1 bash "$tooling/test-release-run.sh"
