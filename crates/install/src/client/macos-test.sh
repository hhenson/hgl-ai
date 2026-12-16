# Shell doubles for the account database and service manager. Files in the
# fixture directory represent users, their UIDs and homes, loaded jobs and
# bootstrap failures.
id() {
    case "$1:${2:-}" in
        -un:) echo owner ;;
        -u:|-u:owner) echo 501 ;;
        -u:server.role)
            # An alias of the bridge account: the same UID under another name.
            if [ -f "$fixture/uid._bot" ]; then cat "$fixture/uid._bot"
            else echo 520
            fi ;;
        -u:_bot) [ -f "$fixture/user._bot" ] && {
            if [ -f "$fixture/uid._bot" ]; then cat "$fixture/uid._bot"; else echo 520; fi
        } ;;
        -u:_build) [ -f "$fixture/user._build" ] && {
            if [ -f "$fixture/uid._build" ]; then cat "$fixture/uid._build"; else echo 521; fi
        } ;;
        -u:_build2) [ -f "$fixture/user._build2" ] && cat "$fixture/uid._build2" ;;
        -Gn:*) if [ -e "$fixture/admin" ]; then echo "staff admin"; else echo staff; fi ;;
        *) return 1 ;;
    esac
}
sysadminctl() {
    [ "$1" = -addUser ] && [ "$3" = -roleAccount ] || return 1
    name=$2
    shift 3
    uid= home=
    while [ "$#" -gt 0 ]; do
        case "$1" in
            -UID) uid=$2; shift ;;
            -home) home=$2; shift ;;
            -shell) shift ;;
            *) return 1 ;;
        esac
        shift
    done
    [ ! -e "$fixture/user.$name" ] || return 1
    # Real sysadminctl: a role account needs a free UID in 450-499; it writes
    # the refusal and still exits zero, and it ignores -home and -shell, so
    # the account's registered home becomes /var/empty.
    case "$uid" in
        ''|*[!0-9]*) echo "Role account requires specified UID in 450-499 range." >&2; return 0 ;;
    esac
    if [ "$uid" -lt 450 ] || [ "$uid" -gt 499 ]; then
        echo "Role account requires specified UID in 450-499 range." >&2
        return 0
    fi
    if dscl . -list /Users UniqueID | awk -v uid="$uid" '$2 == uid { hit = 1 } END { exit !hit }'; then
        echo "UID $uid is already in use." >&2
        return 0
    fi
    touch "$fixture/user.$name"
    echo "$uid" > "$fixture/uid.$name"
    echo /var/empty > "$fixture/home.$name"
    echo "$name" >> "$fixture/created"
}
dscl() {
    case "$2" in
        -list)
            [ "$3" = /Users ] && [ "$4" = UniqueID ] || return 2
            echo "root 0"
            echo "owner 501"
            for record in "$fixture"/uid.*; do
                [ -f "$record" ] || continue
                echo "${record##*/uid.} $(cat "$record")"
            done ;;
        -read)
            name=${3##*/}
            if [ "$3" = "/Users/$(id -un)" ]; then echo "NFSHomeDirectory: $owner_home"
            elif [ -f "$fixture/home.$name" ]; then echo "NFSHomeDirectory: $(cat "$fixture/home.$name")"
            elif [ -f "$fixture/user.$name" ]; then echo "NFSHomeDirectory: $fixture/Library/$name"
            else return 2
            fi ;;
        -create)
            name=${3##*/}
            [ -f "$fixture/user.$name" ] || return 2
            case "$4" in
                NFSHomeDirectory) echo "$5" > "$fixture/home.$name" ;;
                IsHidden) echo "$5" > "$fixture/hidden.$name" ;;
                *) return 2 ;;
            esac ;;
        *) return 1 ;;
    esac
}
stat() {
    if [ "$2" = %l ]; then ls -ld "$3" | awk '{ print $2 }'
    elif [ "${3%.log}" != "$3" ]; then id -u "$(cat "$fixture/log-owner.${3##*/}")"
    elif [ "$3" = /dev/console ]; then echo 501
    elif [ "$2" = %Lp ]; then echo 755
    else
        for record in "$fixture"/home.*; do
            if [ -f "$record" ] && [ "$(cat "$record")" = "$3" ]; then
                id -u "${record##*/home.}"
                return
            fi
        done
        echo 0
    fi
}
plutil() {
    case "$2" in
        EnvironmentVariables.HGL_AI_CLIENT_OWNER) echo owner ;;
        UserName)
            case "$6" in
                *hub.plist|*coord.plist|*console.plist|*slack.plist) echo server.role ;;
                *) awk '/<key>UserName<\/key>/ { getline; sub(/^ *<string>/, ""); sub(/<\/string>$/, ""); print; exit }' "$6" ;;
            esac ;;
        *) return 1 ;;
    esac
}
launchctl() {
    action=$1 key=${2##*/}
    case "$action" in
        print) test -f "$fixture/${2%%/*}.$key" || return 113; cat "$fixture/${2%%/*}.$key" ;;
        bootout) rm "$fixture/${2%%/*}.$key" ;;
        enable) test ! -e "$fixture/gui.$key"; rm -f "$fixture/disabled.$key" ;;
        disable) touch "$fixture/disabled.$key" ;;
        kill)
            # The outgoing daemon keeps running while it drains.
            key=${3##*/}
            [ "$2" = HUP ] && [ -f "$fixture/system.$key" ] || return 3
            echo HUP >> "$fixture/hup.$key" ;;
        bootstrap)
            [ "$2" = system ] && [ -s "$3" ]
            key=${3##*/}; key=${key%.plist}
            [ ! -e "$fixture/system.$key" ] || return 5
            # launchd refuses to bootstrap a disabled service.
            [ ! -e "$fixture/disabled.$key" ] || return 5
            svc=${key##*.}; svc=${svc%-next}
            log=$fixture/Library/Logs/hgl-ai/$svc.log
            role=$(plutil -extract UserName raw -o - "$3")
            mode=600
            if [ "$svc" = builder ]; then mode=640; fi
            # launchctl can load the job successfully even when launchd cannot
            # open its output and the job exits EX_CONFIG.
            if ! { [ -f "$log" ] && [ ! -L "$log" ] &&
                [ "$(cat "$fixture/log-owner.$svc.log")" = "$role" ] &&
                [ -n "$(find "$log" -prune -perm "$mode")" ]; }; then
                echo 'last exit code = 78' > "$fixture/system.$key"
                return 0
            fi
            if [ "$svc" = builder ] && [ -e "$fixture/interrupt" ]; then return 5; fi
            pid=$(( $(cat "$fixture/pids" 2>/dev/null || echo 100) + 1 ))
            echo "$pid" > "$fixture/pids"
            if { [ "$svc" = builder ] && [ -e "$fixture/not-ready" ]; } ||
                [ -e "$fixture/not-ready.$svc" ]; then
                printf '\tstate = spawn scheduled\n\tlast exit code = 1\n' > "$fixture/system.$key"
                return 0
            fi
            printf '\tstate = running\n\tpid = %s\n' "$pid" > "$fixture/system.$key"
            # The daemon writes its PID to its ready file once ready.
            ready=$(awk 'prev == "<string>--ready-file</string>" { sub(/^[ \t]*<string>/, ""); sub(/<\/string>[ \t]*$/, ""); print; exit } { prev = $1 }' "$3")
            if [ -n "$ready" ]; then
                mkdir -p "${ready%/*}"
                echo "$pid" > "$ready"
            fi
            [ ! -e "$fixture/lost-bootstrap-reply.$svc" ] ;;
        *) return 1 ;;
    esac
}
fixture_configure() (
    expected='private seat fixture'
    check=false
    while [ "$#" -gt 0 ]; do
        case "$1" in
            --token-file) file=$2; shift ;;
            --builder) expected='private builder fixture' ;;
            --check-credential) check=true ;;
        esac
        shift
    done
    if [ "$file" = - ]; then input=$(cat); else input=$(cat "$file"); fi
    [ "$input" = "$expected" ] || exit 1
    if ! "$check"; then
        private_dir=${role_config%/*}
        mkdir -p "$private_dir"
        printf %s "$input" > "$private_dir/hub.token"
        printf %s "$input" > "$fixture/input.$role"
    fi
)
sudo() {
    case "$1" in
        -u)
            role=$2; shift 2
            case "$1" in
                /bin/sh) test "$role" != owner ;; # owner home access probe
                chmod|test|cat|rm) "$@" ;;
                /usr/bin/env)
                    role_home=$(cat "$fixture/home.$role")
                    until [ "$1" = "HOME=$role_home" ]; do shift; done
                    while [ "$1" != fixture_configure ]; do
                        case "$1" in HGL_AI_CONFIG=*) role_config=${1#*=} ;; esac
                        shift
                    done
                    "$@" ;;
                *) return 1 ;;
            esac ;;
        chmod) if [ "$2" != -N ]; then "$@"; fi ;;
        chgrp)
            [ -n "$(find "$3" -prune -perm 600)" ] || return 1
            [ ! -e "$fixture/fail-chgrp" ] || return 1
            echo "$2" > "$fixture/log-group.${3##*/}" ;;
        install)
            for last in "$@"; do :; done
            if [ "$2" = -d ]; then
                mkdir -p "$last"
            else
                [ "$2" = -o ] && [ "$4" = -m ] && [ "$6" = /dev/null ] || return 1
                install -m "$5" /dev/null "$last"
                echo "$3" > "$fixture/log-owner.${last##*/}"
                echo staff > "$fixture/log-group.${last##*/}"
            fi ;;
        *) "$@" ;;
    esac
}
