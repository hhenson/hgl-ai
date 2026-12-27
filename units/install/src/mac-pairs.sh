#!/bin/sh
# Printed by `install mac-pairs`, for a review. It moves deploy's agent of this Mac and the
# services below from the jobs of the bootstrap to the ones that deploy rolls.
#
#   sh SCRIPT check    look, as root or as either login, and change nothing
#   sh SCRIPT          root's one step. If it was cut off, again
#   sh SCRIPT back     the way back, as root: the jobs of the bootstrap run what is staged
set -efu
umask 077
export PATH=/usr/bin:/bin:/usr/sbin:/sbin LC_ALL=C
cd /
mode=${1:-go}
services='@SERVICES@'
user=@USER@
uid=@UID@
home=@HOME@
build=@BUILD_USER@
build_uid=@BUILD_UID@
build_home=@BUILD_HOME@
units=@UNITS@
helper=@HELPER@
helper_sha=@HELPER_SHA@
reboot=@REBOOT@
reboot_sha=@REBOOT_SHA@
library=/Library
daemons=$library/LaunchDaemons
rules=/private/etc/sudoers.d
own=org.hgl-ai.v3
guard=$daemons/$own.deploy-agent.plist
tmp=

# Each text that root keeps, by its name.
text() {
    case "$1" in
@TEXTS@
    *) exit 1 ;;
    esac
}

# The staged program of each unit.
staged() {
    case "$1" in
@STAGED@
    *) exit 1 ;;
    esac
}

fail() {
    echo "STOPPED: $1" >&2
    exit 1
}

# The login that runs unit or job $1.
who() {
    case "$1" in
        builder*|tester*) role=$build role_uid=$build_uid role_home=$build_home ;;
        *) role=$user role_uid=$uid role_home=$home ;;
    esac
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

# As the login of the last `who`.
as_role() {
    sudo -n -H -u "#$role_uid" /usr/bin/env -i PATH="$PATH" LC_ALL=C HOME="$role_home" "$@"
}

# Read as the login, so its links lead root nowhere. Only the reviewed bytes stay.
take() {
    as_role /bin/cat "$1" > "$2"
    sum=$(shasum -a 256 < "$2")
    [ "${sum%% *}" = "$3" ] || fail "$1 is not the reviewed file"
}

# The same as a look alone. Without root each login can read its own files.
reviewed() {
    if [ "$me" = 0 ]; then
        sum=$(as_role /bin/cat "$1" | shasum -a 256)
    elif [ "$me" = "$role_uid" ]; then
        sum=$(shasum -a 256 < "$1")
    else
        echo "not checked, as only $role and root can: $1"
        return 0
    fi
    [ "${sum%% *}" = "$2" ] || fail "$1 is not the reviewed file"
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
    unit=$1 files=profile
    staged "$unit"
    [ "$unit" = deploy ] ||
        files='profile labels service-user manager_seconds a.plist b.plist'
    dir=$units/$unit
    if [ ! -e "$dir" ] && [ ! -L "$dir" ]; then
        new=$units/.new-$unit
        rm -rf "$new"
        mkdir "$new" "$new/bin" "$new/stage" "$new/private" "$new/private/a" "$new/private/a/new"
        chmod 755 "$new" "$new/bin"
        who deploy
        take "$helper" "$new/hgl-ai-deploy" "$helper_sha"
        who "$unit"
        take "$role_home/services/bin/$unit" "$new/bin/$unit" "$sha"
        cp "$new/bin/$unit" "$new/private/a/new/$unit"
        chmod 755 "$new/hgl-ai-deploy" "$new/bin/$unit" "$new/private/a/new/$unit"
        for file in $files; do
            text "$unit/$file" > "$new/$file"
            chmod 644 "$new/$file"
        done
        text "$unit/digests" > "$new/private/a/new/digests"
        echo "bootstrap $release over none" > "$new/private/a/journal"
        echo complete > "$new/private/a/phase"
        if [ "$unit" != deploy ]; then echo a > "$new/private/slot"; fi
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
        who deploy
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
# has to be of program $2, of its login, and loaded from one of the further files.
look() {
    label=$own.$1 program=$2 pid=
    shift 2
    if info=$(launchctl print "system/$label" 2>/dev/null); then
        pid=$(printf '%s\n' "$info" | awk -v program="$program" -v user="$role" -v files="$*" '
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
    who "$1"
    case "$1" in
        deploy-agent) look "$1" "$units/deploy/hgl-ai-deploy" "$guard" ;;
        *-a|*-b)
            of=${1%-?}
            look "$1" "$units/$of/bin/$of" "$daemons/$own.$of-a.pair.plist" \
                "$units/$of/${1##*-}.plist" ;;
        *) look "$1" "${units%/*}/launch-$1" "$daemons/$own.$1.plist" ;;
    esac
}

