#!/usr/bin/env bash
# One owner command for a whole release (hgl-ai#4340).
#
#   bash release-run.sh REPO=VERSION@SHA [REPO=VERSION@SHA ...]        say what it would do
#   bash release-run.sh --go REPO=VERSION@SHA [REPO=VERSION@SHA ...]   do it, in this order
#
# The owner runs it with their own GitHub sign-in (gh). SHA is the cut, a commit of the forge's
# main, in full: the command is the owner's yes to that version at that commit and to no other.
# Nothing after it asks a question: a check decides. Where it stops, it says in one line what is
# wrong and the command to go on with. That command is the same one again: what is done and right
# is left alone.
#
# The tag goes on the cut itself, on GitHub and on the forge. A later sync moves GitHub's main
# past the cut and keeps it in the history, so it does not stand in the way of a release. A tag
# at any other commit stops the run, also one whose files are the same.
#
# The steps of each repository, the waits and the limits are in release-run.conf beside this
# file. It calls the operator's scripts for their parts: the checks of a cut (the dry run of
# release-forge.sh, whose --go would tag the sync commit), github-sync.sh and release-plugin.sh.
# The sync exits 0 even when it failed, so it reads GitHub after it and trusts no exit status
# alone.
#
# Without --go nothing changes on GitHub or the forge, and nothing is logged. The scripts'
# own dry runs then refresh their local copies of the repositories, which a run with --go pushes
# from. So one run at a time, with --go or without.
#
# Linux, bash 4 or later, gh, git, jq, curl and flock.
# Exit 0: done, or nothing in the way. 1: stopped. 2: a usage error.
set -uo pipefail

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd) || exit 1
self=$here/$(basename "${BASH_SOURCE[0]}")
# The owner's stored sign-in alone: no token that a shell happens to hold.
unset GH_TOKEN GITHUB_TOKEN
# Nothing that is called may ask a question.
export GH_PROMPT_DISABLED=1 GIT_TERMINAL_PROMPT=0 GH_NO_UPDATE_NOTIFIER=1

# plain: text without control characters (tab and line break stay) or marks that turn the
# writing direction. Names and lines from GitHub are shown, and none may steer the terminal.
# So all that is shown goes through say or helper.
plain() {
  LC_ALL=C sed -u -e 's/[\x01-\x08\x0b-\x1f\x7f]//g; s/\xc2[\x80-\x9f]//g' \
    -e 's/\xe2\x80[\xaa-\xae]//g; s/\xe2\x81[\xa6-\xa9]//g' 9>&-
}
say() { printf '%s\n' "$*" | plain; }
one_line() { tr -s '\r\n\t ' ' ' | sed 's/^ //; s/ $//' | cut -c1-600; }
usage() {
  say "$*" >&2
  say 'usage: release-run.sh [--go] REPO=VERSION@SHA [REPO=VERSION@SHA ...]' >&2
  exit 2
}
R='' V='' SHA='' STEP='' FIX=''
# stop WHAT: the one line, with the command to go on with. FIX is what must run before it.
stop() {
  local where=$R${V:+ $V}${STEP:+, $STEP}
  say "STOP: ${where:+$where: }$(one_line <<< "$1"). Go on with: ${FIX:+$FIX && }$AGAIN"
  exit 1
}

# --- Settings ----------------------------------------------------------------------------

declare -A S=() WARNED=()

