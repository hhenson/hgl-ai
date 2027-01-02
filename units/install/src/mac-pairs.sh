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
readonly fresh_install=@FRESH@
services='@SERVICES@'
commands='@COMMANDS@'
all="$services $commands deploy"
user=@USER@
uid=@UID@
home=@HOME@
build=@BUILD_USER@
build_uid=@BUILD_UID@
build_home=@BUILD_HOME@
units=@UNITS@
shares=${units%/*}/cap-shares
helper=@HELPER@
helper_sha=@HELPER_SHA@
reboot=@REBOOT@
reboot_sha=@REBOOT_SHA@
library=/Library
daemons=$library/LaunchDaemons
rules=/private/etc/sudoers.d
own=org.hgl-ai.v3
guard=$daemons/$own.deploy-agent.plist
granted=$rules/hgl-v3-mac-units
marker=@MARKER@
tmp=

# Each text that root keeps, by its name.
text() {
    case "$1" in
@TEXTS@
    *) exit 1 ;;
    esac
}

# Of each unit the staged program, and the files of its login's home that hold it.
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

# Whether unit $1 is a service with two slots.
paired() {
    case " $services " in *" $1 "*) return 0 ;; *) return 1 ;; esac
}
is_command() {
    case " $commands " in *" $1 "*) return 0 ;; *) return 1 ;; esac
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

there() { [ -e "$1" ] || [ -L "$1" ]; }

# Whether this text is there as this file, with this mode. Another file is an error.
kept() {
    if ! there "$2"; then return 1; fi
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

# The texts of unit $1 that stay as they were made.
texts_of() {
    files=profile
    if paired "$1"; then files='profile labels service-user manager_seconds a.plist b.plist'; fi
}

# The directory of unit $1 is root's alone and of this plan. Each login can see that.
known_unit() {
    dir=$units/$1
    texts_of "$1"
    protected_dir "$dir"
    protected_dir "$dir/private"
    protected_dir "$dir/bin"
    protected_file "$dir/bin/$1" 755
    protected_file "$dir/hgl-ai-deploy" 755
    sum=$(shasum -a 256 < "$dir/hgl-ai-deploy")
    [ "${sum%% *}" = "$helper_sha" ] || fail "$dir has another helper"
    for file in $files; do
        kept "$1/$file" "$dir/$file" 644 || fail "$dir/$file is gone"
    done
}

known_reboot() {
    protected_file "$units/deploy/hgl-ai-reboot" 755
    sum=$(shasum -a 256 < "$units/deploy/hgl-ai-reboot")
    [ "${sum%% *}" = "$reboot_sha" ] || fail "$units/deploy/hgl-ai-reboot is another helper"
}

shares_expect() {
    seat_gid=$(id -g "$user")
    case "$seat_gid" in ''|0*|*[!0-9]*) fail "cannot tell the group of $user" ;; esac
    if [ -n "$build" ]; then
        build_gid=$(id -g "$build")
        case "$build_gid" in ''|0*|*[!0-9]*) fail "cannot tell the group of $build" ;; esac
    else
        build_gid=$seat_gid
    fi
    if [ "$seat_gid" = "$build_gid" ]; then
        shares_gid=$seat_gid shares_mode=1770
    else
        shares_gid=0 shares_mode=1777
    fi
}

known_shares() {
    shares_expect
    [ -d "$shares" ] && [ ! -L "$shares" ] ||
        fail "$shares is no cap shares directory"
    actual=$(stat -f '%u %g %Lp' "$shares")
    if [ -z "$build" ]; then
        case "$actual" in
            "0 $seat_gid 1770"|"0 0 1777") ;;
            *) fail "$shares is no cap shares directory of root with group $seat_gid mode 1770 or group 0 mode 1777" ;;
        esac
    else
        [ "$actual" = "0 $shares_gid $shares_mode" ] ||
            fail "$shares is no cap shares directory of root with group $shares_gid and mode $shares_mode"
    fi
    no_acl "$shares"
}

# The agent's report on the hub outlives `back`, and the agent halts a roll from any other
# release than its report has. So a unit that was rolled comes back as what it was last, by the
# name of its release and by its bytes.
reported() {
    n=1 last=
    while there "$units.back-$n"; do
        if there "$units.back-$n/$1"; then old=$units.back-$n/$1 last=$old/private/live/journal; fi
        n=$((n + 1))
    done
    [ -n "$last" ] || return 0
    if [ "$me" != 0 ]; then
        echo "not checked, as only root can: $last"
        return 0
    fi
    protected_file "$last" 600
    was=$(tail -n 1 "$last" | awk 'NF == 4 && $3 == "over" { print $2 }')
    [ "$was" = "$release" ] ||
        fail "$1 was at ${was:-an unknown release} before the way back, and the agent's report still has that. Stage it, and print this script again for it"
    protected_file "$old/bin/$1" 755
    sum=$(shasum -a 256 < "$old/bin/$1")
    [ "${sum%% *}" = "$sha" ] ||
        fail "the staged $1 is not the program of $release in $old. Stage that, and print this script again"
}

# The directory of a unit appears whole. Later its program and journal are the helper's.
make_unit() {
    unit=$1
    staged "$unit"
    texts_of "$unit"
    dir=$units/$unit
    if ! there "$dir"; then
        reported "$unit"
        new=$units/.new-$unit
        rm -rf "$new"
        mkdir "$new" "$new/bin" "$new/stage" "$new/private" "$new/private/a" "$new/private/a/new"
        chmod 755 "$new" "$new/bin"
        who deploy
        take "$helper" "$new/hgl-ai-deploy" "$helper_sha"
        who "$unit"
        take "$role_home/${held%% *}" "$new/bin/$unit" "$sha"
        cp "$new/bin/$unit" "$new/private/a/new/$unit"
        chmod 755 "$new/hgl-ai-deploy" "$new/bin/$unit" "$new/private/a/new/$unit"
        for file in $files; do
            text "$unit/$file" > "$new/$file"
            chmod 644 "$new/$file"
        done
        text "$unit/digests" > "$new/private/a/new/digests"
        echo "bootstrap $release over none" > "$new/private/a/journal"
        echo complete > "$new/private/a/phase"
        if paired "$unit"; then echo a > "$new/private/slot"; fi
        ln -s a "$new/private/live"
        chown "$uid" "$new/stage"
        sync
        mv "$new" "$dir"
        echo "made $dir"
    fi
    # Before a right to run it as root is given, and before root runs it here.
    known_unit "$unit"
}

# The helper of a planned restart, beside the one of deploy itself. The agent never replaces it.
place_reboot() {
    file=$units/deploy/hgl-ai-reboot
    if ! there "$file"; then
        who deploy
        take "$reboot" "$tmp/reboot" "$reboot_sha"
        chmod 755 "$tmp/reboot"
        sync
        mv "$tmp/reboot" "$file"
        echo "made $file"
    fi
    # Before the right to run it as root is given.
    known_reboot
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
    if launchctl bootout "system/$own.$1"; then told=0; else told=$?; fi
    see "$1"
    # The reply can be lost, and the job gone. 36 and 37: launchd is ending it already.
    case "$state:$told" in
        absent:*|*:0|*:36|*:37) ;;
        *) fail "launchd did not take the request to unload $own.$1 (status $told). Run this again" ;;
    esac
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
    stable_pid "$own.$1" loaded_pid "$1"
}

loaded_pid() {
    see "$1"
    [ "$state" != absent ] || fail "launchd did not load $own.$1"
}

# Each probe verifies the job's identity and sets pid, empty while waiting.
stable_pid() {
    waiting_for=$1
    shift
    same= count=0 tries=0
    while [ "$count" -lt 3 ]; do
        [ "$tries" -lt $((@VERIFY_SECONDS@ + 3)) ] || fail "$waiting_for does not keep running"
        if [ "$tries" -gt 0 ]; then sleep 1; fi
        tries=$((tries + 1))
        "$@"
        if [ -z "$pid" ]; then same= count=0
        elif [ "$pid" = "$same" ]; then count=$((count + 1))
        else same=$pid count=1; fi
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
    # A note from before a restart of the host says nothing. The helper removes it.
    ending=$units/$1/private/ending
    if there "$ending"; then
        booted=$(sysctl -n kern.bootsessionuuid) && [ -n "$booted" ] || fail 'cannot tell the boot'
        noted=$(cat "$ending") || fail "cannot read $ending"
        [ "${noted%% *}" != "$booted" ] ||
            fail "an abandon is not finished. Repeat $units/$1/hgl-ai-deploy abandon first"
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

# What an earlier run made is of this plan: no other unit, right or definition. A step that is
# missing was cut off, and is no error.
known() {
    if there "$units"; then
        protected_dir "$units"
        for name in $(ls -A "$units"); do
            case " $all " in *" $name "*) continue ;; esac
            case "$name" in
                .new-*|.tmp.*) ;;
                *) fail "$units has $name, which this script does not know. Take the one that names every unit there" ;;
            esac
        done
    fi
    kept guard "$guard" 644 || :
    if [ "$me" = 0 ]; then
        kept rules "$granted" 440 || :
    elif there "$granted"; then
        protected_file "$granted" 440
        echo "not checked, as only root can: $granted"
    fi
    for unit in $all; do
        if there "$units/$unit"; then
            known_unit "$unit"
            private_stage "$units/$unit/stage"
        fi
    done
    if there "$units/deploy/hgl-ai-reboot"; then known_reboot; fi
    if there "$shares"; then known_shares; fi
}

# No roll of $1 is half done, and a service has the definition of its selected slot at boot, or
# none if a step here was cut off.
rests() {
    whole "$1"
    if [ "$fresh_install" = yes ]; then
        staged "$1"
        [ "$said" = "installed $release
previous none" ] || fail "$1 has moved on from the initial release"
        sum=$(shasum -a 256 < "$units/$1/bin/$1")
        [ "${sum%% *}" = "$sha" ] || fail "$1 has another binary"
    fi
    if paired "$1"; then
        slots "$1"
        [ "$fresh_install" = no ] || [ "$slot" = a ] || fail "$1 has changed slots"
        kept "$1/$slot.plist" "$boot" 644 || :
    fi
}

# The service can go on from the slot that its helper selected.
ready() {
    rests "$1"
    there "$boot" || [ "$slot" = a ] || fail "$boot is gone"
    see "$1-$slot"
    alone "$1"
}

# Of unit $1 nothing else is there while its directory is not: that comes first, and goes last.
# Without it nobody could tell which slot runs, and the job of the bootstrap would run beside it.
homeless() {
    if there "$units/$1" || is_command "$1"; then return 0; fi
    case "$1" in
        deploy) jobs=deploy-agent boot=$guard ;;
        *) jobs="$1-a $1-b" boot=$daemons/$own.$1-a.pair.plist ;;
    esac
    if there "$boot"; then fail "$units/$1 is gone, but $boot is there. Put the directory back first"; fi
    for job in $jobs; do
        see "$job"
        [ "$state" = absent ] ||
            fail "$units/$1 is gone, but launchd has $own.$job. Put the directory back first"
    done
}

# The agent rolls itself, by its note in the seat home.
itself() {
    if [ "$me" != 0 ] && [ "$me" != "$uid" ]; then
        echo "not checked, as only $user and root can: $marker"
    elif there "$marker"; then
        fail "a roll of deploy is under way, which only its agent can end: $marker is there"
    fi
}

# All that can be seen before a change, for a look and for each run. It changes nothing.
before() {
    for unit in $all; do ordinary "$unit"; done
    protected_dir "${units%/*}"
    protected_dir "$daemons"
    protected_dir "$rules"
    known
    for unit in $all; do
        for job in "$unit" "$unit-a" "$unit-b"; do
            ! is_command "$unit" || break
            case "$job" in deploy-a) job=deploy-agent ;; deploy-b) continue ;; esac
            see "$job"
            echo "$own.$job is $state"
        done
        homeless "$unit"
        [ "$mode" != back ] || continue
        if ! there "$units/$unit"; then
            staged "$unit"
            reported "$unit"
            who deploy
            reviewed "$helper" "$helper_sha"
            who "$unit"
            reviewed "$role_home/${held%% *}" "$sha"
        elif [ "$me" != 0 ]; then
            echo "not checked, as only root can: the journal and the slot of $unit"
        elif paired "$unit"; then
            ready "$unit"
        else
            rests "$unit"
        fi
    done
    [ "$mode" != back ] || return 0
    itself
    who deploy
    if ! there "$units/deploy/hgl-ai-reboot"; then reviewed "$reboot" "$reboot_sha"; fi
    if ! there "$guard"; then reviewed "$home/services/deploy.toml" @SETTINGS_SHA@; fi
}

# The guard watches the lock that the agent's settings name, and the jobs of the bootstrap run
# what is staged. So no stage runs meanwhile.
hold_stages() {
    exec 8<"$home"
    lockf -t 0 8 || fail 'a stage of this login is under way'
    if [ -n "$build" ]; then
        exec 7<"$build_home"
        lockf -t 0 7 || fail "a stage of $build is under way"
    fi
}

# Only what this script or the helper wrote goes.
drop() {
    if there "$1"; then
        protected_file "$1" "$2"
        rm -f "$1"
    fi
}

# Nothing rolls, by the journals and by the note of the agent's roll of itself.
quiet() {
    for unit in $all; do
        if there "$units/$unit"; then rests "$unit"; fi
    done
    itself
}

# No file of the login starts a command from its place: that goes. The login alone changes its
# files, and `hold_stages` keeps it from that meanwhile.
unlaunched() {
    for unit in $commands; do
        there "$units/$unit" || continue
        staged "$unit"
        who "$unit"
        for file in $held; do
            # The login's own process says either word. A status can also be sudo's.
            found=$(as_role /bin/sh -c 'if /usr/bin/grep -qF -- "$1" "$2"; then echo starts
                elif [ "$?" = 1 ]; then echo none; fi' look "$units/$unit/bin/$unit" "$role_home/$file") || found=
            case "$found" in
                starts) fail "$role_home/$file starts $unit from its place. First, as $role: install pair $unit --back" ;;
                none) ;;
                *) fail "cannot read $role_home/$file" ;;
            esac
        done
    done
}

back() {
    if ! there "$units"; then
        echo 'DONE: nothing is there to take back'
        return 0
    fi
    if [ "$fresh_install" = no ]; then
        for unit in $services deploy; do protected_file "$daemons/$own.$unit.plist" 600; done
    fi
    unlaunched
    see deploy-agent
    if ! (quiet); then
        # An earlier run can have ended the agent in the middle of a roll.
        [ "$state" = running ] || echo "Only the agent can end that roll. Start it: launchctl enable system/$own.deploy-agent && launchctl bootstrap system $guard" >&2
        exit 1
    fi
    # Nothing rolls from here on. A roll can have begun since the look.
    launchctl disable "system/$own.deploy-agent"
    unload deploy-agent
    if ! (quiet); then
        if there "$guard"; then begin deploy-agent "$guard"; fi
        fail 'a roll began meanwhile. The agent runs again to end it. Then run this again'
    fi
    drop "$guard" 644
    drop "$granted" 440
    for unit in $services; do
        if there "$units/$unit"; then
            # The file for the next boot goes last: a restart of the host before that starts
            # the pair again, and not nothing.
            unload "$unit-a"
            unload "$unit-b"
            drop "$daemons/$own.$unit-a.pair.plist" 644
        fi
        [ "$fresh_install" = no ] || continue
        who "$unit"
        as_role /bin/sh -c 'umask 077; : > "$1"' sh "$role_home/queue-$unit/ready"
        begin "$unit" "$daemons/$own.$unit.plist"
        echo "$unit runs what is staged, from the job of the bootstrap"
    done
    if [ "$fresh_install" = yes ]; then
        echo 'Initial pairs and grant withdrawn. Work and journals retained.'
        return 0
    fi
    launchctl enable "system/$own.deploy"
    see deploy
    if [ "$state" = absent ]; then
        launchctl bootstrap system "$daemons/$own.deploy.plist" || :
        see deploy
        # With an empty queue it is there and idle.
        [ "$state" != absent ] || fail "launchd did not load $own.deploy. Run this again"
    fi
    n=1
    while there "$units.back-$n"; do n=$((n + 1)); done
    mv "$units" "$units.back-$n"
    echo "DONE: deploy rolls nothing here. Its journals and programs are in $units.back-$n"
}

if [ "$fresh_install" = yes ] && [ "$mode" = restore ]; then
    kicked=no
    stable_pid "$v2" restored_pid
    exit 0
fi

# On a fresh host the roles do not exist at preflight. Validate the
# rendered grant and every definition before the first host change.
if [ "$fresh_install" = yes ] && [ "$mode" = definitions ]; then
    text rules | visudo -cf - >/dev/null
    for unit in $services; do
        for slot in a b; do text "$unit/$slot.plist" | plutil -lint - >/dev/null; done
    done
    text guard | plutil -lint - >/dev/null
    exit 0
fi
me=$(id -u)
case "$#:$mode" in
    0:go|1:back) [ "$me" = 0 ] || fail 'root runs this' ;;
    1:check) ;;
    *) fail 'the one argument is check or back' ;;
esac
if [ "$mode" = check ]; then
    before
    if [ "$fresh_install" = no ]; then echo 'DONE: nothing speaks against it. Nothing was changed'; fi
    exit 0
fi
# The lock of the bootstrap.
if [ "$fresh_install" = no ]; then
    exec 9<"$daemons"
    lockf -t 0 9 || fail 'another installation is under way'
fi
hold_stages
if [ "$fresh_install" = yes ] && [ "$mode" = go ]; then check_workers; fi
before
trap 'rm -rf "$tmp"' EXIT
trap 'exit 130' INT TERM HUP
if [ "$mode" = back ]; then
    back
    exit 0
fi
if [ "$fresh_install" = yes ] && [ -n "$lane" ]; then stop_retired; fi
if ! there "$units"; then mkdir -m 755 "$units"; fi
protected_dir "$units"
tmp=$(mktemp -d "$units/.tmp.XXXXXXXX")
if ! there "$shares"; then
    shares_expect
    mkdir "$tmp/cap-shares"
    chown "0:$shares_gid" "$tmp/cap-shares"
    chmod "$shares_mode" "$tmp/cap-shares"
    mv "$tmp/cap-shares" "$shares"
    echo "made $shares"
fi
known_shares

text rules > "$tmp/rules"
visudo -cf "$tmp/rules" >/dev/null || fail 'sudo does not take the rules'
who deploy
kept guard "$guard" 644 || take "$home/services/deploy.toml" "$tmp/settings" @SETTINGS_SHA@
for one in $all; do make_unit "$one"; done
place_reboot
# From here on a stage leaves the programs and the lock as they are.
if [ "$fresh_install" = no ]; then exec 8<&- 7<&-; fi
keep rules "$granted" 440

# All that can be refused is, before a job is touched.
for one in $all; do
    private_stage "$units/$one/stage"
    is_command "$one" || see "$one"
    if paired "$one"; then ready "$one"; else rests "$one"; fi
done
itself
see deploy-agent

# Nothing rolls meanwhile.
if [ "$fresh_install" = no ]; then retire deploy; fi
for unit in $services; do
    slots "$unit"
    alone "$unit"
    if [ "$fresh_install" = no ]; then retire "$unit"; fi
    alone "$unit"
    keep "$unit/$slot.plist" "$boot" 644
    begin "$unit-$slot" "$boot"
    proved "$unit"
done
for unit in $commands; do proved "$unit"; done
keep guard "$guard" 644
begin deploy-agent "$guard"
proved deploy
if [ "$fresh_install" = no ]; then
    for unit in $commands; do echo "next, as $user, if not done yet: install pair $unit"; done
    echo "DONE: deploy rolls $services${commands:+ $commands} and itself. The jobs of the bootstrap stay disabled"
fi
