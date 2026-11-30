# Shell doubles for the account database and service manager. Files in the
# fixture directory represent users, loaded jobs and bootstrap failures.
id() {
    case "$1:${2:-}" in
        -un:) echo owner ;;
        -u:) echo 501 ;;
        -u:_bot) [ -f "$fixture/user._bot" ] && echo 520 ;;
        -u:_build) [ -f "$fixture/user._build" ] && echo 521 ;;
        -Gn:*) if [ -e "$fixture/admin" ]; then echo "staff admin"; else echo staff; fi ;;
        *) return 1 ;;
    esac
}
sysadminctl() {
    [ "$1" = -addUser ] && [ "$3" = -roleAccount ]
    [ ! -e "$fixture/user.$2" ] || return 1
    touch "$fixture/user.$2"
    echo "$2" >> "$fixture/created"
}
dscl() {
    if [ "$3" = /Users/owner ]; then echo "NFSHomeDirectory: $owner_home"
    else echo "NFSHomeDirectory: $fixture/Library/${3##*/}"
    fi
}
stat() { if [ "$3" = /dev/console ]; then echo 501; else id -u "${3##*/}"; fi; }
plutil() {
    case "$2" in
        EnvironmentVariables.HGL_AI_CLIENT_OWNER) echo owner ;;
        UserName) case "$6" in *bridge.plist) echo _bot ;; *builder.plist) echo _build ;; *) return 1 ;; esac ;;
        *) return 1 ;;
    esac
}
launchctl() {
    action=$1 key=${2##*/}
    case "$action" in
        print) test -f "$fixture/${2%%/*}.$key" || return 113 ;;
        bootout) rm "$fixture/${2%%/*}.$key" ;;
        enable) test ! -e "$fixture/gui.$key" ;;
        bootstrap)
            [ "$2" = system ] && [ -s "$3" ]
            key=${3##*/}; key=${key%.plist}
            [ ! -e "$fixture/system.$key" ] || return 5
            if [ "${key##*.}" = builder ] && [ -e "$fixture/interrupt" ]; then return 5; fi
            touch "$fixture/system.$key" ;;
        *) return 1 ;;
    esac
}
sudo() {
    case "$1" in
        -u)
            role=$2; shift 2
            case "$1" in
                /bin/sh) test "$role" != owner ;; # owner home access probe
                chmod) "$@" ;;
                /usr/bin/env)
                    case " $* " in
                        *" HOME=$fixture/Library/$role "*" client configure-daemon "*) ;;
                        *) return 1 ;;
                    esac
                    cat > "$fixture/input.$role" ;;
                *) return 1 ;;
            esac ;;
        install)
            for last in "$@"; do :; done
            mkdir -p "$last" ;;
        *) "$@" ;;
    esac
}
