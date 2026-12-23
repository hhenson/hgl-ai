# The verbs of a service pair, for `systemd-pair` and `systemd-user-pair`.
# The caller sets `scope`, the option that names its one manager, and `run`,
# which runs a command with that manager's rights. There is no other manager
# to fall back to: a label is only looked up in this one.
# `run` can give a command to an unprivileged login. Only its exit status is
# read, so nothing that the login prints is parsed as root.

protected "$base/labels" f
read -r a b extra < "$base/labels" || [ -n "$b" ]
[ -z "$extra" ] && [ "$a" != "$b" ] || die 'bad pair'
for label in "$a" "$b"; do
    case $label in -*|*[!a-zA-Z0-9@_.-]*) die 'bad label' ;; ?*.service) ;; *) die 'bad label' ;; esac
done

ctl() {
    run /usr/bin/systemctl "$scope" "$@" && return
    code=$?
    [ "$code" != 124 ] || die "systemctl $scope $*: no end within $limit"
    die "systemctl $scope $*: failed with $code"
}

# A failed unit is not an idle standby, and systemd refuses to start one that
# failed too often. Its log stays.
clear_failed() {
    if run /usr/bin/systemctl "$scope" is-failed --quiet "$1"; then ctl reset-failed "$1"; fi
}

# Is this a pair that can be rolled? The answer is the exit status.
supported() {
    run /bin/sh -c '
        for unit in "$2" "$3"; do
            state=$(/usr/bin/systemctl "$1" show --property=LoadState --value "$unit") || exit 20
            [ "$state" = loaded ] || exit 21
            case $(/usr/bin/systemctl "$1" show --property=Type --value "$unit") in
                notify|notify-reload) ;;
                *) exit 22 ;;
            esac
            case $(/usr/bin/systemctl "$1" show --property=ExecStart --value "$unit") in
                "{ path=$4 ; "*) ;;
                *) exit 23 ;;
            esac
        done' supported "$scope" "$1" "$2" "$binary" && return
    case $? in
        20) die "$where does not answer" ;;
        21) die "$1 or $2 is not loaded in $where" ;;
        22) die "$1 or $2 is not Type=notify, so its start says nothing about readiness" ;;
        23) die "$1 or $2 does not start $binary" ;;
        124) die "$where: no answer within $limit" ;;
        *) die "cannot ask $where" ;;
    esac
}

# v2 standby::settled. Check both slots and outstanding jobs in one manager
# snapshot, including jobs queued on inactive units.
settled() {
    read_profile
    supported "$1" "$2"
    run /bin/sh -c '
        rows=$(/usr/bin/busctl "$1" --timeout=5 --json=short call org.freedesktop.systemd1 \
            /org/freedesktop/systemd1 org.freedesktop.systemd1.Manager \
            ListUnitsByNames as 2 "$2" "$3") || exit 20
        printf "%s\n" "$rows" | /usr/bin/jq -e --arg active "$2" --arg standby "$3" "$4" || exit 21
    ' settled "$scope" "$1" "$2" '
        def matches($name; $state; $sub):
          any(.[]; length == 10 and .[0] == $name and .[2] == "loaded" and
              .[3] == $state and .[4] == $sub and .[5] == "" and .[7] == 0);
        .type == "a(ssssssouso)" and (.data | length == 1) and
        (.data[0] | length == 2 and matches($active; "active"; "running")
          and matches($standby; "inactive"; "dead"))' && return
    case $? in
        20) die "$where does not answer on its bus" ;;
        21) die "$1 is not running alone with $2 idle, or a job is pending" ;;
        124) die "$where: no answer within $limit" ;;
        *) die "cannot ask $where" ;;
    esac
}

case $2 in a) unit=$a; other=$b ;; b) unit=$b; other=$a ;; *) exit 2 ;; esac
case $1 in
    describe)
        settled "$unit" "$other"
        printf 'manager %s\nlimit %s\nrunning %s\nidle %s\n' "$where" "$limit" "$unit" "$other" ;;
    settled) settled "$unit" "$other" ;;
    # A job that somebody else queued meanwhile is not replaced.
    start) ctl --job-mode=fail start "$unit" ;;
    ready) ctl is-active --quiet "$unit" ;;
    retire)
        ctl enable "$other"
        ctl disable "$unit"
        ctl stop "$unit"
        clear_failed "$unit" ;;
    abandon)
        ctl stop "$unit"
        clear_failed "$unit" ;;
    restore)
        clear_failed "$unit"
        ctl restart "$unit" ;;
    *) exit 2 ;;
esac
