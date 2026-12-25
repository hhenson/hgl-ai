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
reboot=@REBOOT@
reboot_sha=@REBOOT_SHA@
library=/Library
daemons=$library/LaunchDaemons
rules=/private/etc/sudoers.d
own=org.hgl-ai.v3
boot=$daemons/$own.bridge-a.pair.plist
guard=$daemons/$own.deploy-agent.plist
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

no_acl() {
    listing=$(ls -lde "$1") || fail "cannot read $1"
    [ "$(printf '%s\n' "$listing" | wc -l)" -eq 1 ] || fail "$1 has an ACL"
}

protected_dir() {
    above=$1
    while [ -n "$above" ]; do
        [ -d "$above" ] && [ ! -L "$above" ] && [ "$(stat -f %u "$above")" = 0 ] ||
            fail "$above is no directory of root"
        bits=$(stat -f %Lp "$above")
        [ "$((0$bits & 022))" = 0 ] || fail "others can write to $above"
        no_acl "$above"
        above=${above%/*}
    done
}

# A file of root with this mode and no second name. Its directory is checked before.
protected_file() {
    [ -f "$1" ] && [ ! -L "$1" ] && [ "$(stat -f '%u %Lp %l' "$1")" = "0 $2 1" ] ||
        fail "$1 is no file of root alone with mode $2"
    no_acl "$1"
}

# The one directory of the login, in one of root's.
private_stage() {
    [ -d "$1" ] && [ ! -L "$1" ] && [ "$(stat -f '%u %Lp' "$1")" = "$uid 700" ] ||
        fail "$1 is not the private directory of $user"
    no_acl "$1"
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

# Whether this text is there as this file, with this mode. Another file is an error.
kept() {
    if [ ! -e "$2" ] && [ ! -L "$2" ]; then return 1; fi
    protected_file "$2" "$3"
    text "$1" | cmp -s - "$2" || fail "another $2 is there"
}
keep() {
    if kept "$@"; then return 0; fi
    fresh=${2%/*}/.hgl-v3-new
    rm -f "$fresh"
    text "$1" > "$fresh"
    chmod "$3" "$fresh"
    mv "$fresh" "$2"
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
    # Before a right to run it as root is given, and before root runs it here.
    protected_dir "$dir"
    protected_dir "$dir/private"
    protected_dir "$dir/bin"
    protected_file "$dir/bin/$unit" 755
    protected_file "$dir/hgl-ai-deploy" 755
    sum=$(shasum -a 256 < "$dir/hgl-ai-deploy")
    [ "${sum%% *}" = "$helper_sha" ] || fail "$dir has another helper"
    for file in $files; do
        kept "$unit/$file" "$dir/$file" 644 || fail "$dir/$file is gone"
    done
}

# The helper of a planned restart, beside the one of deploy itself. The agent never replaces it.
place_reboot() {
    file=$units/deploy/hgl-ai-reboot
    if [ ! -e "$file" ] && [ ! -L "$file" ]; then
        take "$reboot" "$tmp/reboot" "$reboot_sha"
        chmod 755 "$tmp/reboot"
        sync
        mv "$tmp/reboot" "$file"
        echo "made $file"
    fi
    # Before the right to run it as root is given.
    protected_file "$file" 755
    sum=$(shasum -a 256 < "$file")
    [ "${sum%% *}" = "$reboot_sha" ] || fail "$file is another helper"
}

# What launchd has as job $1: `state` is absent, idle or running, that with its `pid`. The job
# has to be of program $2, of this login, and loaded from one of the further files.
look() {
    label=$own.$1 program=$2 pid=
    shift 2
    if info=$(launchctl print "system/$label" 2>/dev/null); then
        pid=$(printf '%s\n' "$info" | awk -v program="$program" -v user="$user" -v files="$*" '
            $NF == "{" { depth++; next }
            $1 == "}" { depth--; next }
            depth != 1 || $2 != "=" { next }
            seen[$1]++ { next }
            $1 == "path" {
                n = split(files, file, " ")
                for (i = 1; i <= n; i++) if ($3 == file[i]) p = 1
            }
            $1 == "program" && $3 == program { e = 1 }
            $1 == "username" && $3 == user { u = 1 }
            $1 == "pid" && $3 + 0 > 0 { pid = $3 }
            END { if (!(p && e && u)) exit 1; print pid }') ||
            fail "$label is of another definition, program or login"
        if [ -n "$pid" ]; then state=running; else state=idle; fi
        return 0
    else
        status=$?
    fi
    # No answer is an error, and not a no.
    case "$status" in
        3|113|125) state=absent ;;
        *) fail "launchd does not say whether it has $label" ;;
    esac
}
see() {
    case "$1" in
        bridge|deploy) look "$1" "${units%/*}/launch-$1" "$daemons/$own.$1.plist" ;;
        bridge-a|bridge-b)
            look "$1" "$units/bridge/bin/bridge" "$boot" "$units/bridge/${1#bridge-}.plist" ;;
        deploy-agent) look "$1" "$units/deploy/hgl-ai-deploy" "$guard" ;;
        *) exit 1 ;;
    esac
}

# The job of the bootstrap ends its work and goes, before its successor is there at all. So
# the two never run together, also after a restart of the host.
retire() {
    launchctl disable "system/$own.$1"
    as_user /bin/rm -f "$home/queue-$1/ready"
    see "$1"
    if [ "$state" = running ]; then
        echo "waiting for the end of $1. If this is cut off, run it again"
        launchctl kill SIGTERM "system/$own.$1" || :
        while [ "$state" = running ]; do
            sleep 1
            see "$1"
        done
    fi
    if [ "$state" = idle ]; then
        launchctl bootout "system/$own.$1" || :
        see "$1"
    fi
    [ "$state" = absent ] || fail "launchd still has $own.$1"
}

# Load job $1 from $2, or start it once if it is there and idle. It has to keep its process.
begin() {
    launchctl enable "system/$own.$1"
    see "$1"
    # The reply can be lost after launchd has done it.
    case "$state" in
        absent) launchctl bootstrap system "$2" || : ;;
        idle) launchctl kickstart "system/$own.$1" || : ;;
    esac
    same= count=0 tries=0
    while [ "$count" -lt 3 ]; do
        [ "$tries" -lt $((@VERIFY_SECONDS@ + 3)) ] || fail "$own.$1 does not keep running"
        if [ "$tries" -gt 0 ]; then sleep 1; fi
        tries=$((tries + 1))
        see "$1"
        case "$state" in
            absent) fail "launchd did not load $own.$1" ;;
            idle) same= count=0 ;;
            *) if [ "$pid" = "$same" ]; then count=$((count + 1)); else same=$pid count=1; fi ;;
        esac
    done
}

# The bridge's selected slot is the one that this run found, and the other one is not loaded.
alone() {
    [ "$(cat "$units/bridge/private/slot")" = "$slot" ] || fail 'a roll of the bridge is under way'
    see "bridge-$other"
    [ "$state" = absent ] ||
        fail "$own.bridge-$other is still loaded. Run this again once its work has ended"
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
# The guard below watches the lock that the agent's settings name. No stage runs until the
# unit of deploy is there. From then on a stage leaves that lock as it is.
exec 8<"$home"
lockf -t 0 8 || fail 'a stage of this login is under way'
kept guard "$guard" 644 || take "$home/services/deploy.toml" "$tmp/settings" @SETTINGS_SHA@
make_unit bridge @BRIDGE_SHA@ @BRIDGE_RELEASE@ 'profile labels service-user manager_seconds a.plist b.plist'
make_unit deploy @DEPLOY_SHA@ @DEPLOY_RELEASE@ 'profile'
place_reboot
exec 8<&-
keep rules "$rules/hgl-v3-mac-units" 440

# All that can be refused is, before a job is touched. The helper reads its own journal.
for unit in bridge deploy; do
    said=$("$units/$unit/hgl-ai-deploy" status) || fail "the journal of $unit is not whole"
    case "$said" in 'installed '*) ;; *) fail "a roll of $unit is under way" ;; esac
    private_stage "$units/$unit/stage"
done
ending=$units/bridge/private/ending
if [ -e "$ending" ] || [ -L "$ending" ]; then
    # The helper removes a note from before a restart of the host. Another one stays.
    "$units/bridge/hgl-ai-deploy" verify >/dev/null 2>&1 || :
    if [ -e "$ending" ] || [ -L "$ending" ]; then
        fail "an abandon is not finished. Repeat $units/bridge/hgl-ai-deploy abandon first"
    fi
fi
protected_file "$units/bridge/private/slot" 600
slot=$(cat "$units/bridge/private/slot")
case "$slot" in
    a) other=b ;;
    b) other=a ;;
    *) fail 'a roll of the bridge is under way' ;;
esac
# From the first load on it is the helper's, and has the definition of the selected slot.
kept "bridge/$slot.plist" "$boot" 644 || [ "$slot" = a ] || fail "$boot is gone"
for job in bridge deploy "bridge-$slot" deploy-agent; do see "$job"; done
alone

# Nothing rolls meanwhile.
retire deploy
retire bridge
alone
keep "bridge/$slot.plist" "$boot" 644
begin "bridge-$slot" "$boot"
proved bridge
keep guard "$guard" 644
begin deploy-agent "$guard"
proved deploy
echo 'done. The jobs org.hgl-ai.v3.bridge and org.hgl-ai.v3.deploy of the bootstrap stay disabled'
