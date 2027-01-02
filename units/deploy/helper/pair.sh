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
# snapshot, including jobs queued on inactive units. Nobody waits for the old
# process of a unit that hands over, so its slot can be left failed. The next
# start clears that.
settled() {
    read_profile
    supported "$1" "$2"
    run /bin/sh -c '
        rows=$(/usr/bin/busctl "$1" --timeout=5 --json=short call org.freedesktop.systemd1 \
            /org/freedesktop/systemd1 org.freedesktop.systemd1.Manager \
            ListUnitsByNames as 2 "$2" "$3") || exit 20
        printf "%s\n" "$rows" | /usr/bin/jq -e --arg active "$2" --arg standby "$3" --arg over "$4" "$5" || exit 21
    ' settled "$scope" "$1" "$2" "$hands_over" '
        def matches($name; $state; $sub):
          any(.[]; length == 10 and .[0] == $name and .[2] == "loaded" and
              .[3] == $state and .[4] == $sub and .[5] == "" and .[7] == 0);
        .type == "a(ssssssouso)" and (.data | length == 1) and
        (.data[0] | length == 2 and matches($active; "active"; "running")
          and (matches($standby; "inactive"; "dead")
            or ($over == "yes" and matches($standby; "failed"; "failed"))))' && return
    case $? in
        20) die "$where does not answer on its bus" ;;
        21) die "$1 is not running alone with $2 idle, or a job is pending" ;;
        124) die "$where: no answer within $limit" ;;
        *) die "cannot ask $where" ;;
    esac
}

# Nothing runs the program, and nothing will by itself: both slots are idle,
# with no job, and disabled. `is-enabled` also fails on an error, so the property
# is read.
unused() {
    read_profile
    supported "$1" "$2"
    run /bin/sh -c '
        for unit in "$2" "$3"; do
            state=$(/usr/bin/systemctl "$1" show --property=ActiveState --value "$unit") || exit 20
            case $state in inactive|failed) ;; *) exit 21 ;; esac
            job=$(/usr/bin/systemctl "$1" show --property=Job --value "$unit") || exit 20
            case $job in ""|0) ;; *) exit 21 ;; esac
            file=$(/usr/bin/systemctl "$1" show --property=UnitFileState --value "$unit") || exit 20
            [ "$file" = disabled ] || exit 21
        done' unused "$scope" "$1" "$2" && return
    case $? in
        20) die "$where does not answer" ;;
        21) die "$1 or $2 runs, has a job or is not disabled, so the pair is in use" ;;
        124) die "$where: no answer within $limit" ;;
        *) die "cannot ask $where" ;;
    esac
}

# End the unit's process if it runs the program with the SHA-256 REJECTED, and leave
# it alone if it runs GOOD, also where both are the same bytes. Any other is an error:
# nobody knows then what serves. The
# kernel's link leads to the file that a process was started from, also once another
# has its name.
# The process can crash meanwhile, and systemd then starts the unit with the program
# put back. So the stop and the kill go to the invocation that was looked at, by its
# ID, and fail once there is another. That one is looked at in its turn. After the
# stop systemd starts nothing by itself, so the last stop only waits for the end.
end_rejected() {
    for look in 1 2 3; do
        run /bin/sh -c '
            scope=$1
            shown=$(/usr/bin/systemctl "$scope" show --property=MainPID --property=InvocationID "$2") || exit 20
            pid=${shown#*MainPID=} id=${shown#*InvocationID=}
            pid=${pid%%[!0-9]*} id=${id%%[!0-9a-f]*}
            [ -n "$pid" ] || exit 20
            [ "$pid" != 0 ] || exit 0
            if ! sum=$(/usr/bin/sha256sum "/proc/$pid/exe"); then
                [ ! -e "/proc/$pid" ] || exit 22
                exit 21
            fi
            case ${sum%% *} in "$4") exit 0 ;; "$3") ;; *) exit 23 ;; esac
            [ -n "$id" ] || exit 20
            invocation() {
                /usr/bin/busctl "$scope" --timeout=5 call org.freedesktop.systemd1 \
                    "/org/freedesktop/systemd1/unit/$id" org.freedesktop.systemd1.Unit "$@"
            }
            invocation Stop s replace || exit 21
            invocation Kill si all 9 || :
            exit 24' rejected "$scope" "$@" && return
        case $? in
            20) die "$where does not answer" ;;
            21) ;;
            22) die "cannot read which program $1 runs" ;;
            23) die "$1 runs neither the version put back nor the one taken back" ;;
            24) ctl stop "$1"; clear_failed "$1"; return ;;
            124) die "$where: no answer within $limit" ;;
            *) die "cannot ask $where" ;;
        esac
    done
    die "$1 did not stay the same while its program was looked at"
}

# End all processes of a unit at once, with no time to finish. The stop comes
# first, else systemd takes the kill for a crash and starts the unit again. The
# kill fails if nothing is left to kill. If it fails otherwise, the second stop
# waits for the end, up to the limit.
cut() {
    ctl --no-block stop "$1"
    run /usr/bin/systemctl "$scope" kill --signal=SIGKILL --kill-whom=all "$1" || :
    ctl stop "$1"
    clear_failed "$1"
}

case $2 in a) unit=$a; other=$b ;; b) unit=$b; other=$a ;; *) exit 2 ;; esac
case $1 in
    describe)
        settled "$unit" "$other"
        printf 'manager %s\nlimit %s\nrunning %s\nidle %s\n' "$where" "$limit" "$unit" "$other"
        [ -z "$hands_over" ] || echo 'hands_over yes' ;;
    settled) settled "$unit" "$other" ;;
    unused) unused "$unit" "$other" ;;
    # A job that somebody else queued meanwhile is not replaced.
    start)
        clear_failed "$unit"
        ctl --job-mode=fail start "$unit" ;;
    ready) ctl is-active --quiet "$unit" ;;
    retire)
        ctl enable "$other"
        ctl disable "$unit"
        ctl stop "$unit"
        clear_failed "$unit" ;;
    # A unit that hands over. The old process ends when its work has, which can
    # take hours. `keep` does nothing to a process that runs, unless a
    # version was taken back, of which it gets the digest, and that of the one put back.
    release)
        ctl enable "$other"
        ctl disable "$unit"
        ctl --no-block stop "$unit" ;;
    # Once more, for a stop that is under way: systemd signals it only once. One that has
    # ended meanwhile needs nothing. It does not wait.
    again)
        if run /bin/sh -c '
            [ "$(/usr/bin/systemctl "$1" show --property=ActiveState --value "$2")" = deactivating ]
        ' again "$scope" "$unit"; then
            run /usr/bin/systemctl "$scope" kill --signal=SIGTERM --kill-whom=main "$unit" || :
        fi ;;
    # Says `pending` unless it has ended. Right after a queued stop it can still be active.
    works)
        if run /bin/sh -c '
            state=$(/usr/bin/systemctl "$1" show --property=ActiveState --value "$2") || exit 20
            case $state in inactive|failed) exit 21 ;; esac
        ' works "$scope" "$unit"; then
            echo pending
        else
            case $? in
                21) ;;
                124) die "$where: no answer within $limit" ;;
                *) die "$where does not answer" ;;
            esac
        fi ;;
    keep)
        [ -z "$3" ] || end_rejected "$unit" "$3" "$4"
        clear_failed "$unit"
        ctl start "$unit" ;;
    cut) cut "$unit" ;;
    abandon)
        ctl stop "$unit"
        clear_failed "$unit" ;;
    restore)
        clear_failed "$unit"
        ctl restart "$unit" ;;
    *) exit 2 ;;
esac
