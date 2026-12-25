#!/bin/sh
# Printed by `install mac-pairs`, for a review. Root runs it once, without arguments, and
# again if it was cut off. It moves the bridge and deploy's agent of this Mac from the jobs
# of the bootstrap to the ones that deploy rolls.
set -efu
umask 077
export PATH=/usr/bin:/bin:/usr/sbin:/sbin LC_ALL=C
cd /
user=@USER@
uid=@UID@
home=@HOME@
units=@UNITS@
helper=@HELPER@
helper_sha=@HELPER_SHA@
library=/Library
daemons=$library/LaunchDaemons
rules=/private/etc/sudoers.d
own=org.hgl-ai.v3
boot=$daemons/$own.bridge-a.pair.plist
tmp=

# Each text that root keeps, by its name.
text() {
    case "$1" in
@TEXTS@
    *) exit 1 ;;
    esac
}

fail() {
    echo "failed: $1" >&2
    exit 1
}

protected_dir() {
    above=$1
    while [ -n "$above" ]; do
        [ -d "$above" ] && [ ! -L "$above" ] && [ "$(stat -f %u "$above")" = 0 ] ||
            fail "$above is no directory of root"
        bits=$(stat -f %Lp "$above")
        [ "$((0$bits & 022))" = 0 ] || fail "others can write to $above"
        listing=$(ls -lde "$above")
        [ "$(printf '%s\n' "$listing" | wc -l)" -eq 1 ] || fail "$above has an ACL"
        above=${above%/*}
    done
}

as_user() {
    sudo -n -H -u "#$uid" /usr/bin/env -i PATH="$PATH" LC_ALL=C HOME="$home" "$@"
}

# Read as the login, so its links lead root nowhere. Only the reviewed bytes stay.
take() {
    as_user /bin/cat "$1" > "$2"
    sum=$(shasum -a 256 < "$2")
    [ "${sum%% *}" = "$3" ] || fail "$1 is not the reviewed file"
}

# Make this file of root from the standard input. One that is there must be the same.
keep() {
    cat > "$tmp/text"
    if [ -e "$1" ] || [ -L "$1" ]; then
        [ -f "$1" ] && [ ! -L "$1" ] && cmp -s "$tmp/text" "$1" &&
            [ "$(stat -f '%u %Lp %l' "$1")" = "0 $2 1" ] || fail "another $1 is there"
    else
        new=${1%/*}/.hgl-v3-new
        rm -f "$new"
        cp "$tmp/text" "$new"
        chmod "$2" "$new"
        mv "$new" "$1"
    fi
}

# The directory of a unit appears whole. Later its program and journal are the helper's.
make_unit() {
    unit=$1 sha=$2 release=$3 files=$4
    dir=$units/$unit
    if [ ! -e "$dir" ] && [ ! -L "$dir" ]; then
        new=$units/.new-$unit
        rm -rf "$new"
        mkdir "$new" "$new/bin" "$new/stage" "$new/private" "$new/private/a" "$new/private/a/new"
        chmod 755 "$new" "$new/bin"
        take "$helper" "$new/hgl-ai-deploy" "$helper_sha"
        take "$home/services/bin/$unit" "$new/bin/$unit" "$sha"
        cp "$new/bin/$unit" "$new/private/a/new/$unit"
        chmod 755 "$new/hgl-ai-deploy" "$new/bin/$unit" "$new/private/a/new/$unit"
        for file in $files; do
            text "$unit/$file" > "$new/$file"
            chmod 644 "$new/$file"
        done
        text "$unit/digests" > "$new/private/a/new/digests"
        echo "bootstrap $release over none" > "$new/private/a/journal"
        echo complete > "$new/private/a/phase"
        if [ "$unit" = bridge ]; then echo a > "$new/private/slot"; fi
        ln -s a "$new/private/live"
        chown "$uid" "$new/stage"
        sync
        mv "$new" "$dir"
        echo "made $dir"
    fi
    protected_dir "$dir"
    sum=$(shasum -a 256 < "$dir/hgl-ai-deploy")
    [ "${sum%% *}" = "$helper_sha" ] || fail "$dir has another helper"
    for file in $files; do text "$unit/$file" | keep "$dir/$file" 644; done
}

# Whether launchd has this job. No answer is an error, and not a no.
loaded() {
    if info=$(launchctl print "system/$1" 2>/dev/null); then return 0; else status=$?; fi
    case "$status" in
        3|113|125) return 1 ;;
        *) fail "launchd does not say whether it has $1" ;;
    esac
}
running() {
    loaded "$1" || return 1
    printf '%s\n' "$info" | awk '$1 == "pid" && $3 + 0 > 0 { found = 1 } END { exit !found }'
}

# The job of the bootstrap ends its work and goes, before its successor is there at all. So
# the two never run together, also after a restart of the host.
retire() {
    job=$own.$1
    launchctl disable "system/$job"
    as_user /bin/rm -f "$home/queue-$1/ready"
    if running "$job"; then
        echo "waiting for the end of $1. If this is cut off, run it again"
        launchctl kill SIGTERM "system/$job" || :
        while running "$job"; do sleep 1; done
    fi
    if loaded "$job"; then launchctl bootout "system/$job" || :; fi
    if loaded "$job"; then fail "launchd still has $job"; fi
}

begin() {
    if loaded "$1"; then return 0; fi
    launchctl enable "system/$1"
    # The reply can be lost after launchd has loaded the job.
    launchctl bootstrap system "$2" || :
    loaded "$1" || fail "launchd did not load $1"
}

proved() {
    tries=0
    until "$units/$1/hgl-ai-deploy" verify > "$tmp/said" 2>&1; do
        tries=$((tries + 1))
        if [ "$tries" -ge @VERIFY_SECONDS@ ]; then
            cat "$tmp/said" >&2
            fail "$1 is not ready to roll"
        fi
        sleep 1
    done
    echo "$1 is ready to roll"
}

[ "$#" = 0 ] && [ "$(id -u)" = 0 ] || fail 'root runs this, without arguments'
[ "$(id -u "$user")" = "$uid" ] || fail "$user is not UID $uid"
groups=$(id -Gn "$user")
case " $groups " in
    '  '|*' admin '*|*' wheel '*) fail "$user is an admin, or its groups are unknown" ;;
esac
protected_dir "${units%/*}"
protected_dir "$daemons"
protected_dir "$rules"
# The lock of the bootstrap.
exec 9<"$daemons"
lockf -t 0 9 || fail 'another installation is under way'
if [ ! -e "$units" ]; then mkdir -m 755 "$units"; fi
protected_dir "$units"
trap 'rm -rf "$tmp"' EXIT
trap 'exit 130' INT TERM HUP
tmp=$(mktemp -d "$units/.tmp.XXXXXXXX")

text rules > "$tmp/rules"
visudo -cf "$tmp/rules" >/dev/null || fail 'sudo does not take the rules'
make_unit bridge @BRIDGE_SHA@ @BRIDGE_RELEASE@ 'profile labels service-user manager_seconds a.plist b.plist'
make_unit deploy @DEPLOY_SHA@ @DEPLOY_RELEASE@ 'profile'
text rules | keep "$rules/hgl-v3-mac-units" 440

# Nothing rolls meanwhile.
retire deploy
retire bridge
slot=$(cat "$units/bridge/private/slot")
case "$slot" in a|b) ;; *) fail 'a roll of the bridge is under way' ;; esac
# From here on it is the helper's, and has the definition of the selected slot.
if [ ! -e "$boot" ]; then
    [ "$slot" = a ] || fail "$boot is gone"
    text bridge/a.plist | keep "$boot" 644
fi
begin "$own.bridge-$slot" "$boot"
proved bridge
text guard | keep "$daemons/$own.deploy-agent.plist" 644
begin "$own.deploy-agent" "$daemons/$own.deploy-agent.plist"
proved deploy
echo 'done. The jobs org.hgl-ai.v3.bridge and org.hgl-ai.v3.deploy of the bootstrap stay disabled'
