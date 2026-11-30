#!/bin/sh
# Install only the exact versions passed by the image lock.
set -eu
sources=${APT_SOURCES:-/etc/apt/sources.list.d/ubuntu.sources}
log=$(mktemp)
trap 'rm -f "$log"' EXIT

for mirror in primary azure; do
    if [ "$mirror" = azure ]; then
        echo 'Switching Ubuntu apt sources to the Azure mirror.'
        sed -i -e 's|http://archive.ubuntu.com/ubuntu|http://azure.archive.ubuntu.com/ubuntu|g' \
            -e 's|http://security.ubuntu.com/ubuntu|http://azure.archive.ubuntu.com/ubuntu|g' "$sources"
    fi
    for attempt in 1 2 3; do
        # Error-Mode=any prevents a partially failed update from using stale indexes.
        if apt-get -o Acquire::Retries=3 -o APT::Update::Error-Mode=any update >"$log" 2>&1; then
            cat "$log"
            if DEBIAN_FRONTEND=noninteractive apt-get -o Acquire::Retries=3 install -y --no-install-recommends "$@" >"$log" 2>&1; then
                cat "$log"
                exit 0
            fi
        fi
        cat "$log" >&2
        if grep -Eq "Version .* (for .* )?was not found|Unable to locate package|has no installation candidate" "$log"; then
            echo 'Pinned Ubuntu package unavailable; check containers/versions.toml.' >&2
            exit 1
        fi
        if ! grep -Eqi 'failed to fetch|unable to connect|connection failed|connection timed out|temporary failure resolving|could not resolve|network is unreachable|connection refused|could not connect' "$log"; then
            echo 'Ubuntu apt failed; see the error above.' >&2
            exit 1
        fi
        if [ "$attempt" != 3 ]; then sleep "$((attempt * 5))"; fi
    done
done
echo 'Infrastructure failure: Ubuntu mirrors unreachable; re-run the image build.' >&2
exit 1
