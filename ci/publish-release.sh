#!/usr/bin/env bash
# Publish the verified archives (design FORGE-12). A preflight that changes nothing
# classes every asset already in the release as matching, conflicting or an empty
# starter; only when none conflicts are starters replaced, missing assets added and
# the draft published. A draft holding part of the assets is finished by a re-run.
set -euo pipefail

fail() { echo "::error::$*"; exit 1; }
. "$(dirname "$0")/sha256.sh"
cd "$RUNNER_TEMP/dist"
read -ra targets <<< "$RELEASE_TARGETS"
files=()
for target in "${targets[@]}"; do
  archive="hgl-ai-$VERSION-$target.tar.gz"
  [[ -f $archive && -f $archive.sha256 ]] || fail "Missing archive or SHA-256 sidecar for $target."
  [[ -s $archive.sigstore.json ]] || fail "Missing or empty attestation bundle for $target."
  files+=("$archive" "$archive.sha256" "$archive.sigstore.json")
done
manifest=$(sha256 "${files[@]}")
[[ $manifest == "${VERIFIED_MANIFEST:-}" ]] || fail 'Release files differ from the verified build.'
tag=$VERSION
api="repos/$GITHUB_REPOSITORY"
check_tag() {
  [[ $(gh api "$api/commits/refs/tags/$tag" --jq .sha 2>/dev/null) == "$RELEASE_COMMIT" ]] ||
    fail 'The release tag no longer points to the verified commit.'
}
find_release() {
  # A draft can have a pending tag that REST lookups by tag omit.
  # shellcheck disable=SC2016 # GraphQL variables are literal here.
  gh api graphql -f owner="${GITHUB_REPOSITORY%/*}" -f repo="${GITHUB_REPOSITORY#*/}" -f tag="$tag" \
    -f query='query($owner: String!, $repo: String!, $tag: String!) {
      repository(owner: $owner, name: $repo) { release(tagName: $tag) { databaseId isDraft } }
    }' --jq '.data.repository.release // empty'
}
check_tag
release=$(find_release)
if [[ -z $release ]]; then
  gh release create "$tag" --repo "$GITHUB_REPOSITORY" --verify-tag --draft \
    --target "$RELEASE_COMMIT" --title "hgl-ai $VERSION" --generate-notes
  release=$(find_release)
fi
id=$(jq -er '.databaseId | select(type == "number")' <<< "$release")
draft=$(jq -r .isDraft <<< "$release")
assets=$(gh api "$api/releases/$id/assets?per_page=100")
jq -e 'type == "array"' <<< "$assets" >/dev/null || fail 'Unexpected release assets from GitHub.'
if [[ $draft == false && $(jq length <<< "$assets") == 0 ]]; then
  echo "::error::Release $tag is published with no assets. Run the command below to delete the release and keep the tag, then re-run the failed jobs."
  echo "gh release delete $tag --yes --repo $GITHUB_REPOSITORY"
  exit 1
fi

# Lines of "<class> <file> [<starter id>]": match, missing, starter or conflict.
classify() {
  local file asset
  for file in "${files[@]}"; do
    asset=$(jq -c --arg name "$file" '.[] | select(.name == $name)' <<< "$assets")
    if [[ -z $asset ]]; then
      echo "missing $file"
    elif jq -e --arg digest "sha256:$(sha256 "$file" | cut -d' ' -f1)" \
      '.state == "uploaded" and .digest == $digest' <<< "$asset" >/dev/null; then
      echo "match $file"
    elif [[ $draft == true ]] && jq -e '.state == "starter" and (.id | type == "number")' <<< "$asset" >/dev/null; then
      # A failed upload can leave an empty starter asset in the draft.
      echo "starter $file $(jq -r .id <<< "$asset")"
    else
      echo "conflict $file"
    fi
  done
}
plan=$(classify)
conflicts=$(awk '$1 == "conflict" { print $2 }' <<< "$plan")
if [[ -n $conflicts ]]; then
  while read -r file; do
    echo "::error::Release asset $file differs from the verified package."
  done <<< "$conflicts"
  fail "Release $tag is unchanged; the owner decides whether to discard it."
fi
if [[ $draft == false ]]; then
  missing=$(awk '$1 != "match" { print $2 }' <<< "$plan")
  [[ -z $missing ]] || fail "Published release $tag lacks $(tr '\n' ' ' <<< "$missing")"
  check_tag
  echo "Release $tag is published with the verified assets; nothing to change."
  exit 0
fi

# Every asset already in the draft passed: replace starters, add the missing ones.
while read -r class file asset_id <&3; do
  if [[ $class == starter ]]; then
    gh api -X DELETE "$api/releases/assets/$asset_id"
  fi
done 3<<< "$plan"
while read -r class file _ <&3; do
  if [[ $class != match ]]; then
    gh release upload "$tag" --repo "$GITHUB_REPOSITORY" "$file"
  fi
done 3<<< "$plan"
assets=$(gh api "$api/releases/$id/assets?per_page=100")
[[ -z $(classify | grep -v '^match ' || true) ]] || fail "Release $tag does not hold the verified assets after upload."
check_tag
gh release edit "$tag" --repo "$GITHUB_REPOSITORY" --draft=false
