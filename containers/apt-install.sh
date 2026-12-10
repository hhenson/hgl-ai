#!/bin/sh
# Install current Ubuntu packages from the live archive (hgl-ai#1554), trying each
# configured mirror of the base image's source family in turn. No exact versions:
# Ubuntu removes superseded -updates and -security versions from the archive.
set -eu
sources=${APT_SOURCES:-/etc/apt/sources.list.d/ubuntu.sources}

# Every URI in the base image must belong to the same configured family.
# A deb822 field may contain several entries or continue on the next line.
classify_sources() {
    awk -v archive="$APT_ARCHIVE_ORIGINS" -v ports="$APT_PORTS_ORIGINS" '
        BEGIN {
            archive = " " archive " "; gsub(/\/ /, " ", archive)
            ports = " " ports " "; gsub(/\/ /, " ", ports)
        }
        function reject() { invalid = 1; exit 1 }
        function classify(uri,    f) {
            if (!sub(/^https?:\/\//, "", uri)) reject()
            sub(/\/$/, "", uri)
            if (index(archive, " " uri " ")) f = "archive"
            else if (index(ports, " " uri " ")) f = "ports"
            else reject()
            if (family && family != f) reject()
            family = f
        }
        /^#/ {next}
        tolower($0) ~ /^uris:/ {uris=1; sub(/^[^:]+:[[:space:]]*/, ""); for (i=1;i<=NF;i++) classify($i); next}
        /^[[:space:]]/ && uris {for (i=1;i<=NF;i++) classify($i); next}
        {uris=0}
        END {if (invalid || !family) exit 1; print family}
    ' "$sources" || { echo 'Could not configure Ubuntu package sources.' >&2; return 1; }
}

if [ "${1:-}" = --classify-sources ]; then
    classify_sources
    exit
fi
if [ "$#" = 0 ]; then
    echo 'No Ubuntu packages to install.' >&2; exit 1
fi
# Each argument is a package name, or name>=version where the lock sets a floor.
# Exact and upper-bound versions are refused: the archive removes superseded versions.
names=
floors=
for word in "$@"; do
    case "$word" in
        *'>='*) name=${word%%>=*}; floors="$floors $word" ;;
        *[=\<\>]*) echo "Refusing an exact or upper-bound Ubuntu package version: $word" >&2; exit 1 ;;
        *) name=$word ;;
    esac
    case "$name" in
        [a-z0-9]*) ;;
        *) echo "Invalid Ubuntu package name: $name" >&2; exit 1 ;;
    esac
    case "$name" in
        *[!a-z0-9+.-]*) echo "Invalid Ubuntu package name: $name" >&2; exit 1 ;;
    esac
    names="$names $name"
done
manifest=${APT_MANIFEST:-/usr/share/hgl-ai/ubuntu-packages.txt}
family=$(classify_sources)
dir=$(mktemp -d)
trap 'rm -rf "$dir"' EXIT
log="$dir/apt.log"
packages() {
    dpkg-query -W -f '${Package}=${Version}\n' | LC_ALL=C sort
}
packages > "$dir/before"

case "$family" in
    archive) mirrors=$APT_ARCHIVE_MIRRORS ;;
    ports) mirrors=$APT_PORTS_MIRRORS ;;
esac
set -f
installed=no
for source in $mirrors; do
    # Replace only the checked URIs. Keep suites, components and Signed-By.
    awk -v uri="$source" '
        /^#/ {print; next}
        tolower($0) ~ /^uris:/ {print "URIs: " uri; uris=1; next}
        /^[[:space:]]/ && uris {next}
        {uris=0; print}
    ' "$sources" > "$dir/current.sources"
    echo "Ubuntu package source: $source"
    apt_source() {
        limit=$1
        shift
        timeout "$limit" apt-get -o "Dir::Etc::sourcelist=$dir/current.sources" -o Dir::Etc::sourceparts=- \
            -o Acquire::Retries=3 -o Acquire::http::Timeout=10 -o Acquire::https::Timeout=10 "$@"
    }
    status=0
    if apt_source 120 -o APT::Update::Error-Mode=any update >"$log" 2>&1; then
        cat "$log"
        # shellcheck disable=SC2086 # one word per package
        if DEBIAN_FRONTEND=noninteractive apt_source 1200 install -y --no-install-recommends $names >"$log" 2>&1; then
            cat "$log"
            installed=yes
            break
        else status=$?; fi
    else status=$?; fi
    cat "$log" >&2
    if grep -Eq "Unable to locate package|has no installation candidate" "$log"; then
        echo "An Ubuntu package in containers/versions.toml is not in the archive; nothing installed." >&2
        exit 1
    elif [ "$status" = 124 ] || grep -Eqi 'failed to fetch|unable to connect|connection failed|connection timed out|temporary failure resolving|could not resolve|network is unreachable|connection refused|could not connect|timed out|500|502|503|504|429|404 Not Found|does not have a Release file|TLS connection was non-properly terminated' "$log"; then
        echo "Source $source unavailable; trying the next source." >&2
    else
        echo "Ubuntu apt failed using $source (exit $status); see the error above." >&2
        exit 1
    fi
done
if [ "$installed" != yes ]; then
    echo 'All Ubuntu sources unreachable (infrastructure); re-run the image build.' >&2
    exit 1
fi

# Record what this install resolved, for traceability: each package it added or
# upgraded, then the image's full list.
packages > "$dir/after"
LC_ALL=C comm -13 "$dir/before" "$dir/after" | sed 's/^/Ubuntu package installed: /'
mkdir -p "$(dirname "$manifest")"
cp "$dir/after" "$manifest"
echo "Ubuntu package list: $manifest ($(wc -l < "$manifest" | tr -d ' ') packages)"

for floor in $floors; do
    name=${floor%%>=*}
    minimum=${floor#*>=}
    version=$(dpkg-query -W -f '${Version}' "$name")
    if ! dpkg --compare-versions "$version" ge "$minimum"; then
        echo "Ubuntu package $name $version is below the lock's minimum $minimum." >&2
        exit 1
    fi
    echo "Ubuntu package $name $version meets the minimum $minimum."
done