# The job of the bootstrap ends its work and goes, before its successor is there at all. So
# the two never run together, also after a restart of the host.
retire() {
    launchctl disable "system/$own.$1"
    who "$1"
    as_role /bin/rm -f "$role_home/queue-$1/ready"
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

# A job that launchd would start again after a failure: it is told to unload it. Then it ends
# its work, however long that takes, and goes.
unload() {
    see "$1"
    [ "$state" != absent ] || return 0
    echo "waiting for the end of $1. If this is cut off, run it again"
    launchctl bootout "system/$own.$1" || :
    see "$1"
    while [ "$state" != absent ]; do
        sleep 1
        see "$1"
    done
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

# The selected slot of service $1, the other one, and the file from which a restart of the
# host starts the selected one.
slots() {
    protected_file "$units/$1/private/slot" 600
    slot=$(cat "$units/$1/private/slot")
    case "$slot" in
        a) other=b ;;
        b) other=a ;;
        *) fail "a roll of $1 is under way" ;;
    esac
    boot=$daemons/$own.$1-a.pair.plist
}

# The selected slot of $1 is the one that `slots` found, and the other one is not loaded.
alone() {
    [ "$(cat "$units/$1/private/slot")" = "$slot" ] || fail "a roll of $1 is under way"
    see "$1-$other"
    [ "$state" = absent ] ||
        fail "$own.$1-$other is still loaded. Run this again once its work has ended"
}

# No roll of $1 is half done. The helper reads its own journal.
whole() {
    said=$("$units/$1/hgl-ai-deploy" status) || fail "the journal of $1 is not whole"
    case "$said" in 'installed '*) ;; *) fail "a roll of $1 is under way" ;; esac
    ending=$units/$1/private/ending
    if [ -e "$ending" ] || [ -L "$ending" ]; then
        # The helper removes a note from before a restart of the host. Another one stays.
        "$units/$1/hgl-ai-deploy" verify >/dev/null 2>&1 || :
        if [ -e "$ending" ] || [ -L "$ending" ]; then
            fail "an abandon is not finished. Repeat $units/$1/hgl-ai-deploy abandon first"
        fi
    fi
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

# A login of the services: the UID is still its own, and it is no admin.
ordinary() {
    who "$1"
    [ "$(id -u "$role")" = "$role_uid" ] || fail "$role is not UID $role_uid"
    groups=$(id -Gn "$role")
    case " $groups " in
        '  '|*' admin '*|*' wheel '*) fail "$role is an admin, or its groups are unknown" ;;
    esac
}

# All that can be seen before a change. What is there already is checked where it is used.
before() {
    for unit in $services deploy; do ordinary "$unit"; done
    protected_dir "${units%/*}"
    protected_dir "$daemons"
    protected_dir "$rules"
    if [ -e "$units" ] || [ -L "$units" ]; then protected_dir "$units"; fi
    for unit in $services deploy; do
        for job in "$unit" "$unit-a" "$unit-b"; do
            case "$job" in deploy-a) job=deploy-agent ;; deploy-b) continue ;; esac
            see "$job"
            echo "$own.$job is $state"
        done
        [ "$mode" != back ] || continue
        if [ ! -e "$units/$unit" ] && [ ! -L "$units/$unit" ]; then
            who deploy
            reviewed "$helper" "$helper_sha"
            who "$unit"
            staged "$unit"
            reviewed "$role_home/services/bin/$unit" "$sha"
        fi
    done
    [ "$mode" != back ] || return 0
    who deploy
    if [ ! -e "$units/deploy/hgl-ai-reboot" ]; then reviewed "$reboot" "$reboot_sha"; fi
    if [ ! -e "$guard" ] && [ ! -L "$guard" ]; then
        reviewed "$home/services/deploy.toml" @SETTINGS_SHA@
    fi
}

