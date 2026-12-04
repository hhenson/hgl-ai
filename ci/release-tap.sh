#!/usr/bin/env bash
# The tap step every tag run ends with (design FORGE-12): render the formula from the
# tagged template and the published digests, then open the tap pull request when there
# is none, or check the one found, open or merged. Runs from the tagged checkout.
set -euo pipefail

fail() { echo "::error::$*"; exit 1; }
# Tap calls carry the token minted for the tap alone.
tap_gh() { GH_TOKEN=$TAP_APP_TOKEN gh "$@"; }
[[ -n ${TAP_APP_TOKEN:-} ]] || fail "No tap token: set the TAP_APP_ID variable and the TAP_APP_PRIVATE_KEY secret."
api="repos/$GITHUB_REPOSITORY"
tap="repos/$TAP_REPO"
branch="codex/hgl-ai-$VERSION"
file=Formula/hgl-ai.rb
musl=x86_64-unknown-linux-musl
work=$(mktemp -d "$RUNNER_TEMP/tap.XXXXXX")
mkdir "$work/checksums" "$work/archive" "$work/found"

[[ $(gh api "$api/commits/refs/tags/$VERSION" --jq .sha 2>/dev/null) == "$RELEASE_COMMIT" ]] ||
  fail 'The release tag no longer points to the verified commit.'
# REST lookups by tag return published releases only.
release=$(gh api "$api/releases/tags/$VERSION") || fail "Release $VERSION is not published."
jq -e '.draft == false and (.assets | type == "array")' <<< "$release" >/dev/null ||
  fail "Release $VERSION is not published."
download() {
  local id
  id=$(jq -r --arg n "$1" '.assets[] | select(.name == $n and .state == "uploaded") | .id' <<< "$release")
  [[ $id =~ ^[0-9]+$ ]] || fail "Release $VERSION has no asset $1."
  gh api -H 'Accept: application/octet-stream' "$api/releases/assets/$id" > "$2"
}
read -ra targets <<< "$RELEASE_TARGETS"
for target in "${targets[@]}"; do
  download "hgl-ai-$VERSION-$target.tar.gz.sha256" "$work/checksums/hgl-ai-$VERSION-$target.tar.gz.sha256"
done
archive="hgl-ai-$VERSION-$musl.tar.gz"
download "$archive" "$work/$archive"
read -r digest _ < "$work/checksums/$archive.sha256"
[[ $digest =~ ^[0-9a-f]{64}$ && $(sha256sum "$work/$archive" | cut -d' ' -f1) == "$digest" ]] ||
  fail "The published $archive does not match its sidecar."
tar -xzf "$work/$archive" -C "$work/archive"
bin="$work/archive/hgl-ai-$VERSION-$musl/hgl-ai"
rendered="$work/hgl-ai.rb"
"$bin" gh tap formula --version "$VERSION" --checksums "$work/checksums" \
  --repo "$GITHUB_REPOSITORY" --template packaging/hgl-ai.rb.tmpl --out "$rendered"

prs=$(tap_gh api "$tap/pulls?head=${TAP_REPO%/*}:$branch&base=main&state=all&per_page=100" |
  jq -c '[.[] | select(.state == "open" or .merged_at != null)
    | {number, merged: (.merged_at != null), head: .head.sha, merge: .merge_commit_sha}]')
count=$(jq length <<< "$prs")

if [[ $count == 0 ]]; then
  if ! tap_gh api "$tap/git/ref/heads/$branch" >/dev/null 2>&1; then
    main=$(tap_gh api "$tap/git/ref/heads/main" --jq .object.sha)
    [[ $main =~ ^[0-9a-f]{40}$ ]] || fail "Unexpected main of $TAP_REPO."
    tap_gh api -X POST "$tap/git/refs" -f ref="refs/heads/$branch" -f sha="$main" >/dev/null
  fi
  old=$(tap_gh api "$tap/contents/$file?ref=$branch" --jq .sha 2>/dev/null || true)
  if [[ $old != "$(git hash-object "$rendered")" ]]; then
    args=(-f message="hgl-ai $VERSION" -f content="$(base64 < "$rendered" | tr -d '\n')" -f branch="$branch")
    if [[ -n $old ]]; then args+=(-f sha="$old"); fi
    tap_gh api -X PUT "$tap/contents/$file" "${args[@]}" >/dev/null
  fi
  body="\`$file\` for [hgl-ai $VERSION]($GITHUB_SERVER_URL/$GITHUB_REPOSITORY/releases/tag/$VERSION), rendered from the published archives' digests in [this run]($GITHUB_SERVER_URL/$GITHUB_REPOSITORY/actions/runs/$GITHUB_RUN_ID)."
  tap_gh api -X POST "$tap/pulls" -f title="hgl-ai $VERSION" -f head="$branch" -f base=main -f body="$body" --jq .html_url
  exit 0
fi
[[ $count == 1 ]] || fail "$count tap pull requests for $branch, open or merged; expected one."

number=$(jq -r '.[0].number' <<< "$prs")
[[ $number =~ ^[0-9]+$ ]] || fail 'Unexpected tap pull request number.'
refs=$(jq -r '.[0].head' <<< "$prs")
if jq -e '.[0].merged' <<< "$prs" >/dev/null; then
  refs+=" $(jq -r '.[0].merge' <<< "$prs")"
fi
fetch() {
  [[ $1 =~ ^[0-9a-f]{40}$ ]] || fail "Unexpected commit in tap pull request #$number."
  tap_gh api -H 'Accept: application/vnd.github.raw+json' "$tap/contents/$file?ref=$1" > "$2" ||
    fail "Cannot read $file at $1 in $TAP_REPO."
}
bottle=''
for ref in $refs; do
  fetch "$ref" "$work/found/$ref.rb"
  want=(exact)
  if grep -q '^[[:space:]]*bottle do' "$work/found/$ref.rb"; then
    if [[ -z $bottle ]]; then
      # The formula commit, before the bottle run's stanza, must be the rendered one.
      first=$(tap_gh api "$tap/pulls/$number/commits?per_page=100" --jq '.[0].sha') ||
        fail "Cannot list the commits of tap pull request #$number."
      fetch "$first" "$work/found/first.rb"
      [[ $("$bin" gh tap check --rendered "$rendered" --found "$work/found/first.rb" || true) == exact ]] ||
        fail "Tap pull request #$number: the formula commit $first was changed."
      bottle="$work/hgl-ai-$VERSION.arm64_tahoe.bottle.tar.gz"
      download "${bottle##*/}" "$bottle"
    fi
    want=(stanza --bottle "$bottle")
  fi
  result=$("$bin" gh tap check --rendered "$rendered" --found "$work/found/$ref.rb" "${want[@]:1}") ||
    fail "Tap pull request #$number: $file at $ref is neither the rendered formula nor it plus a verified bottle stanza."
  [[ $result == "${want[0]}" ]] ||
    fail "Tap pull request #$number: $file at $ref checks as '$result', expected '${want[0]}'."
  echo "Tap pull request #$number: $file at $ref is valid ($result)."
done
echo "Tap pull request #$number holds the verified formula; opening none."
