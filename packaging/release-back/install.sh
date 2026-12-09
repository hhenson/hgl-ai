#!/bin/sh
# Owner-run, from a trusted checkout on the Linux systemd hub.
set -eu
umask 077
base=/etc/hgl-release
here=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
case "${1:-}" in
install)
    systemd-sysusers - <<'USERS'
u hgl-release - "Scheduled release back" - -
u hgl-fleet-mint - "Fleet installation token signer" - -
g hgl-release-conf -
m hgl-release hgl-release-conf
m hgl-fleet-mint hgl-release-conf
USERS
    install -d -m 0755 "$base"
    install -d -m 0750 -o root -g hgl-release "$base/release"
    install -d -m 0750 -o root -g hgl-fleet-mint "$base/fleet"
    install -m 0644 "$here"/*.service "$here"/*.socket /etc/systemd/system/
    systemctl daemon-reload
    ;;
configure)
    test "$#" = 5 || { echo 'configure WATCH.toml APPS.toml LANDER.cred FORGE.token' >&2; exit 2; }
    /usr/local/bin/hgl-ai config check "$2"
    install -o root -g hgl-release-conf -m 0640 -- "$2" "$base/watch.toml"
    install -o root -g hgl-release-conf -m 0640 -- "$3" "$base/apps.toml"
    install -o hgl-release -g hgl-release -m 0600 -- "$4" "$base/release/lander.cred"
    install -o hgl-release -g hgl-release -m 0600 -- "$5" "$base/release/forge.token"
    ;;
verify)
    systemd-analyze verify /etc/systemd/system/hgl-release.service \
        /etc/systemd/system/hgl-fleet-mint.socket /etc/systemd/system/hgl-fleet-mint@.service
    for file in "$base/release/app.pem" "$base/release/lander.cred" "$base/release/forge.token"; do
        runuser -u hgl-release -- test -r "$file"
        if runuser -u hgl-fleet-mint -- test -r "$file"; then
            echo 'fleet signer can read a release credential' >&2; exit 1
        fi
    done
    runuser -u hgl-fleet-mint -- test -r "$base/fleet/app.pem"
    if runuser -u hgl-release -- test -r "$base/fleet/app.pem"; then
        echo 'release user can read the fleet key' >&2; exit 1
    fi
    runuser -u hgl-release -- /usr/local/bin/hgl-ai --config "$base/watch.toml" \
        gh release-back-watch --apps "$base/apps.toml" --verify-credentials
    ;;
move-key)
    case "${2:-}" in
        release) group=hgl-release ;;
        fleet) group=hgl-fleet-mint ;;
        *) echo 'choose release or fleet' >&2; exit 2 ;;
    esac
    src=${3:?provide the source PEM path}
    dst=$base/$2/app.pem
    test -f "$src" && test ! -L "$src" || exit 1
    test ! -e "$dst" || { echo 'key already installed' >&2; exit 1; }
    # The private directory stays root-owned. Publish only a completely copied key.
    stage=$(mktemp "$base/$2/.app.XXXXXX")
    trap 'rm -f -- "$stage"' EXIT
    install -o root -g "$group" -m 0440 -- "$src" "$stage"
    ln -T -- "$stage" "$dst"
    rm -- "$src"
    ;;
*) echo 'usage: install.sh install | configure WATCH APPS LANDER FORGE | move-key release|fleet SOURCE.pem | verify' >&2; exit 2 ;;
esac