# Only what this script or the helper wrote goes.
drop() {
    if [ -e "$1" ] || [ -L "$1" ]; then
        protected_file "$1" "$2"
        rm -f "$1"
    fi
}

back() {
    if [ ! -e "$units" ]; then
        echo 'DONE: nothing is there to take back'
        return 0
    fi
    for unit in $services deploy; do
        protected_file "$daemons/$own.$unit.plist" 600
        if [ -e "$units/$unit" ]; then
            protected_dir "$units/$unit/private"
            whole "$unit"
        fi
    done
    # Nothing rolls from here on.
    launchctl disable "system/$own.deploy-agent"
    unload deploy-agent
    drop "$guard" 644
    drop "$rules/hgl-v3-mac-units" 440
    for unit in $services; do
        if [ -e "$units/$unit" ]; then
            whole "$unit"
            drop "$daemons/$own.$unit-a.pair.plist" 644
            unload "$unit-a"
            unload "$unit-b"
        fi
        who "$unit"
        as_role /bin/sh -c 'umask 077; : > "$1"' sh "$role_home/queue-$unit/ready"
        begin "$unit" "$daemons/$own.$unit.plist"
        echo "$unit runs what is staged, from the job of the bootstrap"
    done
    launchctl enable "system/$own.deploy"
    see deploy
    if [ "$state" = absent ]; then
        launchctl bootstrap system "$daemons/$own.deploy.plist" || :
    fi
    n=1
    while [ -e "$units.back-$n" ] || [ -L "$units.back-$n" ]; do n=$((n + 1)); done
    mv "$units" "$units.back-$n"
    echo "DONE: deploy rolls nothing here. Its journals and programs are in $units.back-$n"
}

me=$(id -u)
case "$#:$mode" in
    0:go|1:back) [ "$me" = 0 ] || fail 'root runs this' ;;
    1:check) ;;
    *) fail 'the one argument is check or back' ;;
esac
before
if [ "$mode" = check ]; then
    echo 'DONE: nothing speaks against it. Nothing was changed'
    exit 0
fi
# The lock of the bootstrap.
exec 9<"$daemons"
lockf -t 0 9 || fail 'another installation is under way'
trap 'rm -rf "$tmp"' EXIT
trap 'exit 130' INT TERM HUP
if [ "$mode" = back ]; then
    back
    exit 0
fi
if [ ! -e "$units" ]; then mkdir -m 755 "$units"; fi
protected_dir "$units"
tmp=$(mktemp -d "$units/.tmp.XXXXXXXX")

text rules > "$tmp/rules"
visudo -cf "$tmp/rules" >/dev/null || fail 'sudo does not take the rules'
# The guard below watches the lock that the agent's settings name. No stage runs until the
# unit of deploy is there. From then on a stage leaves that lock as it is.
exec 8<"$home"
lockf -t 0 8 || fail 'a stage of this login is under way'
if [ -n "$build" ]; then
    exec 7<"$build_home"
    lockf -t 0 7 || fail "a stage of $build is under way"
fi
who deploy
kept guard "$guard" 644 || take "$home/services/deploy.toml" "$tmp/settings" @SETTINGS_SHA@
for one in $services deploy; do make_unit "$one"; done
place_reboot
exec 8<&- 7<&-
keep rules "$rules/hgl-v3-mac-units" 440

# All that can be refused is, before a job is touched.
for unit in $services deploy; do
    whole "$unit"
    private_stage "$units/$unit/stage"
    see "$unit"
done
see deploy-agent
for unit in $services; do
    slots "$unit"
    # From the first load on it is the helper's, and has the definition of the selected slot.
    kept "$unit/$slot.plist" "$boot" 644 || [ "$slot" = a ] || fail "$boot is gone"
    see "$unit-$slot"
    alone "$unit"
done

# Nothing rolls meanwhile.
retire deploy
for unit in $services; do
    slots "$unit"
    alone "$unit"
    retire "$unit"
    alone "$unit"
    keep "$unit/$slot.plist" "$boot" 644
    begin "$unit-$slot" "$boot"
    proved "$unit"
done
keep guard "$guard" 644
begin deploy-agent "$guard"
proved deploy
echo "DONE: deploy rolls $services and itself. The jobs of the bootstrap stay disabled"
