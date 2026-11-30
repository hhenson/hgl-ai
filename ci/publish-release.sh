#!/usr/bin/env bash
set -e -o pipefail

cd "$RUNNER_TEMP/dist"
read -ra targets <<< "$RELEASE_TARGETS"
files=()
for target in "${targets[@]}"; do
  archive="hgl-ai-$VERSION-$target.tar.gz"
  if [[ ! -f $archive || ! -f $archive.sha256 ]]; then
    echo "::error::Missing archive or SHA-256 sidecar for $target."
    exit 1
  fi
  files+=("$archive" "$archive.sha256")
done
tag=$VERSION
api="repos/$GITHUB_REPOSITORY"
check_tag() {
  if [[ $(gh api "$api/commits/refs/tags/$tag" --jq .sha 2>/dev/null) != "$RELEASE_COMMIT" ]]; then
    echo '::error::The release tag no longer points to the verified commit.'
    exit 1
  fi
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
id=$(jq -er .databaseId <<< "$release")
draft=$(jq -r .isDraft <<< "$release")
assets=$(gh api "$api/releases/$id/assets")
if [[ $draft == false ]] && jq -e 'type == "array" and length == 0' <<< "$assets" >/dev/null; then
  echo "::error::Release $tag is published with no assets. Run the command below to delete the release and keep the tag, then re-run the failed jobs."
  echo "gh release delete $tag --yes --repo $GITHUB_REPOSITORY"
  exit 1
fi
for file in "${files[@]}"; do
  want=$(sha256sum "$file")
  asset=$(jq -c --arg name "$file" '.[] | select(.name == $name)' <<< "$assets")
  # A failed upload can leave an empty starter asset in the draft.
  if [[ $draft == true && $(jq -r .state <<< "$asset") == starter ]]; then
    asset_id=$(jq -er '.id | select(type == "number")' <<< "$asset")
    gh api -X DELETE "$api/releases/assets/$asset_id"
    asset=''
  fi
  if [[ -z $asset && $draft == true ]]; then
    gh release upload "$tag" --repo "$GITHUB_REPOSITORY" "$file"
  elif [[ -z $asset ]] || ! jq -e --arg digest "sha256:${want%% *}" \
    '.state == "uploaded" and .digest == $digest' <<< "$asset" >/dev/null; then
    echo "::error::Release asset $file differs from the verified package."
    exit 1
  fi
done
check_tag
if [[ $draft == true ]]; then
  gh release edit "$tag" --repo "$GITHUB_REPOSITORY" --draft=false
fi
