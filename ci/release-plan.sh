#!/usr/bin/env bash
# The plan of a release run, decided from GitHub alone (design FORGE-12):
# published (skip building and publishing), build_run (take that run's artifacts)
# or build. The concurrency group makes every earlier run of the tag finished here.
set -euo pipefail

fail() { echo "::error::$*"; exit 1; }
out() {
  printf 'published=%s\nbuild=%s\nbuild_run=%s\n' "$1" "$2" "$3" >> "$GITHUB_OUTPUT"
  echo "Plan: published=$1 build=$2 build_run=${3:-none}"
}

if [[ $GITHUB_REF_TYPE != tag ]]; then
  out false true ''
  exit 0
fi
tag=$GITHUB_REF_NAME
[[ $RELEASE_COMMIT =~ ^[0-9a-f]{40}$ ]] || fail 'Malformed release commit.'
if [[ $GITHUB_EVENT_NAME == workflow_dispatch ]]; then
  [[ ${INTENT_ID:-} =~ ^[A-Za-z0-9._:-]{1,128}$ ]] ||
    fail 'A manual start on a tag needs the publication intent id (input intent).'
  [[ ${INTENT_COMMIT:-} =~ ^[0-9a-f]{40}$ ]] ||
    fail 'A manual start on a tag needs the full release commit (input release_commit).'
  [[ $INTENT_COMMIT == "$RELEASE_COMMIT" ]] ||
    fail "Tag $tag is at $RELEASE_COMMIT, not at the intent's release commit $INTENT_COMMIT; publishing nothing."
  echo "Publication intent $INTENT_ID: $tag at $RELEASE_COMMIT"
fi
[[ $GITHUB_RUN_ID =~ ^[0-9]+$ && ${GITHUB_RUN_ATTEMPT:-1} =~ ^[0-9]+$ ]] || fail 'Malformed run id.'
workflow=${GITHUB_WORKFLOW_REF%%@*}
workflow=${workflow##*/}
[[ $workflow =~ ^[A-Za-z0-9._-]+\.ya?ml$ ]] || fail 'Cannot name this workflow file.'
api="repos/$GITHUB_REPOSITORY"
read -ra targets <<< "$RELEASE_TARGETS"

# A draft can have a pending tag that REST lookups by tag omit.
# shellcheck disable=SC2016 # GraphQL variables are literal here.
release=$(gh api graphql -f owner="${GITHUB_REPOSITORY%/*}" -f repo="${GITHUB_REPOSITORY#*/}" -f tag="$tag" \
  -f query='query($owner: String!, $repo: String!, $tag: String!) {
    repository(owner: $owner, name: $repo) { release(tagName: $tag) { databaseId isDraft } }
  }' --jq '.data.repository.release // empty')
assets='[]'
if [[ -n $release ]]; then
  id=$(jq -er '.databaseId | select(type == "number")' <<< "$release")
  assets=$(gh api "$api/releases/$id/assets?per_page=100")
  jq -e 'type == "array"' <<< "$assets" >/dev/null || fail 'Unexpected release assets from GitHub.'
fi

# Published, with each archive's matching sidecar and uploaded bundle.
published() {
  local target archive digest sidecar_id sidecar
  jq -e '.isDraft == false' <<< "$release" >/dev/null || return 1
  for target in "${targets[@]}"; do
    archive="hgl-ai-$VERSION-$target.tar.gz"
    jq -e --arg n "$archive.sigstore.json" \
      'any(.[]; .name == $n and .state == "uploaded" and (.size | type == "number" and . > 0))' \
      <<< "$assets" >/dev/null || return 1
    digest=$(jq -r --arg n "$archive" '.[] | select(.name == $n and .state == "uploaded") | .digest' <<< "$assets")
    sidecar_id=$(jq -r --arg n "$archive.sha256" '.[] | select(.name == $n and .state == "uploaded") | .id' <<< "$assets")
    [[ $digest =~ ^sha256:[0-9a-f]{64}$ && $sidecar_id =~ ^[0-9]+$ ]] || return 1
    sidecar=$(gh api -H 'Accept: application/octet-stream' "$api/releases/assets/$sidecar_id") || return 1
    [[ ${sidecar%%[[:space:]]*} == "${digest#sha256:}" ]] || return 1
  done
}
if [[ -n $release ]] && published; then
  out true false ''
  exit 0
fi

# A run whose build jobs succeeded (before attempt $2) and whose artifacts remain.
built() {
  local names target
  names=$(gh api --paginate "$api/actions/runs/$1/jobs?filter=all&per_page=100" |
    jq -r --argjson before "$2" '.jobs[] | select(.run_attempt < $before and .conclusion == "success") | .name') ||
    fail "Cannot list the jobs of run $1."
  for target in "${targets[@]}"; do
    grep -Fqx "build $target" <<< "$names" || return 1
  done
  names=$(gh api --paginate "$api/actions/runs/$1/artifacts?per_page=100" |
    jq -r '.artifacts[] | select(.expired == false) | .name') ||
    fail "Cannot list the artifacts of run $1."
  for target in "${targets[@]}"; do
    grep -Fqx "hgl-ai-$target" <<< "$names" || return 1
  done
}
# This workflow's earlier runs on the tag's ref at R, earliest first; then this run's
# own earlier attempts (a re-run of every job).
runs=$(gh api --paginate "$api/actions/workflows/$workflow/runs?head_sha=$RELEASE_COMMIT&per_page=100" |
  jq -r --arg tag "$tag" --arg sha "$RELEASE_COMMIT" --argjson self "$GITHUB_RUN_ID" \
    '.workflow_runs[] | select(.head_branch == $tag and .head_sha == $sha and .status == "completed" and .id != $self) | .id' |
  sort -n)
if ((${GITHUB_RUN_ATTEMPT:-1} > 1)); then
  runs+=" self"
fi
build_run=''
for run in $runs; do
  before=1000000
  if [[ $run == self ]]; then
    run=$GITHUB_RUN_ID
    before=${GITHUB_RUN_ATTEMPT:-1}
  fi
  [[ $run =~ ^[0-9]+$ ]] || fail 'Unexpected run id from GitHub.'
  if built "$run" "$before"; then
    build_run=$run
    break
  fi
done

count=$(jq length <<< "$assets")
if [[ -n $build_run ]]; then
  out false false "$build_run"
elif [[ $count != 0 ]]; then
  fail "Release $tag holds $count assets and no run of this workflow at $RELEASE_COMMIT kept its build artifacts. A second build can give other digests, so this run builds nothing. The owner decides whether to discard the release (gh release delete $tag --yes --repo $GITHUB_REPOSITORY) and start again."
else
  out false true ''
fi
