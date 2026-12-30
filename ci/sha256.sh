# shellcheck shell=sh
# Sourced by the release scripts. `sha256 FILE...` prints what `sha256sum` does, also on
# macOS, which may have `shasum` alone.
sha256() {
  if command -v sha256sum > /dev/null 2>&1; then
    sha256sum "$@"
  else
    shasum -a 256 "$@"
  fi
}
