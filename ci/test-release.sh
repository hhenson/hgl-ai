#!/usr/bin/env bash
set -e -o pipefail

export VERSION=2026.11.1 GITHUB_REPOSITORY=example/hgl-ai
export RELEASE_TARGETS=x86_64-unknown-linux-musl
export RELEASE_COMMIT=0123456789abcdef0123456789abcdef01234567
RUNNER_TEMP=$(mktemp -d "${RUNNER_TEMP:-${TMPDIR:?Set TMPDIR for the release test}}/release-test.XXXXXX")
export RUNNER_TEMP
trap 'rm -rf "$RUNNER_TEMP"' EXIT

mkdir "$RUNNER_TEMP/dist"
archive="hgl-ai-$VERSION-$RELEASE_TARGETS.tar.gz"
printf 'verified archive\n' > "$RUNNER_TEMP/dist/$archive"
(cd "$RUNNER_TEMP/dist" && sha256sum "$archive" > "$archive.sha256")

# Stub all GitHub calls. Any mutation or unexpected read fails the test.
gh() {
  case "$1 $2" in
    "api repos/$GITHUB_REPOSITORY/commits/refs/tags/$VERSION")
      printf '%s\n' "$RELEASE_COMMIT" ;;
    'api graphql')
      printf '{"databaseId":1,"isDraft":false}\n' ;;
    "api repos/$GITHUB_REPOSITORY/releases/1/assets")
      printf '%s\n' "$MOCK_RELEASE_ASSETS" ;;
    *)
      printf 'Unexpected GitHub call: %s\n' "$*" >&2
      exit 99 ;;
  esac
}
export -f gh

expect_failure() {
  local output status=0
  output=$(bash ci/publish-release.sh 2>&1) || status=$?
  if [[ $status != 1 || $output != "$1" ]]; then
    printf 'Unexpected status %s or output:\n%s\n' "$status" "$output" >&2
    exit 1
  fi
}

export MOCK_RELEASE_ASSETS='[]'
expect_failure "::error::Release $VERSION is published with no assets. Run the command below to delete the release and keep the tag, then re-run the failed jobs.
gh release delete $VERSION --yes --repo $GITHUB_REPOSITORY"
echo 'PASS: empty published release prints the tag-preserving recovery command'

MOCK_RELEASE_ASSETS='[{"name":"other.tar.gz","state":"uploaded"}]'
expect_failure "::error::Release asset $archive differs from the verified package."
echo 'PASS: published release with different assets fails verification'

MOCK_RELEASE_ASSETS=$(
  cd "$RUNNER_TEMP/dist"
  sha256sum "$archive" "$archive.sha256" |
    jq -Rn '[inputs | split("  ") | {name: .[1], digest: ("sha256:" + .[0]), state: "uploaded"}]'
)
bash ci/publish-release.sh
echo 'PASS: published release with the verified assets needs no changes'
