#!/bin/sh
# File-backed doubles from client/macos-test.sh. Only invoked in the fixture.
set -eu
fixture=${0%/commands/*}
library=$fixture/Library
state=$fixture/state
case "${0##*/}" in
    scutil) cat "$state/host" ;;
    id)
        case "$*" in
            -u) echo "${ROLE:-$(cat "$state/root")}" ;;
            '-u _v3seat') echo 471 ;;
            '-u _v3build') echo 472 ;;
            '-un 471') echo _v3seat ;;
            '-un 472') echo _v3build ;;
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
        if [ "$2" != %u ]; then exec /usr/bin/stat "$@"; fi
        case "$3" in
            /dev/console) echo 501 ;;
            "$library/fixture-v3/a") echo 471 ;;
            "$library/fixture-v3/b") cat "$state/build-owner" ;;
            *) echo "${ROLE:-0}" ;;
        esac ;;
    df) printf 'Filesystem blocks Used Available\nfixture 1000 100 900\n' ;;
    sudo)
        case "$*" in
            '-n -H -u #47'[12]' /usr/bin/env -i '*) ;;
            *) touch "$state/forbidden"; exit 1 ;;
        esac
        uid=${4#\#}
        shift 6
        exec /usr/bin/env -i ROLE="$uid" "$@" ;;
    launchctl)
        key=${2##*/}
        if [ "$1" = bootstrap ]; then key=${3##*/}; key=${key%.plist}; fi
        case "$key" in org.hgl-ai.v3.*) ;; *) touch "$state/forbidden"; exit 1 ;; esac
        if [ "$1" = print ]; then
            [ ! -e "$state/unreadable" ] || exit 5
            [ -f "$state/loaded.$key" ] || exit 113
            cat "$state/loaded.$key"
            exit 0
        fi
        echo "$1 $key" >> "$state/writes"
        case "$1" in
            disable)
                [ ! -e "$state/interrupt.$key" ] || exit 1
                touch "$state/disabled.$key" ;;
            enable) rm -f "$state/disabled.$key" ;;
            bootstrap)
                [ "$2" = system ] && [ ! -e "$state/disabled.$key" ] || exit 1
                [ ! -e "$state/refuse" ] || exit 5
                {
                    echo "path = $3"
                    echo "username = $(plutil -extract UserName raw -o - "$3")"
                    echo "program = $(plutil -extract ProgramArguments.0 raw -o - "$3")"
                    echo 'state = running'
                } > "$state/loaded.$key"
                [ ! -e "$state/lost-reply" ] ;;
            *) touch "$state/forbidden"; exit 1 ;;
        esac ;;
    *) exit 1 ;;
esac
