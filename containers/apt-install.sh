#!/bin/sh
# Try each Ubuntu source with the exact package versions from the image lock.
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
snapshot=${1:-}
shift
case "$snapshot" in
    [0-9][0-9][0-9][0-9][0-9][0-9][0-9][0-9]T[0-9][0-9][0-9][0-9][0-9][0-9]Z) ;;
    *) echo 'Invalid Ubuntu snapshot timestamp.' >&2; exit 1 ;;
esac
family=$(classify_sources)
dir=$(mktemp -d)
trap 'rm -rf "$dir"' EXIT
suite=$(sed -n 's/^Suites: *\([^ ]*\).*/\1/p' "$sources" | head -n 1)
log="$dir/apt.log"
pin_failure=no
if [ -z "${APT_PLAN:-}" ]; then
    echo 'Missing locked Ubuntu apt plan.' >&2; exit 1
fi
printf '%s\n' $APT_PLAN | LC_ALL=C sort > "$dir/expected.plan"

case "$family" in
    archive) mirrors=$APT_ARCHIVE_MIRRORS ;;
    ports) mirrors=$APT_PORTS_MIRRORS ;;
esac
set -f
snapshot_down=no
apt_source() {
    limit=$1
    shift
    if [ "$source" = snapshot ]; then
        set -- -o Acquire::Check-Valid-Until=false "$@"
    fi
    timeout "$limit" apt-get -o "Dir::Etc::sourcelist=$dir/current.sources" -o Dir::Etc::sourceparts=- \
        -o "Acquire::Retries=$retries" \
        -o Acquire::http::Timeout=10 -o Acquire::https::Timeout=10 -o "$tls_option" "$@"
}
# One attempt at $source: install the locked plan and exit 0, or set outcome to
# pin (a pin is missing) or transient (the source is unavailable). Anything else exits.
try_source() {
    status=0
    if apt_source "$update_limit" -o APT::Update::Error-Mode=any update >"$log" 2>&1; then
        cat "$log"
        if LC_ALL=C DEBIAN_FRONTEND=noninteractive apt_source "$install_limit" \
            --simulate install --no-install-recommends "$@" >"$dir/selected.plan" 2>&1; then
            if ! awk '/^Inst / {
                for (i = 3; i <= NF; i++) {
                    if ($i ~ /^\(/) {
                        print $2 "=" substr($i, 2)
                        next
                    }
                }
                print "Could not parse apt plan line: " $0 > "/dev/stderr"
                exit 1
            }' "$dir/selected.plan" > "$dir/actual.unsorted"; then
                cat "$dir/selected.plan" >&2
                exit 1
            fi
            LC_ALL=C sort "$dir/actual.unsorted" > "$dir/actual.plan"
            if grep -q '^Remv ' "$dir/selected.plan" || [ "$(cat "$dir/expected.plan")" != "$(cat "$dir/actual.plan")" ]; then
                echo "Ubuntu apt plan from $source differs from containers/versions.toml; nothing installed." >&2
                grep '^Remv ' "$dir/selected.plan" >&2 || true
                comm -3 "$dir/expected.plan" "$dir/actual.plan" >&2
                exit 1
            fi
            if DEBIAN_FRONTEND=noninteractive apt_source "$install_limit" install -y --no-install-recommends "$@" >"$log" 2>&1; then
                cat "$log"
                exit 0
            else status=$?; fi
        else
            status=$?
            cat "$dir/selected.plan" > "$log"
        fi
    else status=$?; fi
    cat "$log" >&2
    if grep -Eq "Version .* (for .* )?was not found|Unable to locate package|has no installation candidate" "$log"; then
        outcome=pin
    elif [ "$status" = 124 ] || grep -Eqi 'failed to fetch|unable to connect|connection failed|connection timed out|temporary failure resolving|could not resolve|network is unreachable|connection refused|could not connect|timed out|500|502|503|504|429|404 Not Found|does not have a Release file|TLS connection was non-properly terminated' "$log"; then
        outcome=transient
    else
        echo "Ubuntu apt failed using $source (exit $status); see the error above." >&2
        exit 1
    fi
}
for source in snapshot $mirrors; do
    update_limit=45
    install_limit=600
    attempts=1
    retries=1
    uri=$source
    if [ "$source" = snapshot ]; then
        uri="${APT_SNAPSHOT_BASE%/}/$snapshot"
        update_limit=180
        install_limit=1800
        # snapshot.ubuntu.com answers 5xx to about half of all requests for minutes at a
        # time (hgl-ai#1554), and it is the only source of superseded pins. Let apt retry
        # each file with its own backoff, then retry the whole attempt before the mirrors.
        retries=10
        attempts=4
    fi
    # Replace only the checked URIs. Keep suites, components and Signed-By.
    awk -v uri="$uri" '
        /^#/ {print; next}
        tolower($0) ~ /^uris:/ {print "URIs: " uri; uris=1; next}
        /^[[:space:]]/ && uris {next}
        {uris=0; print}
    ' "$sources" > "$dir/current.sources"
    echo "Ubuntu package source: $source ($uri)"
    # The minimal image may not have a CA bundle. APT still verifies the signed
    # Release files and package hashes using the Ubuntu archive keyring.
    tls_option='Acquire::https::Verify-Peer=true'
    if [ "$source" = snapshot ]; then
        if [ ! -s /etc/ssl/certs/ca-certificates.crt ]; then
            host=${uri#https://}
            host=${host%%/*}
            tls_option="Acquire::https::${host%%:*}::Verify-Peer=false"
        fi
        probe=failed
        if [ -n "$suite" ]; then
            # Do not let one transient failure discard the only source of superseded pins.
            for attempt in 1 2 3 4 5; do
                if timeout 15 "${APT_HELPER:-/usr/lib/apt/apt-helper}" -o Acquire::Retries=0 \
                    -o Acquire::https::Timeout=10 -o "$tls_option" download-file \
                    "$uri/dists/$suite/InRelease" "$dir/probe" >"$log" 2>&1; then
                    probe=ok
                    break
                fi
                if [ "$attempt" != 5 ]; then
                    echo "Snapshot probe failed (attempt $attempt/5); retrying." >&2
                    sleep "$((attempt * 5))"
                fi
            done
        fi
        if [ "$probe" != ok ]; then
            snapshot_down=yes
            echo "Snapshot probe failed; trying the next source." >&2
            continue
        fi
    fi
    attempt=1
    while :; do
        try_source "$@"
        if [ "$outcome" != transient ] || [ "$attempt" -ge "$attempts" ]; then
            break
        fi
        delay=$((20 << (attempt - 1)))
        echo "Source $source unavailable (attempt $attempt/$attempts); retrying in ${delay}s." >&2
        sleep "$delay"
        attempt=$((attempt + 1))
    done
    if [ "$outcome" = pin ]; then
        pin_failure=yes
        echo "Pinned package missing from $source; trying the next source." >&2
    else
        [ "$source" != snapshot ] || snapshot_down=yes
        echo "Source $source unavailable; trying the next source." >&2
    fi
done
if [ "$pin_failure" = yes ] && [ "$snapshot_down" = yes ]; then
    # The mirrors drop superseded versions, so only the snapshot serves an older lock.
    echo "Pinned Ubuntu package unavailable from the reachable sources, and snapshot $snapshot was unreachable (infrastructure); re-run the image build. If it persists, check the lock with 'hgl-ai-ci image check-snapshot'." >&2
elif [ "$pin_failure" = yes ]; then
    echo 'Pinned Ubuntu package unavailable from the reachable sources; check containers/versions.toml.' >&2
else
    echo 'All Ubuntu sources unreachable (infrastructure); re-run the image build.' >&2
fi
exit 1
