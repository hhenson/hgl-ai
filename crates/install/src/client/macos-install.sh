# Executed as the owner. Privileged steps use only system tools.
set -eu
PATH=/usr/bin:/bin:/usr/sbin:/sbin
export PATH
umask 077

fail() { echo "hgl-ai: $*" >&2; exit 1; }

# Recheck the source of any implicit account choice under the installation
# lock. A saved script must not revert a later change of owner or role.
plist_path() {
    echo "/Library/LaunchDaemons/$1.plist"
}

verify_daemon() {
    plist=$(plist_path "$1")
    if [ -f "$plist" ]; then
        previous=$(plutil -extract EnvironmentVariables.HGL_AI_CLIENT_OWNER raw -o - "$plist" 2>/dev/null) || previous=
        [ -z "$previous" ] || [ "$previous" = "$(id -un)" ] || fail "another owner manages $1"
        if [ -n "$2" ]; then
            previous=$(plutil -extract UserName raw -o - "$plist")
            [ "$previous" = "$2" ] || fail "service account changed; regenerate the client install script"
        fi
    fi
}

check_home_owner() {
    expected_uid=$(id -u "$1")
    [ -d "$2" ] && [ ! -L "$2" ] && [ "$(stat -f %u "$2")" = "$expected_uid" ] ||
        fail "unexpected home owner or type for $1"
}
check_account() {
    name=$1 home=$2
    check_home_parent "$home"
    if ! id -u "$name" >/dev/null 2>&1; then
        [ ! -e "$home" ] && [ ! -L "$home" ] ||
            fail "unexpected home for new account $name"
        return
    fi
    uid=$(id -u "$name")
    console_uid=$(stat -f %u /dev/console)
    [ "$uid" != 0 ] && [ "$uid" != "$(id -u)" ] && [ "$uid" != "$console_uid" ] || fail "unsafe UID for $name"
    groups=$(id -Gn "$name")
    [ -n "$groups" ] || fail "cannot verify groups for $name"
    case " $groups " in *" admin "*) fail "$name is an admin";; esac
    for label in $server_labels; do
        plist=$(plist_path "$label")
        if [ -e "$plist" ]; then
            server=$(plutil -extract UserName raw -o - "$plist")
            server_uid=$(id -u "$server")
            [ "$uid" != "$server_uid" ] || fail "$name runs the ${label##*.} service"
        fi
    done
    registered=$(dscl . -read "/Users/$name" NFSHomeDirectory)
    [ "$registered" = "NFSHomeDirectory: $home" ] || fail "home changed for $name"
    if [ -e "$home" ]; then
        check_home_owner "$name" "$home"
    else
        [ ! -L "$home" ] || fail "missing role home"
    fi
    sudo -u "$name" /bin/sh -c '[ ! -r "$1" ] && [ ! -x "$1" ]' sh "$owner_home" ||
        fail 'as the owner, run chmod 700 "$HOME" and check its ACLs'
}

separate_accounts() {
    if first=$(id -u "$1" 2>/dev/null) && second=$(id -u "$2" 2>/dev/null); then
        [ "$first" != "$second" ] || fail 'use separate seat and builder UIDs'
    fi
}

create_account() {
    name=$1 home=$2
    if ! id -u "$name" >/dev/null 2>&1; then
        users=$(dscl . -list /Users UniqueID) || fail "cannot read the account UIDs"
        uid=$(free_role_uid "$users") ||
            fail "no free UID in 450-499 for role account $name"
        # `-roleAccount` takes the UID but ignores `-home` and `-shell`: it
        # registers the home as /var/empty. Set the home the daemons use, hidden
        # from the login window. Another account can take the UID after the
        # list above; creation then fails below and nothing is left behind.
        sudo sysadminctl -addUser "$name" -roleAccount -UID "$uid" -home "$home" -shell /usr/bin/false
        # sysadminctl may report errors with exit status zero.
        id -u "$name" >/dev/null || fail "could not create $name"
        sudo dscl . -create "/Users/$name" NFSHomeDirectory "$home"
        sudo dscl . -create "/Users/$name" IsHidden 1
        check_account "$name" "$home"
    fi
}

prepare_home() {
    name=$1 home=$2
    if [ ! -e "$home" ] && [ ! -L "$home" ]; then
        sudo install -d -o "$name" -m 0700 "$home"
    fi
    check_home_owner "$name" "$home"
    sudo -u "$name" chmod 0700 "$home"
}

unload() {
    target=$1
    if loaded "$target"; then
        sudo launchctl bootout "$target"
        # bootout can return before the label is released.
        tries=0
        while loaded "$target"; do
            [ "$tries" -lt 50 ] || fail "still unloading $target"
            tries=$((tries + 1))
            sleep 0.1
        done
    fi
}

