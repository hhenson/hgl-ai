#!/bin/sh
# hgl-ai#1109: build, check and package one of hgl-ai's release targets, exactly as
# release.yml's `build` job does. The job and the repository's recipe step both call
# this script, so the two cannot drift.
#
# Usage: ci/release-package.sh TARGET
#
#   TARGET  a Rust target triple the release publishes for, for example
#           x86_64-unknown-linux-musl
#
# The package version is $VERSION when a caller sets it (the release's version job),
# else the hgl-ai package version of this checkout. The archive and its sha256 sidecar
# go to $DIST_DIR (default: dist) as hgl-ai-VERSION-TARGET.tar.gz and .sha256.
set -eu

target=${1:-}
case $target in
  '' | *[!a-z0-9_-]*)
    echo "usage: $0 TARGET (a Rust target triple)" >&2
    exit 2
    ;;
esac

# The checkout, wherever the caller ran from.
root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
cd "$root"

version=${VERSION:-}
if [ -z "$version" ]; then
  pkgid=$(cargo pkgid -p hgl-ai)
  version=${pkgid##*#}
  version=${version##*@}
fi
case $version in
  '' | *[!0-9A-Za-z.+-]*)
    echo "release-package: version '$version' is not a version" >&2
    exit 1
    ;;
esac

# The C toolchain for the C in the dependency tree (`ring`). The job and the recipe
# step give it; a musl build without it links against glibc and is caught below.
case $target in
  *-unknown-linux-musl)
    var="CC_$(printf '%s' "$target" | tr - _)"
    eval "cc=\${$var:-}"
    if [ "$cc" != musl-gcc ]; then
      echo "release-package: $target needs $var=musl-gcc" >&2
      exit 1
    fi
    ;;
esac

target_dir=${CARGO_TARGET_DIR:-target}
bin="$target_dir/$target/release/hgl-ai"

cargo build --release --locked -p hgl-ai --target "$target"

if [ ! -f "$bin" ]; then
  echo "release-package: no $bin" >&2
  exit 1
fi
file "$bin"

case $target in
  *-unknown-linux-*)
    if ! file "$bin" | grep -Eq 'statically linked|static-pie linked'; then
      echo "release-package: $bin is not static" >&2
      exit 1
    fi
    ;;
  *-apple-darwin)
    case $target in
      aarch64-*) arch=arm64 ;;
      x86_64-*) arch=x86_64 ;;
      *)
        echo "release-package: $target: no architecture check" >&2
        exit 1
        ;;
    esac
    # Ad hoc signature: arm64 macOS runs no unsigned code.
    codesign --force --sign - "$bin"
    got=$(lipo -archs "$bin")
    if [ "$got" != "$arch" ]; then
      echo "release-package: $bin is '$got', not $arch" >&2
      exit 1
    fi
    ;;
  *)
    echo "release-package: $target: no check for this platform" >&2
    exit 1
    ;;
esac

if ! "$bin" --version | grep -Fqx "hgl-ai $version"; then
  echo "release-package: $bin --version is not hgl-ai $version" >&2
  exit 1
fi

name="hgl-ai-$version-$target"
dist=${DIST_DIR:-dist}
mkdir -p "$dist/$name"
cp "$bin" LICENSE README.md "$dist/$name/"
(
  cd "$dist"
  tar -czf "$name.tar.gz" "$name"
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$name.tar.gz" > "$name.tar.gz.sha256"
  else
    shasum -a 256 "$name.tar.gz" > "$name.tar.gz.sha256"
  fi
  cat "$name.tar.gz.sha256"
)