known_steps=' forge-release plugin-release workflow files tap tap-back tag-back '
good() { # good KEY VALUE: the value is one that KEY may have
  local step
  case ${1##*.} in
    poll_seconds | run_start_minutes | run_minutes | files_minutes | read_failures)
      [[ $2 =~ ^[1-9][0-9]{0,4}$ ]] ;;
    steps)
      [[ -n $2 ]] || return 1
      for step in $2; do [[ $known_steps == *" $step "* ]] || return 1; done ;;
    event) [[ $2 == push || $2 == release ]] ;;
    workflow) [[ $2 =~ ^[A-Za-z0-9._-]+\.ya?ml$ ]] ;;
    owner) [[ -z $2 || $2 =~ ^[A-Za-z0-9-]+$ ]] ;;
    tap_repo) [[ $2 =~ ^[A-Za-z0-9._-]+$ ]] ;;
    index_url) [[ $2 =~ ^https?://[^[:space:]]+$ ]] ;;
    scripts_dir | forge_url | forge_header_file | log_file) true ;;
    files | index_projects | index_files | tap_branch | tap_formulas | tap_checks) [[ -n $2 ]] ;;
    *) return 1 ;;
  esac
}
load_settings() {
  local file line key value
  local -A new=() bad=()
  set -f
  for file in "$here/release-run.conf" "$here/release-run.local.conf"; do
    [[ -f $file ]] || continue
    while IFS= read -r line || [[ -n $line ]]; do
      [[ $line =~ ^[[:space:]]*(#|$) ]] && continue
      key=${line%%=*} value=${line#*=}
      [[ $line == *=* ]] || value=''
      read -r key <<< "$key"
      read -r value <<< "$value"
      if [[ $key =~ ^[A-Za-z0-9._-]+$ ]] && good "$key" "$value"; then
        new[$key]=$value
        unset "bad[$key]"
      else
        bad[${key:-?}]=$value
        [[ -n ${WARNED[$key=$value]:-} ]] || say "settings: ${file##*/}: '$key = $value' is no good value and is not used" >&2
        WARNED[$key=$value]=1
      fi
    done < "$file"
  done
  set +f
  for key in "${!new[@]}"; do
    [[ -n ${bad[$key]+x} && -n ${S[$key]+x} ]] || S[$key]=${new[$key]}
  done
}
# setting KEY: the repository's own value, else the general one.
setting() { printf '%s' "${S[$R.$1]-${S[$1]-}}"; }

# --- Reads ---------------------------------------------------------------------------------

# Each check below returns 0: done and right; 1: not done; 2: could not be read; 3: wrong.
# WHY then says it in words.
WHY='' JSON=''

# github ARGS: `gh api ARGS` into JSON. 1: GitHub has no such thing. 2: it could not be read.
github() {
  JSON=$(gh api "$@" 2> "$work/err") && return 0
  WHY="GitHub could not be read: $(one_line < "$work/err")"
  if grep -qE 'HTTP (404|422)' "$work/err"; then return 1; fi
  return 2
}

# read_tag: the tag is at the cut.
read_tag() {
  local tag
  github "repos/$OWNER/$R/git/matching-refs/tags/$V" || return 2
  tag=$(jq -r --arg r "refs/tags/$V" '.[] | select(.ref == $r) | .object.sha' <<< "$JSON")
  [[ -n $tag ]] || { WHY="GitHub has no tag $V"; return 1; }
  [[ $tag == "$SHA" ]] || { WHY="the tag $V is at ${tag:0:12} on GitHub, not at the cut ${SHA:0:12}"; return 3; }
  WHY="the tag $V is at the cut ${SHA:0:12}"
}
# on_github: the cut is in the history of GitHub's main.
on_github() {
  github "repos/$OWNER/$R/compare/$SHA...main?per_page=1" || return
  [[ $(jq -r .status <<< "$JSON") =~ ^(ahead|identical)$ ]] || { WHY="GitHub's main does not hold the cut ${SHA:0:12}"; return 1; }
}

# read_release: the published release into RELEASE.
RELEASE=''
read_release() {
  github "repos/$OWNER/$R/releases/tags/$V"
  case $? in
    1) WHY="GitHub has no published release $V"; return 1 ;;
    2) return 2 ;;
  esac
  RELEASE=$JSON
}
# digest_of NAME: the SHA-256 that GitHub computed for a published file.
digest_of() {
  jq -r --arg n "$1" '.assets[] | select(.name == $n and .state == "uploaded")
    | .digest // "" | select(startswith("sha256:")) | .[7:]' <<< "$RELEASE"
}

# helper NAME ARGS: run one of the operator's scripts. Its output is shown and kept.
helper() {
  local dir name=$1 rc
  shift
  dir=$(setting scripts_dir)
  say "  > $name $*"
  bash "${dir:-$here}/$name" "$@" < /dev/null 2>&1 | tee "$work/helper" 9>&- | plain | sed -u 's/^/  | /' 9>&-
  rc=${PIPESTATUS[0]}
  return "$rc"
}
# said NAME: what the script said was wrong.
said() {
  local line
  line=$(grep '^STOP: ' "$work/helper" | tail -1)
  [[ -n $line ]] || line=$(tail -1 "$work/helper")
  line=${line#STOP: }
  printf '%s: %s' "$1" "${line%.}"
}

# --- The steps -----------------------------------------------------------------------------

# bring_mains: GitHub's mains up to the forge's. The caller checks what it needs of it.
SYNCED=''
bring_mains() {
  helper github-sync.sh --go
  SYNCED=$(grep "^$R: " "$work/helper" | tail -1)
  SYNCED=${SYNCED:-it said nothing of $R}
}

check_forge_release() {
  read_tag
  local rc=$?
  [[ $rc != 1 ]] || WHY="tag the cut $SHA as $V on GitHub"
  return $rc
}
# 0: the cut may be tagged and is on GitHub. 1: it may be, once GitHub has it.
cut_checks() {
  local rc said_last checked=0
  helper release-forge.sh "$R" "$V" --dry-run "$SHA" && checked=1
  said_last=$(grep '^STOP: ' "$work/helper" | tail -1)
  on_github
  rc=$?
  [[ $rc != 2 ]] || stop "$WHY"
  if [[ $checked == 0 ]]; then
    # Its last check, after those of the cut and the version, refuses a GitHub main that holds
    # more than the cut. With the cut in that main, this is no reason against a tag on it.
    [[ $rc == 0 && $said_last =~ ^STOP:\ (GitHub\'s\ main\ holds|[0-9a-f]+\'s\ forge\ parent|[0-9a-f]+\ changes\ files)\  ]] ||
      stop "$(said release-forge.sh)"
    say "  GitHub's main is past the cut and holds it: the tag goes on the cut"
  fi
  return $rc
}
dry_forge_release() { cut_checks || say "  before it: bring GitHub's mains up to the forge's (github-sync.sh --go)"; }
act_forge_release() {
  if ! cut_checks; then
    bring_mains
    on_github || stop "github-sync.sh ran, and $WHY: $SYNCED"
    finish github-sync "GitHub's main of $R holds the cut"
  fi
  # The checks and the sync take long: the version may be taken by now.
  version_free
  gh api -X POST "repos/$OWNER/$R/git/refs" -f ref="refs/tags/$V" -f sha="$SHA" > /dev/null 2> "$work/err" ||
    stop "the tag $V was not made: $(one_line < "$work/err")"
}

check_plugin_release() {
  read_tag
  local rc=$?
  if [[ $rc == 0 ]]; then
    read_release
    rc=$?
    [[ $rc != 0 ]] || WHY="the release $V is published from the cut ${SHA:0:12}"
  fi
  [[ $rc != 1 ]] || WHY="tag the cut $SHA as $V, run the Marketplace dry run and publish the release (release-plugin.sh)"
  return $rc
}
# The plugin's own dry run holds every check. 1: it asks for github-sync.sh and nothing else.
plugin_checks() {
  helper release-plugin.sh "$V" "$SHA" && return 0
  grep -q '^STOP: .*github-sync\.sh --go first' "$work/helper" && return 1
  stop "$(said release-plugin.sh)"
}
dry_plugin_release() { plugin_checks || say "  before it: bring GitHub's mains up to the forge's (github-sync.sh --go)"; }
act_plugin_release() {
  if ! plugin_checks; then
    bring_mains
    plugin_checks || stop "github-sync.sh ran, and release-plugin.sh still asks for it: $SYNCED"
    finish github-sync "GitHub's main of $R holds the forge's main"
  fi
  version_free
  helper release-plugin.sh "$V" --go "$SHA" || stop "$(said release-plugin.sh)"
}

# The header goes to git by environment: every user can read a command line.
forge_git() (
  header=$(setting forge_header_file)
  export GIT_CONFIG_GLOBAL=/dev/null
  if [[ -n $header ]]; then
    GIT_CONFIG_VALUE_0=$(cat "$header") || exit 1
    export GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=http.extraHeader GIT_CONFIG_VALUE_0
  fi
  git "$@"
)
# read_forge_tag: the commit of the tag on the forge into THERE, or nothing if it has none.
THERE=''
read_forge_tag() {
  local refs
  refs=$(forge_git ls-remote "$(setting forge_url)/$R.git" "refs/tags/$V" 2> "$work/err") ||
    { WHY="the forge could not be read: $(one_line < "$work/err")"; return 2; }
  THERE=$(awk -v r="refs/tags/$V" '$2 == r { print $1 }' <<< "$refs")
  [[ -z $THERE || $THERE == "$SHA" ]] ||
    { WHY="the forge has the tag $V at ${THERE:0:12}, not at the cut ${SHA:0:12}"; return 3; }
}
# version_free: no change is made for a version that the forge has given to another commit.
version_free() { [[ -z $(setting forge_url) ]] || read_forge_tag || stop "$WHY"; }
check_tag_back() {
  # Without the tag on GitHub nothing is published: this is no "not done".
  read_tag || return $(($? == 1 ? 3 : $?))
  read_forge_tag || return
  [[ -n $THERE ]] || { WHY="copy the tag $V to the forge"; return 1; }
  WHY="the forge has the tag $V at the cut ${SHA:0:12}"
}
# This one tag and no other: on the forge a tag means "published". Never by force.
act_tag_back() {
  local url copy=$work/cut-$R.git
  url=$(setting forge_url)/$R.git
  [[ -d $copy ]] || git init -q --bare "$copy"
  forge_git -C "$copy" fetch -q --no-tags "$url" +refs/heads/main:refs/forge/main 2> "$work/err" ||
    stop "$R could not be read from the forge: $(one_line < "$work/err")"
  git -C "$copy" merge-base --is-ancestor "$SHA" refs/forge/main 2> /dev/null ||
    stop "the forge's main of $R does not hold the cut ${SHA:0:12}"
  # The fetch may have taken long.
  read_tag || stop "$WHY"
  forge_git -C "$copy" push -q "$url" "$SHA:refs/tags/$V" 2> "$work/err" ||
    stop "the forge did not take the tag $V: $(one_line < "$work/err")"
}

LIMIT=run_minutes
check_workflow() {
  local file event runs id status conclusion
  file=$(setting workflow) event=$(setting event)
  LIMIT=run_minutes
  read_tag || return
  runs=$(gh run list -R "$OWNER/$R" --workflow "$file" --event "$event" --branch "$V" --limit 50 \
    --json databaseId,headBranch,headSha,status,conclusion 2> "$work/err") ||
    { WHY="the runs of $file could not be read: $(one_line < "$work/err")"; return 2; }
  read -r id status conclusion < <(jq -r --arg v "$V" --arg c "$SHA" \
    '[.[] | select(.headBranch == $v and .headSha == $c)] | max_by(.databaseId) // empty
      | "\(.databaseId) \(.status) \(.conclusion)"' <<< "$runs")
  if [[ -z ${id:-} ]]; then
    LIMIT=run_start_minutes
    WHY="GitHub lists no run of $file for $V yet"
    return 1
  fi
  [[ $status == completed ]] || { WHY="run $id of $file is $status"; return 1; }
  [[ $conclusion == success ]] && { WHY="run $id of $file passed"; return 0; }
  WHY="run $id of $file ended as $conclusion (see: gh run view $id -R $OWNER/$R --log-failed)"
  FIX="gh run rerun $id --failed -R $OWNER/$R"
  return 3
}
act_workflow() { wait_for check_workflow; }

# lacking NAMES GLOBS: the globs, with the version put in, that no name matches.
lacking() {
  local glob name out='' globs
  read -ra globs <<< "${2//\{version\}/$V}"
  for glob in "${globs[@]}"; do
    # shellcheck disable=SC2053 # the setting is a pattern
    while IFS= read -r name; do [[ $name != $glob ]] || continue 2; done <<< "$1"
    out+=" $glob"
  done
  printf '%s' "$out"
}
check_files() {
  local files projects project names missing='' count=0 rc
  LIMIT=files_minutes
  files=$(setting files)
  if [[ -n $files ]]; then
    read_release || return
    names=$(jq -r '.assets[] | select(.state == "uploaded" and .size > 0) | .name' <<< "$RELEASE")
    missing+=$(lacking "$names" "$files")
    count=$(grep -c . <<< "$names")
  fi
  read -ra projects <<< "$(setting index_projects)"
  for project in ${projects[@]+"${projects[@]}"}; do
    names=$(curl -fsS "$(setting index_url)/$project/$V/json" 2> "$work/err")
    rc=$?
    # 22: the index answered with an error, which is what it does before it has the version.
    if [[ $rc != 0 && $rc != 22 ]]; then
      WHY="the package index could not be read: $(one_line < "$work/err")"
      return 2
    fi
    if [[ $rc != 0 ]]; then missing+=" all of $project"; continue; fi
    names=$(jq -r '.urls[].filename' <<< "$names")
    count=$((count + $(grep -c . <<< "$names")))
    missing+=$(lacking "$names" "$(setting index_files)" | sed "s#  *# $project:#g")
  done
  [[ -z $missing ]] || { WHY="not published:$missing"; return 1; }
  WHY="every file is published ($count)"
}
act_files() { wait_for check_files; }

# formula_right NAME REF: each checksum of Formula/NAME.rb at REF is that of the published
# file its URL names, and each URL is one of this release. Else 3, or 2 if it was not read.
# A line that names an address or a checksum in any other form is refused.
formula_right() {
  local name=$1 line want='' url base asset count=0 bottles=0
  local word='(url|root_url|mirror|sha256)'
  github -H 'Accept: application/vnd.github.raw+json' "repos/$OWNER/$TAP/contents/Formula/$name.rb?ref=$2" || return 2
  base=$(jq -r '.assets[0] | .browser_download_url[:-(.name | length) - 1]' <<< "$RELEASE")
  while IFS= read -r line; do
    if [[ $line =~ ^[[:space:]]*url[[:space:]]+\"([^\"]*)\"$ ]]; then
      url=${BASH_REMATCH[1]}
      asset=$(jq -r --arg u "$url" '.assets[] | select(.browser_download_url == $u) | .name' <<< "$RELEASE")
      [[ -z $want && -n $asset ]] || { WHY="Formula/$name.rb names $url, which is no file of $R $V"; return 3; }
      want=$(digest_of "$asset")
      [[ $want =~ ^[0-9a-f]{64}$ ]] || { WHY="GitHub gives no checksum of $asset"; return 3; }
    elif [[ $line =~ ^[[:space:]]*root_url[[:space:]]+\"([^\"]*)\"$ ]]; then
      [[ ${BASH_REMATCH[1]} == "$base" ]] || { WHY="Formula/$name.rb has its bottle at ${BASH_REMATCH[1]}, not at $R $V"; return 3; }
    elif [[ $line =~ ^[[:space:]]*sha256[[:space:]]+\"([0-9a-f]{64})\"$ ]]; then
      [[ ${BASH_REMATCH[1]} == "$want" ]] ||
        { WHY="Formula/$name.rb has the checksum ${BASH_REMATCH[1]:0:12} for ${asset:-no file}, and the published file has ${want:0:12}"; return 3; }
      want='' asset='' count=$((count + 1))
    elif [[ $line =~ ^[[:space:]]*sha256[[:space:]]+(cellar:[^\"]*,[[:space:]]+)?([a-z0-9_]+):[[:space:]]+\"([0-9a-f]{64})\"$ ]]; then
      asset=$name-$V.${BASH_REMATCH[2]}.bottle.tar.gz
      [[ ${BASH_REMATCH[3]} == "$(digest_of "$asset")" ]] ||
        { WHY="Formula/$name.rb has the checksum ${BASH_REMATCH[3]:0:12} for $asset, which is not that of a published file"; return 3; }
      asset='' bottles=$((bottles + 1))
    elif [[ $line =~ ^[[:space:]]*#([^{]|$) ]]; then
      continue
    # Not the middle of a hyphened word, as in the text <hub-url-from-server-install>.
    elif [[ ${line//[A-Za-z0-9]-url-[A-Za-z0-9]/} =~ (^|[^A-Za-z0-9_])$word([^A-Za-z0-9_]|$) ]]; then
      WHY="Formula/$name.rb has a line that cannot be checked: $line"
      return 3
    fi
  done <<< "$JSON"
  [[ -z $want && $count != 0 ]] || { WHY="Formula/$name.rb has an address without a checksum"; return 3; }
  asset=$(jq -r --arg p "$name-$V." '[.assets[].name | select(startswith($p) and endswith(".bottle.tar.gz"))] | length' <<< "$RELEASE")
  [[ $bottles == "$asset" ]] || { WHY="Formula/$name.rb names $bottles bottles, and $asset are published"; return 3; }
}
formulas_right() { # formulas_right REF
  local name
  for name in "${FORMULAS[@]}"; do formula_right "$name" "$1" || return; done
}
TAP='' PR='' HEAD='' FORMULAS=()
check_tap() {
  local branch prs count merged merge extra files allowed
  PR='' HEAD=''
  TAP=$(setting tap_repo)
  branch=$(setting tap_branch) branch=${branch//\{version\}/$V}
  read -ra FORMULAS <<< "$(setting tap_formulas)"
  # Without the release there is nothing to check against: this is no "not done".
  read_release || return $(($? == 1 ? 3 : 2))
  github "repos/$OWNER/$TAP/pulls?head=$OWNER:$branch&base=main&state=all&per_page=100" || return 2
  prs=$(jq -c '[.[] | select(.state == "open" or .merged_at != null)]' <<< "$JSON")
  count=$(jq length <<< "$prs")
  if [[ $count == 0 ]]; then
    formulas_right main && { WHY="main of $TAP holds the formulas of $V"; return 0; }
    WHY="$TAP has no pull request from $branch, and on its main $WHY"
    return 3
  fi
  [[ $count == 1 ]] || { WHY="$TAP has $count pull requests from $branch, open or merged"; return 3; }
  read -r PR HEAD merged merge < <(jq -r '.[0] | "\(.number) \(.head.sha) \(.merged_at != null) \(.merge_commit_sha)"' <<< "$prs")

  allowed=("${FORMULAS[@]/#/Formula/}")
  allowed=("${allowed[@]/%/.rb}")
  # The files of HEAD itself: the branch may move between two reads. A merged one moves no more.
  files=("repos/$OWNER/$TAP/compare/main...$HEAD")
  [[ $merged != true ]] || files=(--paginate "repos/$OWNER/$TAP/pulls/$PR/files?per_page=100")
  github "${files[@]}" || return 2
  extra=$(jq -nr '[inputs | if type == "array" then .[] else .files[] end]
    | if . == [] then error("it names no file") else . end
    | map(select((.status | IN("modified", "added") | not) or (.filename | IN($ARGS.positional[]) | not))
      | "\(.filename | tojson) (\(.status))") | join(" ")' \
    --args "${allowed[@]}" <<< "$JSON" 2> "$work/err") ||
    { WHY="the files of pull request #$PR of $TAP could not be read: $(one_line < "$work/err")"; return 2; }
  [[ -z $extra ]] || { WHY="pull request #$PR of $TAP changes more than the formulas of $V: $extra"; return 3; }

  if [[ $merged == true ]]; then HEAD=$merge; fi
  formulas_right "$HEAD" || { local rc=$?; WHY="pull request #$PR of $TAP: $WHY"; return $rc; }
  [[ $merged != true ]] || { WHY="pull request #$PR of $TAP is merged, and its checksums are those of the published files"; return 0; }
  WHY="merge pull request #$PR of $TAP at ${HEAD:0:12}: its checksums are those of the published files"
  return 1
}
# The tap's own checks of HEAD: --admin would merge over one that runs still or has failed.
# Only a run of GitHub Actions at that head counts: another app may use the same name.
check_tap_checks() {
  local name names status conclusion
  github --paginate "repos/$OWNER/$TAP/commits/$HEAD/check-runs?per_page=100" || return 2
  read -ra names <<< "$(setting tap_checks)"
  for name in "${names[@]}"; do
    LIMIT=run_minutes
    read -r status conclusion < <(jq -nr --arg n "$name" --arg h "$HEAD" '[inputs.check_runs[]
      | select(.name == $n and .head_sha == $h and .app.slug == "github-actions")]
      | max_by(.id) // empty | "\(.status) \(.conclusion)"' <<< "$JSON")
    if [[ -z $status ]]; then
      LIMIT=run_start_minutes
      WHY="GitHub lists no check $name of pull request #$PR of $TAP at ${HEAD:0:12} yet"
      return 1
    fi
    WHY="the check $name of pull request #$PR of $TAP is $status"
    [[ $status == completed ]] || return 1
    WHY="the check $name of pull request #$PR of $TAP ended as $conclusion (see: gh pr checks $PR -R $OWNER/$TAP)"
    [[ $conclusion == success ]] || return 3
  done
  WHY="the checks of pull request #$PR of $TAP passed: ${names[*]}"
}
dry_tap() { say "  before it: these checks of that head must pass: $(setting tap_checks)"; }
act_tap() {
  local checked=$HEAD
  [[ $PR =~ ^[0-9]+$ && $HEAD =~ ^[0-9a-f]{40}$ ]] || stop "no pull request of $TAP was checked, so none is merged"
  wait_for check_tap_checks
  # That may have taken long: look at all of it once more.
  check_tap
  case $? in
    0) return ;;
    1) [[ $HEAD == "$checked" ]] || stop "pull request #$PR of $TAP moved from ${checked:0:12} to ${HEAD:0:12} during its checks" ;;
    *) stop "$WHY" ;;
  esac
  version_free
  # Last, as a check may have been started again on the same head.
  check_tap_checks || stop "$WHY"
  # The head that was checked, and no later one.
  gh pr merge "$PR" -R "$OWNER/$TAP" --merge --admin --match-head-commit "$HEAD" > "$work/err" 2>&1 < /dev/null ||
    stop "pull request #$PR of $TAP was not merged: $(one_line < "$work/err")"
}

# The tap changes on GitHub first, so it goes from there to the forge: a fast-forward or nothing.
check_tap_back() {
  local url tap=$work/tap.git ours theirs
  TAP=$(setting tap_repo)
  github "repos/$OWNER/$TAP" || return 2
  url=$(jq -r .clone_url <<< "$JSON")
  [[ -d $tap ]] || git init -q --bare "$tap"
  GIT_CONFIG_GLOBAL=/dev/null git -C "$tap" -c credential.helper= -c credential.helper='!gh auth git-credential' \
    fetch -q "$url" +refs/heads/main:refs/github/main 2> "$work/err" ||
    { WHY="$TAP could not be read from GitHub: $(one_line < "$work/err")"; return 2; }
  forge_git -C "$tap" fetch -q "$(setting forge_url)/$TAP.git" +refs/heads/main:refs/forge/main 2> "$work/err" ||
    { WHY="$TAP could not be read from the forge: $(one_line < "$work/err")"; return 2; }
  ours=$(git -C "$tap" rev-parse --short=12 refs/forge/main) theirs=$(git -C "$tap" rev-parse --short=12 refs/github/main)
  if git -C "$tap" merge-base --is-ancestor refs/github/main refs/forge/main; then
    WHY="the forge's $TAP holds GitHub's main $theirs"
    return 0
  fi
  WHY="bring the forge's $TAP from $ours to GitHub's main $theirs, a fast-forward"
  git -C "$tap" merge-base --is-ancestor refs/forge/main refs/github/main && return 1
  WHY="the forge's $TAP at $ours holds commits that GitHub's main $theirs lacks, so no fast-forward is possible"
  return 3
}
act_tap_back() {
  forge_git -C "$work/tap.git" push -q "$(setting forge_url)/$TAP.git" refs/github/main:refs/heads/main 2> "$work/err" ||
    stop "the forge did not take $TAP: $(one_line < "$work/err")"
}

# --- The run ---------------------------------------------------------------------------------

now() { date +%s; }
# wait_for CHECK: look until it is done, within the limit that the check names in LIMIT.
wait_for() {
  local start failed=0 rc shown='' figures told='' limit
  start=$(now)
  while :; do
    load_settings
    "$1"
    rc=$?
    case $rc in
      0) return ;;
      1) failed=0 ;;
      2)
        failed=$((failed + 1))
        [[ $failed -lt $(setting read_failures) ]] || stop "$WHY ($failed times in a row; read_failures = $(setting read_failures))" ;;
      *) stop "$WHY" ;;
    esac
    limit=$(setting "$LIMIT")
    figures="$LIMIT = $limit, poll_seconds = $(setting poll_seconds)"
    [[ $WHY == "$told" && $figures == "$shown" ]] || say "  waiting: $WHY ($figures)"
    told=$WHY shown=$figures
    [[ $(($(now) - start)) -lt $((limit * 60)) ]] || stop "$WHY after $limit minutes ($LIMIT = $limit)"
    sleep "$(setting poll_seconds)" 9>&-
  done
}

# finish STEP TEXT: one line in the log for each step, once.
finish() {
  say "$R $V, $1: done: $2"
  [[ $GO == 1 ]] || return 0
  grep -qF " $R $V $SHA $1: " "$LOG" ||
    printf '%s %s %s %s %s: %s\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)" "$R" "$V" "$SHA" "$1" "$2" >> "$LOG" ||
    stop "the log $LOG could not be written"
}

run_entry() {
  local undone=0 fn rc steps
  R=${1%%=*} V=${1#*=} SHA=${V#*@} V=${V%@*}
  read -ra steps <<< "$(setting steps)"
  for STEP in "${steps[@]}"; do
    fn=${STEP//-/_} FIX='' WHY=''
    # A dry run cannot look past the first step that is not done.
    if [[ $undone == 1 ]]; then say "$R $V, $STEP: would follow"; continue; fi
    "check_$fn"
    rc=$?
    if [[ $rc == 1 ]]; then
      version_free
      if [[ $GO != 1 ]]; then
        undone=1
        say "$R $V, $STEP: would: $WHY"
        if declare -F "dry_$fn" > /dev/null; then "dry_$fn"; fi
        continue
      fi
      say "$R $V, $STEP: $WHY"
      "act_$fn"
      FIX=''
      "check_$fn"
      rc=$?
      [[ $rc != 1 ]] || stop "it ran, and this is still to do: $WHY"
    fi
    [[ $rc == 0 ]] || stop "$WHY"
    finish "$STEP" "$WHY"
  done
}

GO=0
if [[ ${1:-} == --go ]]; then GO=1; shift; fi
[[ $# -gt 0 ]] || usage 'no release is named'
entries=("$@")
AGAIN="bash $(printf '%q' "$self")$([[ $GO == 0 ]] || printf ' --go')$(printf ' %q' "$@")"

# Everything that can be refused is refused before the first change.
load_settings
for entry in "${entries[@]}"; do
  [[ $entry =~ ^[A-Za-z0-9._-]+=[0-9]+\.[0-9]+\.[0-9]+@[0-9a-f]{40}$ ]] || usage "'$entry' is not REPO=VERSION@SHA with the whole commit ID"
  [[ -n ${S[${entry%%=*}.steps]:-} ]] || usage "release-run.conf has no steps for ${entry%%=*}"
done
for tool in gh git jq curl flock; do
  command -v "$tool" > /dev/null || stop "$tool is not installed"
done
for key in poll_seconds run_start_minutes run_minutes files_minutes read_failures workflow event; do
  [[ -n ${S[$key]:-} ]] || stop "release-run.conf has no good value of $key"
done
for entry in "${entries[@]}"; do
  R=${entry%%=*} needs=()
  for step in $(setting steps); do
    case $step in
      forge-release) needs+=(release-forge.sh github-sync.sh) ;;
      plugin-release) needs+=(github-sync.sh release-plugin.sh) ;;
      tag-back | tap-back)
        [[ -n $(setting forge_url) ]] || stop 'forge_url is not set: put it in release-run.local.conf' ;;&
      files) [[ -n $(setting files)$(setting index_projects) ]] || stop 'neither files nor index_projects is set' ;;
      tap | tap-back) [[ -n $(setting tap_repo) && -n $(setting tap_branch) && -n $(setting tap_formulas) && -n $(setting tap_checks) ]] ||
        stop 'tap_repo, tap_branch, tap_formulas and tap_checks are not all set' ;;
    esac
  done
  dir=$(setting scripts_dir)
  for name in ${needs[@]+"${needs[@]}"}; do
    [[ -r ${dir:-$here}/$name ]] || stop "${dir:-$here}/$name is not there: set scripts_dir in release-run.local.conf"
  done
done
R=''
work=$(mktemp -d "${TMPDIR:-/tmp}/release-run.XXXXXX") || exit 1
trap 'rm -rf "$work"' EXIT
gh auth status > /dev/null 2>&1 || { FIX='gh auth login'; stop 'gh is not signed in to GitHub'; }
OWNER=$(setting owner)
if [[ -z $OWNER ]]; then
  github user || stop "$WHY"
  OWNER=$(jq -r .login <<< "$JSON")
fi

LOG=$(setting log_file) LOG=${LOG:-$here/release-run.log}
# The lock is on the log's folder: a dry run makes no log. A script that outlives a killed run
# keeps the lock until it ends.
{ exec 9< "$(dirname "$LOG")"; } 2> /dev/null || stop "the folder of the log $LOG cannot be read"
flock -n 9 || stop 'another release-run is at work'
if [[ $GO == 0 ]]; then
  failed=0
  for entry in "${entries[@]}"; do (trap - EXIT; run_entry "$entry") || failed=1; done
  say 'dry run: nothing was changed. Add --go to do it.'
  exit "$failed"
fi
{ : >> "$LOG"; } 2> /dev/null || stop "the log $LOG cannot be written"
for entry in "${entries[@]}"; do run_entry "$entry"; done
say "done: ${entries[*]}"