retire_agents() {
    for label in $agent_labels; do
        # Remove the login item as its owner, even if the GUI session is offline.
        unload "gui/$(id -u)/$label"
        rm -f "$owner_home/Library/LaunchAgents/$label.plist"
    done
}

# launchd opens stdout/stderr for the job's UserName. Only root may
# replace entries here. Preserve existing output across reinstall.
check_log_directory() {
    [ ! -L "$1" ] && { [ ! -e "$1" ] || [ -d "$1" ]; } || fail "unexpected log directory"
}

log_directory() {
    check_log_directory "$1"
    sudo install -d -o root -g wheel -m 0755 "$1"
    sudo chmod -N "$1"
}

check_log() {
    log=$1
    [ ! -L "$log" ] || fail "unexpected log symlink"
    if [ -e "$log" ]; then
        [ -f "$log" ] && [ "$(stat -f %l "$log")" = 1 ] || fail "expected a single-link regular log file"
    fi
}

job_log() {
    role=$1 log=$2 service=$3
    check_log "$log"
    if [ -e "$log" ]; then
        sudo chmod -N "$log"
        sudo chmod 0600 "$log"
        old_uid=$(stat -f %u "$log")
        new_uid=$(id -u "$role")
        if [ "$old_uid" != "$new_uid" ]; then
            # The previous account may still have this inode open. Preserve its
            # output but give the new account a fresh file.
            previous=$(sudo mktemp "$log.previous.XXXXXX")
            sudo mv -f "$log" "$previous"
        fi
    fi
    if [ ! -e "$log" ]; then
        sudo install -o "$role" -m 0600 /dev/null "$log"
    fi
    if [ "$service" = builder ]; then
        # Keep the log private until its group is correct, including on upgrade.
        sudo chgrp admin "$log"
        sudo chmod 0640 "$log"
    fi
}

# Replace a root-owned file with stdin. Only root can replace the staging file.
root_file() {
    sudo /bin/sh -eu -c '
        tmp=$(mktemp "$1.XXXXXX")
        trap '\''rm -f "$tmp"'\'' EXIT
        cat >"$tmp"
        chmod 0644 "$tmp"
        mv -f "$tmp" "$1"
    ' sh "$1"
}

daemon() {
    label=$1
    dest=/Library/LaunchDaemons/$label.plist
    # The plist arrives on stdin.
    root_file "$dest"
    sudo launchctl enable "system/$label"
    sudo launchctl bootstrap system "$dest"
}

# The journal is root-owned. "start X" keeps the other slot selected while X
# starts. "switch X" selects X and commits to retiring the other slot.
pair_config() {
    pair_service=$1 pair_label_a=$2 pair_label_b=$3 pair_journal=$4
    case "$pair_service" in
        bridge) pair_status='`hgl-ai bridge status`'; pair_work=turns ;;
        builder) pair_status='`hgl-ai builder list`'; pair_work=builds ;;
    esac
}

pair_account() {
    pair_role=$1 pair_ready_a=$2 pair_ready_b=$3
}

pair_label() {
    case "$1" in a) echo "$pair_label_a" ;; b) echo "$pair_label_b" ;; esac
}
other_slot() {
    case "$1" in a) echo b ;; b) echo a ;; esac
}
ready_path() {
    case "$1" in a) echo "$pair_ready_a" ;; b) echo "$pair_ready_b" ;; esac
}

pair_read_journal() {
    if [ -e "$pair_journal" ] || [ -L "$pair_journal" ]; then
        [ -f "$pair_journal" ] && [ ! -L "$pair_journal" ] || fail "unexpected $pair_service journal"
        j=$(cat "$pair_journal")
        case "$j" in
            a|b|"start a"|"start b"|"switch a"|"switch b") echo "$j" ;;
            *) fail "invalid $pair_service journal" ;;
        esac
    else
        echo legacy
    fi
}

pair_write_journal() {
    log_directory "${pair_journal%/*}"
    printf '%s\n' "$1" | root_file "$pair_journal"
}

# The PID of a running daemon, or nothing.
daemon_pid() {
    out=$(sudo launchctl print "system/$1" 2>/dev/null) || return 0
    printf '%s\n' "$out" | awk '$1 == "pid" && $2 == "=" { print $3; exit }'
}

# Whether a daemon is gone or exited with a failure (launchd may restart it).
daemon_failed() {
    out=$(sudo launchctl print "system/$1" 2>/dev/null) || return 0
    case "$out" in *"state = running"*) return 1 ;; esac
    printf '%s\n' "$out" | awk '$1 == "last" && $2 == "exit" && $3 == "code" && $5 ~ /^[0-9]+$/ && $5 != 0 { f = 1 } END { exit !f }'
}

# Slot $1 is ready when the PID written by the daemon matches launchd.
pair_ready() {
    pid=$(daemon_pid "$(pair_label "$1")")
    [ -n "$pid" ] || return 1
    ready=$(sudo -u "$pair_role" cat "$(ready_path "$1")" 2>/dev/null) || return 1
    [ "$ready" = "$pid" ]
}

