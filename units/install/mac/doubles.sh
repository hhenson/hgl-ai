#!/bin/sh
# File-backed doubles from client/macos-test.sh. Only invoked in the fixture.
set -eu
fixture=${0%/commands/*}
library=$fixture/Library
state=$fixture/state
# Owners belong to fixture paths, independent of the identity reading them.
owner_path() {
    case "$1" in
        /*) path=$1 ;;
        *) path=$PWD/$1 ;;
    esac
    owner=$state/owners$path.uid
    group=$state/groups-of$path.gid
}
record_owner() {
    owner_path "$1"
    /bin/mkdir -p "${owner%/*}"
    echo "$2" > "$owner"
}
record_group() {
    owner_path "$1"
    /bin/mkdir -p "${group%/*}"
    echo "$2" > "$group"
}
case "${0##*/}" in
    scutil) cat "$state/host" ;;
    id)
        case "$*" in
            -u) echo "${ROLE:-$(cat "$state/root")}" ;;
            '-u _v3seat') echo 471 ;;
            '-u _v3build') echo 472 ;;
            '-un 471') echo _v3seat ;;
            '-un 472') echo _v3build ;;
            '-g '*) cat "$state/$2.gid" ;;
            '-Gn '*) cat "$state/groups" ;;
            *) exit 1 ;;
        esac ;;
    dscl)
        case "$*" in
            '. -list /Users UniqueID') cat "$state/users" ;;
            '. -read /Users/'*) cat "$state/${3##*/}.$4" ;;
            *) touch "$state/forbidden"; exit 1 ;;
        esac ;;
    sysadminctl|dseditgroup) touch "$state/forbidden"; exit 1 ;;
    stat)
        if [ "$2" = %g ]; then
            owner_path "$3"
            if [ -f "$group" ]; then cat "$group"; else echo 0; fi
            exit 0
        fi
        if [ "$2" != %u ]; then exec /usr/bin/stat "$@"; fi
        if [ "$3" = /dev/console ]; then echo 501; exit 0; fi
        owner_path "$3"
        if [ "$3" = "$library/package/git" ] && [ -e "$state/stat-error.${ROLE:-0}" ]; then
            echo 501
            exit 1
        fi
        if [ -f "$owner" ]; then cat "$owner"; else echo 0; fi ;;
    chown)
        case "$1" in
            *:*) uid=${1%%:*} gid=${1#*:} ;;
            *) uid=$1 gid= ;;
        esac
        record_owner "$2" "$uid"
        if [ -n "$gid" ]; then record_group "$2" "$gid"; fi ;;
    mv)
        /bin/mv "$@"
        owner_path "$1"
        src_owner=$owner src_group=$group
        owner_path "$2"
        if [ -f "$src_owner" ]; then
            /bin/mkdir -p "${owner%/*}"
            /bin/mv "$src_owner" "$owner"
        fi
        if [ -f "$src_group" ]; then
            /bin/mkdir -p "${group%/*}"
            /bin/mv "$src_group" "$group"
        fi ;;
    access)
        # Neither role is in the package manager group.
        bits=$(/usr/bin/stat -L -f %Lp "${3:-$2}")
        case "$1" in
            '!') [ "$2" = -w ] && [ "$((0$bits & 002))" = 0 ] ;;
            -x) [ "$((0$bits & 001))" != 0 ] ;;
            *) exit 1 ;;
        esac ;;
    mkdir)
        [ "$1" = -m ] && [ "$2" = 700 ] || exit 1
        /bin/mkdir "$@"
        record_owner "$3" "$ROLE" ;;
    df) printf 'Filesystem blocks Used Available\nfixture 1000 100 900\n' ;;
    sudo)
        if [ "$(cat "$state/root")" != 0 ]; then
            case "$*" in
                '-n -H -u _v3seat '*) uid=471 ;;
                '-n -H -u _v3build '*) uid=472 ;;
                *) touch "$state/forbidden"; exit 1 ;;
            esac
            shift 4
            if [ "$1" = /usr/bin/install ]; then
                "$@"
                record_owner "$5" "$uid"
                exit 0
            fi
            exec /usr/bin/env -i ROLE="$uid" "$@"
        fi
        case "$*" in
            '-n -H -u #47'[12]' /usr/bin/env -i '*) ;;
            *) touch "$state/forbidden"; exit 1 ;;
        esac
        uid=${4#\#}
        shift 6
        exec /usr/bin/env -i ROLE="$uid" "$@" ;;
    launchctl)
        [ "$(cat "$state/root")" = 0 ] || { touch "$state/forbidden"; exit 1; }
        if [ "$1" = print-disabled ]; then
            [ "$2" = system ] && [ ! -e "$state/override-error" ] || exit 5
            echo 'disabled services = {'
            for file in "$state"/disabled.*; do
                [ -f "$file" ] || continue
                printf '  "%s" => disabled\n' "${file##*/disabled.}"
            done
            echo '}'
            exit 0
        fi
        key=${2##*/}
        if [ "$1" = bootstrap ]; then key=${3##*/}; key=${key%.plist}; fi
        case "$key" in org.hgl-ai.v3.*) ;; *) touch "$state/forbidden"; exit 1 ;; esac
        if [ "$1" = print ]; then
            [ ! -e "$state/unreadable" ] || exit 5
            [ -f "$state/loaded.$key" ] || exit 113
            cat "$state/loaded.$key"
            if [ -e "$state/unload.$key" ]; then
                rm "$state/loaded.$key" "$state/unload.$key"
            fi
            exit 0
        fi
        echo "$1 $key" >> "$state/writes"
        case "$1" in
            enable)
                [ ! -e "$state/interrupt.$key" ] || exit 1
                rm -f "$state/disabled.$key" ;;
            bootstrap)
                [ "$2" = system ] && [ ! -e "$state/disabled.$key" ] || exit 1
                [ ! -e "$state/refuse.$key" ] || exit 5
                {
                    echo "path = $3"
                    echo "username = $(plutil -extract UserName raw -o - "$3")"
                    echo "program = $(plutil -extract ProgramArguments.0 raw -o - "$3")"
                    echo 'state = not running'
                } > "$state/loaded.$key"
                [ ! -e "$state/lost-reply" ] ;;
            *) touch "$state/forbidden"; exit 1 ;;
        esac ;;
    *) exit 1 ;;
esac
