#!/bin/sh
# Build, check and package the units for one of hgl-ai's release targets, as release.yml's
# `build` job does.
#
# Usage: ci/release-package.sh TARGET
#
#   TARGET  a Rust target triple the release publishes for, for example
#           x86_64-unknown-linux-musl
#
# The archive holds each unit whose `unit.toml` names the target's platform, in the layout
# that the front reads (units/cli):
#
#   bin/hgl-ai                        the front
#   units/<unit>/unit.toml
#   units/<unit>/bin/hgl-ai-<unit>    the unit's program, and any other that it builds
#   contracts/                        the contract tree that the installer stages
#   LICENSE README.md
#
# The version is that of units/cli. $VERSION, where a caller sets it, has to be the same.
# The programs name the commit $HGL_AI_BUILD_COMMIT, else this checkout's. The archive and
# its sha256 sidecar go to $DIST_DIR, else dist/.
set -eu

fail() {
  echo "release-package: $*" >&2
  exit 1
}

target=${1:-}
case $target in
  *-unknown-linux-*) system=linux ;;
  *-apple-darwin) system=macos ;;
  *)
    echo "usage: $0 TARGET (a Rust target triple for Linux or macOS)" >&2
    exit 2
    ;;
esac
case $target in
  x86_64-*) platform=$system-x86_64 arch=x86_64 ;;
  aarch64-*) platform=$system-arm64 arch=arm64 ;;
  *) fail "$target: no platform of that processor" ;;
esac

# The C toolchain for the C in the dependency tree (`ring`). A musl build without it links
# against glibc and is caught below.
case $target in
  *-unknown-linux-musl)
    var="CC_$(printf '%s' "$target" | tr - _)"
    eval "cc=\${$var:-}"
    [ "$cc" = musl-gcc ] || fail "$target needs $var=musl-gcc"
    ;;
esac

# The checkout, wherever the caller ran from.
root=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd)
cd "$root"
. ci/sha256.sh

version=$(cargo metadata --no-deps --locked --format-version 1 --manifest-path units/cli/Cargo.toml |
  jq -er '.packages[0].version')
[ "${VERSION:-$version}" = "$version" ] || fail "units/cli is $version, not $VERSION"

HGL_AI_BUILD_COMMIT=${HGL_AI_BUILD_COMMIT:-$(git rev-parse HEAD)}
export HGL_AI_BUILD_COMMIT
# One for all units, so that what they share is compiled once.
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$root/target}"

name="hgl-ai-$version-$target"
dist=${DIST_DIR:-dist}
mkdir -p "$dist"
dist=$(CDPATH='' cd -- "$dist" && pwd)
work=$(mktemp -d "$dist/package.XXXXXXXX")
trap 'rm -rf "$work"' EXIT
tree=$work/$name

# Each program alone: that it runs on a bare host of the target.
check() {
  case $system in
    linux)
      file "$1" | grep -Eq 'statically linked|static-pie linked' || fail "$1 is not static"
      ;;
    macos)
      # Ad hoc signature: arm64 macOS runs no unsigned code.
      codesign --force --sign - "$1"
      got=$(lipo -archs "$1")
      [ "$got" = "$arch" ] || fail "$1 is '$got', not $arch"
      ;;
  esac
}

# The `platforms` of a unit.toml, one on a line. No program that is there before the build
# prints them. This reads a list of plain strings and refuses every other form.
platforms() {
  awk '
    function bad(why) { print FILENAME ": platforms: " why > "/dev/stderr"; failed = 1; exit 1 }
    { sub(/#.*/, "") }
    /^[ \t]*\[/ && !list { exit }
    /^[ \t]*platforms[ \t]*=/ && !list { list = 1; sub(/^[^=]*=/, "") }
    list { text = text $0; if (/\]/) { done = 1; exit } }
    END {
      if (failed) exit 1
      if (!done) bad("no list that ends")
      gsub(/[ \t\r]/, "", text)
      sub(/,\]$/, "]", text)
      if (text !~ /^\["[a-z0-9_-]+"(,"[a-z0-9_-]+")*\]$/) bad("not a list of plain strings")
      gsub(/[]["]/, "", text)
      gsub(/,/, "\n", text)
      print text
    }' "$1"
}

# Two units build a program of one name, so each is taken away before the next is built.
for manifest in units/*/unit.toml; do
  unit=${manifest#units/}
  unit=${unit%/unit.toml}
  names=$(platforms "$manifest") || fail "cannot read the platforms of $manifest"
  printf '%s\n' "$names" | grep -Fqx "$platform" || continue
  echo "release-package: $unit" >&2
  cargo build --release --locked --bins --target "$target" \
    --manifest-path "units/$unit/Cargo.toml" --message-format=json-render-diagnostics > "$work/built"
  jq -r 'select(.reason == "compiler-artifact" and .executable != null) | .executable' \
    "$work/built" > "$work/programs"
  count=$(wc -l < "$work/programs")
  bin=$tree/units/$unit/bin
  mkdir -p "$bin"
  cp "$manifest" "$tree/units/$unit/"
  while read -r program; do
    as=${program##*/}
    # A unit's only program is the one that the front runs, whatever Cargo calls it.
    [ "$count" -ne 1 ] || as=hgl-ai-$unit
    cp "$program" "$bin/$as"
    check "$bin/$as"
  done < "$work/programs"
  [ -x "$bin/hgl-ai-$unit" ] || fail "$unit builds no hgl-ai-$unit"
done

[ -d "$tree/units/cli" ] || fail "units/cli is not for $platform"
# The front is no unit that a front starts.
mkdir "$tree/bin"
mv "$tree/units/cli/bin/hgl-ai-cli" "$tree/bin/hgl-ai"
rmdir "$tree/units/cli/bin"
cp -R contracts LICENSE README.md "$tree/"

(
  cd "$work"
  # Without the `._*` files in which the tar of macOS keeps a file's attributes.
  COPYFILE_DISABLE=1 tar -czf "$name.tar.gz" "$name"
  sha256 "$name.tar.gz" > "$name.tar.gz.sha256"
)

# The archive as a user gets it: unpacked elsewhere, by the front, with no root named.
mkdir "$work/unpacked"
tar -xzf "$work/$name.tar.gz" -C "$work/unpacked"
front=$work/unpacked/$name/bin/hgl-ai
unset HGL_AI_ROOT
short=$(printf '%.12s' "$HGL_AI_BUILD_COMMIT")
said=$("$front" --version) || fail "$front --version failed"
[ "$said" = "hgl-ai $version ($short)" ] ||
  fail "$front --version is not hgl-ai $version ($short)"
"$front" help --json > "$work/help" || fail 'the front lists no groups'
for group in checks install tree bridge; do
  jq -e --arg g "$group" '[.. | strings] | index($g)' "$work/help" > /dev/null ||
    fail "the front lists no group $group"
done
"$front" help install > /dev/null || fail 'the front does not run the program of a unit'

mv "$work/$name.tar.gz" "$work/$name.tar.gz.sha256" "$dist/"
cat "$dist/$name.tar.gz.sha256"