# The starting daemon in slot $1 failed: the incumbent stays selected.
pair_abandon() {
    label=$(pair_label "$1")
    sudo launchctl disable "system/$label"
    unload "system/$label"
    pair_write_journal "$(other_slot "$1")"
}

# The daemon in slot $1 is ready: retire the other one, which finishes its
# running work after SIGHUP and exits 0. Safe to replay.
pair_switch() {
    pair_write_journal "switch $1"
    old=$(pair_label "$(other_slot "$1")")
    sudo launchctl disable "system/$old"
    if [ -n "$(daemon_pid "$old")" ]; then
        sudo launchctl kill HUP "system/$old" || [ -z "$(daemon_pid "$old")" ] ||
            fail "cannot signal the outgoing $pair_service $old"
    else
        unload "system/$old"
    fi
    pair_write_journal "$1"
}

# Before new configuration: finish or undo a handover an interrupted install
# journaled. An outgoing daemon draining sets pair_busy until it exits.
pair_prepare() {
    pair_busy=
    j=$(pair_read_journal)
    case "$j" in
        "start "*)
            if pair_ready "${j#start }"; then
                pair_switch "${j#start }"
            else
                pair_abandon "${j#start }"
            fi ;;
        "switch "*)
            pair_ready "${j#switch }" ||
                fail "waiting for the selected $pair_service $j to become ready; rerun this install"
            pair_switch "${j#switch }" ;;
    esac
    j=$(pair_read_journal)
    [ "$j" != legacy ] || j=a
    if [ -n "$(daemon_pid "$(pair_label "$(other_slot "$j")")")" ]; then
        pair_busy=1
        echo "hgl-ai: $pair_service: a handover is in progress; rerun this install, or hgl-ai $pair_service handover, once the outgoing $pair_service has finished ($pair_status)" >&2
    fi
}

# A running daemon of the same account hands over to the other slot once
# it is ready. For a fresh install, a stopped daemon or an account change,
# start the selected slot and write the other slot disabled.
pair_daemon() {
    [ -z "$pair_busy" ] || return 0
    j=$(pair_read_journal)
    # A pre-A/B bridge can serve until the first standby is ready.
    if [ "$j" = legacy ] && [ "$pair_service" = bridge ]; then j=a; fi
    current= current_pid= current_role=
    case "$j" in
        a|b)
            current=$j
            current_pid=$(daemon_pid "$(pair_label "$j")")
            current_role=$(plutil -extract UserName raw -o - "$(plist_path "$(pair_label "$j")")" 2>/dev/null) || current_role= ;;
    esac
    if [ -n "$current_pid" ] && [ "$current_role" = "$pair_role" ]; then
        new=$(other_slot "$current")
        label=$(pair_label "$new")
        plist=$(plist_path "$label")
        unload "system/$label"
        "${pair_service}_plist_$new" | root_file "$plist"
        sudo -u "$pair_role" rm -f "$(ready_path "$new")"
        pair_write_journal "start $new"
        sudo launchctl enable "system/$label"
        # A bootstrap reply can fail after launchd has loaded the job.
        if ! sudo launchctl bootstrap system "$plist" && ! loaded "system/$label"; then
            pair_abandon "$new"
            fail "cannot start the incoming $pair_service $label; the running one keeps serving"
        fi
        tries=0
        until pair_ready "$new"; do
            if [ "$tries" -ge "$pair_ready_tries" ] || daemon_failed "$label"; then
                pair_abandon "$new"
                fail "the incoming $pair_service $label did not become ready; the running one keeps serving (see the $pair_service daemon log)"
            fi
            tries=$((tries + 1))
            sleep 0.5
        done
        pair_switch "$new"
        echo "hgl-ai: $pair_service: handed over to $label; the outgoing one finishes its running $pair_work ($pair_status)"
        return 0
    fi
    [ "${1:-}" != handover ] || fail "the selected $pair_service daemon stopped; rerun hgl-ai $pair_service handover once it is running"
    new=${current:-a}
    for slot in a b; do unload "system/$(pair_label "$slot")"; done
    # The standby gets this account's plist too, disabled: not loaded at boot.
    other=$(other_slot "$new")
    sudo launchctl disable "system/$(pair_label "$other")"
    "${pair_service}_plist_$other" | root_file "$(plist_path "$(pair_label "$other")")"
    pair_write_journal "$new"
    "${pair_service}_plist_$new" | daemon "$(pair_label "$new")"
}

# Up to five minutes for hub connection and startup checks.
pair_ready_tries=600

# Remove the optional builder pair.
pair_remove() {
    for slot in a b; do
        label=$(pair_label "$slot")
        unload "system/$label"
        sudo rm -f "$(plist_path "$label")"
    done
    sudo rm -f "$pair_journal"
}
