#!/bin/sh
# Use Ubuntu's signed, dated indexes and only the exact package versions passed in.
set -eu
snapshot=$1
shift
case "$snapshot" in
    ????????T??????Z) ;;
    *) echo 'Invalid Ubuntu snapshot timestamp.' >&2; exit 1 ;;
esac
sources=${APT_SOURCES:-/etc/apt/sources.list.d/ubuntu.sources}
dir=$(mktemp -d)
trap 'rm -rf "$dir"' EXIT
# Preserve suites, components, architectures and Signed-By; do not change the image sources.
sed -e "s|http://archive.ubuntu.com/ubuntu|https://snapshot.ubuntu.com/ubuntu/$snapshot|g" \
    -e "s|http://security.ubuntu.com/ubuntu|https://snapshot.ubuntu.com/ubuntu/$snapshot|g" \
    -e "s|http://ports.ubuntu.com/ubuntu-ports|https://snapshot.ubuntu.com/ubuntu/$snapshot|g" \
    "$sources" > "$dir/snapshot.sources"
if ! grep -q "https://snapshot.ubuntu.com/ubuntu/$snapshot" "$dir/snapshot.sources" ||
   grep -Eq 'http(s)?://(archive|security|ports)\.ubuntu\.com/' "$dir/snapshot.sources"; then
    echo 'Could not configure the Ubuntu snapshot source.' >&2
    exit 1
fi
# The minimal Ubuntu base may not have CA certificates yet. APT still verifies
# Ubuntu's signed Release files and package hashes with its installed archive key.
apt_snapshot() {
    if [ ! -s /etc/ssl/certs/ca-certificates.crt ]; then
        set -- -o Acquire::https::snapshot.ubuntu.com::Verify-Peer=false "$@"
    fi
    apt-get -o "Dir::Etc::sourcelist=$dir/snapshot.sources" -o Dir::Etc::sourceparts=- \
        -o Acquire::Check-Valid-Until=false -o Acquire::Retries=3 "$@"
}
log="$dir/apt.log"
echo "Ubuntu package source: snapshot.ubuntu.com ($snapshot)"
for attempt in 1 2 3; do
    if apt_snapshot -o APT::Update::Error-Mode=any update >"$log" 2>&1; then
        cat "$log"
        if DEBIAN_FRONTEND=noninteractive apt_snapshot install -y --no-install-recommends "$@" >"$log" 2>&1; then
            cat "$log"
            exit 0
        fi
    fi
    cat "$log" >&2
    if grep -Eq "Version .* (for .* )?was not found|Unable to locate package|has no installation candidate" "$log"; then
        echo "Pinned package unavailable in Ubuntu snapshot $snapshot; check containers/versions.toml." >&2
        exit 1
    fi
    if ! grep -Eqi 'failed to fetch|unable to connect|connection failed|connection timed out|temporary failure resolving|could not resolve|network is unreachable|connection refused|could not connect' "$log"; then
        echo "Ubuntu snapshot $snapshot apt failure; see the error above." >&2
        exit 1
    fi
    if [ "$attempt" != 3 ]; then sleep "$((attempt * 5))"; fi
done
echo "Infrastructure failure: Ubuntu snapshot $snapshot unreachable; re-run the image build." >&2
exit 1
