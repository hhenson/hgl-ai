#!/bin/sh
# Try each Ubuntu source with the exact package versions from the image lock.
set -eu
snapshot=${1:-}
shift
case "$snapshot" in
    [0-9][0-9][0-9][0-9][0-9][0-9][0-9][0-9]T[0-9][0-9][0-9][0-9][0-9][0-9]Z) ;;
    *) echo 'Invalid Ubuntu snapshot timestamp.' >&2; exit 1 ;;
esac
sources=${APT_SOURCES:-/etc/apt/sources.list.d/ubuntu.sources}
dir=$(mktemp -d)
trap 'rm -rf "$dir"' EXIT
# Refuse unknown sources rather than accidentally mixing repositories.
if ! grep -Eq 'https?://(archive|security)\.ubuntu\.com/ubuntu|https?://ports\.ubuntu\.com/ubuntu-ports' "$sources"; then
    echo 'Could not configure Ubuntu package sources.' >&2; exit 1
fi
suite=$(sed -n 's/^Suites: *\([^ ]*\).*/\1/p' "$sources" | head -n 1)
log="$dir/apt.log"
pin_failure=no
if [ -z "${APT_PLAN:-}" ]; then
    echo 'Missing locked Ubuntu apt plan.' >&2; exit 1
fi
printf '%s\n' $APT_PLAN | LC_ALL=C sort > "$dir/expected.plan"

# Stay in the mirror family the image's own URIs name. ports has no amd64, so
# an archive image must never fall back to it.
if grep -Eq '^URIs:.*ports\.ubuntu\.com/ubuntu-ports' "$sources"; then
    order='snapshot ports'
else
    order='snapshot azure archive'
fi

for source in $order; do
    # Only the snapshot keeps superseded pins and it can be slow, so it gets
    # longer. The Acquire timeouts below still bound a stalled connection.
    update_limit=45
    install_limit=600
    case "$source" in
        snapshot)
            uri="https://snapshot.ubuntu.com/ubuntu/$snapshot"
            update_limit=180
            install_limit=1800
            ;;
        azure) uri='http://azure.archive.ubuntu.com/ubuntu' ;;
        archive) uri='http://archive.ubuntu.com/ubuntu' ;;
        ports) uri='http://ports.ubuntu.com/ubuntu-ports' ;;
    esac
    # Keep suites, components, architectures and Signed-By without modifying the image.
    sed -E -e "s|https?://archive.ubuntu.com/ubuntu|$uri|g" \
        -e "s|https?://security.ubuntu.com/ubuntu|$uri|g" \
        -e "s|https?://ports.ubuntu.com/ubuntu-ports|$uri|g" \
        "$sources" > "$dir/current.sources"
    if grep -E '^URIs:' "$dir/current.sources" | grep -Eo 'https?://[^[:space:]]+' | grep -vF "$uri" >/dev/null; then
        echo 'Could not configure Ubuntu package sources.' >&2; exit 1
    fi
    echo "Ubuntu package source: $source ($uri)"
    # The minimal image may not have a CA bundle. APT still verifies the signed
    # Release files and package hashes using the Ubuntu archive keyring.
    tls_option='Acquire::https::snapshot.ubuntu.com::Verify-Peer=true'
    if [ ! -s /etc/ssl/certs/ca-certificates.crt ]; then
        tls_option='Acquire::https::snapshot.ubuntu.com::Verify-Peer=false'
    fi
    if [ "$source" = snapshot ]; then
        probe=failed
        if [ -n "$suite" ]; then
            # Do not let one transient failure discard the only source of superseded pins.
            for attempt in 1 2 3; do
                if timeout 15 "${APT_HELPER:-/usr/lib/apt/apt-helper}" -o Acquire::Retries=0 \
                    -o Acquire::https::Timeout=10 -o "$tls_option" download-file \
                    "$uri/dists/$suite/InRelease" "$dir/probe" >"$log" 2>&1; then
                    probe=ok
                    break
                fi
                if [ "$attempt" != 3 ]; then
                    echo "Snapshot probe failed (attempt $attempt/3); retrying." >&2
                    sleep "$((attempt * 5))"
                fi
            done
        fi
        if [ "$probe" != ok ]; then
            echo "Snapshot probe failed; trying the next source." >&2
            continue
        fi
    fi
    apt_source() {
        limit=$1
        shift
        if [ "$source" = snapshot ]; then
            set -- -o Acquire::Check-Valid-Until=false "$@"
        fi
        timeout "$limit" apt-get -o "Dir::Etc::sourcelist=$dir/current.sources" -o Dir::Etc::sourceparts=- \
            -o Acquire::Retries=1 \
            -o Acquire::http::Timeout=10 -o Acquire::https::Timeout=10 -o "$tls_option" "$@"
    }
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
        pin_failure=yes
        echo "Pinned package missing from $source; trying the next source." >&2
    elif [ "$status" = 124 ] || grep -Eqi 'failed to fetch|unable to connect|connection failed|connection timed out|temporary failure resolving|could not resolve|network is unreachable|connection refused|could not connect|timed out|503|502|504|429|404 Not Found|does not have a Release file|TLS connection was non-properly terminated' "$log"; then
        echo "Source $source unavailable; trying the next source." >&2
    else
        echo "Ubuntu apt failed using $source (exit $status); see the error above." >&2
        exit 1
    fi
done
if [ "$pin_failure" = yes ]; then
    echo 'Pinned Ubuntu package unavailable from the reachable sources; check containers/versions.toml.' >&2
else
    echo 'All Ubuntu sources unreachable (infrastructure); re-run the image build.' >&2
fi
exit 1
