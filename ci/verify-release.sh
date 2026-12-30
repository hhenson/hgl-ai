#!/usr/bin/env bash
# Verify every target before extracting or running anything from the build.
set -euo pipefail

fail() {
  echo "::error::$*"
  if [[ -n ${BUILD_RUN:-} ]]; then
    echo "::error::Adopted run $BUILD_RUN will be selected again. If the release holds no assets, delete that run's build artifacts and re-run all jobs to rebuild. Otherwise preserve the artifacts for owner review."
  fi
  exit 1
}

. "$(dirname "$0")/sha256.sh"
cd "$RUNNER_TEMP/dist"
read -ra targets <<< "$RELEASE_TARGETS"
files=()
for target in "${targets[@]}"; do
  archive="hgl-ai-$VERSION-$target.tar.gz"
  bundle="$archive.sigstore.json"
  # Check the named archive, regardless of the filename in the sidecar.
  if ! read -r digest _ < "$archive.sha256" ||
    [[ ! $digest =~ ^[0-9a-f]{64}$ || $(sha256 "$archive" | cut -d' ' -f1) != "$digest" ]]; then
    fail "Checksum verification failed for $archive."
  fi
  [[ -s $bundle ]] || fail "Missing or empty $bundle."
  # A branch can have the same short name and commit as the tag.
  gh attestation verify "$archive" --bundle "$bundle" --repo "$GITHUB_REPOSITORY" \
    --cert-identity "$GITHUB_SERVER_URL/$GITHUB_REPOSITORY/.github/workflows/release.yml@$GITHUB_REF" \
    --source-ref "$GITHUB_REF" --cert-oidc-issuer https://token.actions.githubusercontent.com ||
    fail "Build provenance verification failed for $archive at $GITHUB_REF."
  files+=("$archive" "$archive.sha256" "$bundle")
done

# Publication downloads the artifacts again. Bind it to exactly these files.
{
  echo 'manifest<<EOF'
  sha256 "${files[@]}"
  echo EOF
} >> "$GITHUB_OUTPUT"
