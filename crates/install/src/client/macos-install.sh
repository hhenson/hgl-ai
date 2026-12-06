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
    if ! id -u "$name" >/dev/null 2>&1; then
        [ "$home" = "/Library/$name" ] && [ ! -e "$home" ] && [ ! -L "$home" ] ||
            fail "unexpected home for new account $name"
        return
    fi
    uid=$(id -u "$name")
    console_uid=$(stat -f %u /dev/console)
    [ "$uid" != 0 ] && [ "$uid" != "$(id -u)" ] && [ "$uid" != "$console_uid" ] || fail "unsafe UID for $name"
    groups=$(id -Gn "$name")
    [ -n "$groups" ] || fail "cannot verify groups for $name"
    case " $groups " in *" admin "*) fail "$name is an admin";; esac
    for svc in hub coord console slack; do
        plist=/Library/LaunchDaemons/io.github.hhenson.hgl-ai.$svc.plist
        if [ -e "$plist" ]; then
            server=$(plutil -extract UserName raw -o - "$plist")
            server_uid=$(id -u "$server")
            [ "$uid" != "$server_uid" ] || fail "$name runs the $svc service"
        fi
    done
    registered=$(dscl . -read "/Users/$name" NFSHomeDirectory)
    [ "$registered" = "NFSHomeDirectory: $home" ] || fail "home changed for $name"
    if [ -e "$home" ]; then
        check_home_owner "$name" "$home"
    else
        [ "$home" = "/Library/$name" ] && [ ! -L "$home" ] || fail "missing role home"
    fi
    sudo -u "$name" /bin/sh -c '[ ! -r "$1" ] && [ ! -x "$1" ]' sh "$owner_home" ||
        fail 'as the owner, run chmod 700 "$HOME" and check its ACLs'
}

separate_accounts() {
    if first=$(id -u "$1" 2>/dev/null) && second=$(id -u "$2" 2>/dev/null); then
        [ "$first" != "$second" ] || fail 'use separate seat and builder UIDs'
    fi
}

# `sysadminctl -roleAccount` refuses a role account without a UID in 450-499
# (hgl-ai#1252). Given the account list, print the first free UID, or nothing.
free_role_uid() {
    printf '%s\n' "$1" | awk '
        $2 >= 450 && $2 <= 499 { used[$2] = 1 }
        END {
            for (uid = 450; uid <= 499; uid++)
                if (!used[uid]) { print uid; exit }
            exit 1
        }'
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

loaded() {
    if sudo launchctl print "$1" >/dev/null 2>&1; then return 0; else status=$?; fi
    # launchctl's missing service/domain (including an offline GUI session).
    case "$status" in 3|113|125) return 1;; *) fail "cannot inspect $1 (exit $status)";; esac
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
    for svc in bridge builder; do
        label=io.github.hhenson.hgl-ai.$svc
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
    role=$1 log=$2
    check_log "$log"
    if [ -e "$log" ]; then
        sudo chmod -N "$log"
        sudo chmod 0600 "$log"
        old_uid=$(stat -f %u "$log")
        new_uid=$(id -u "$role")
        if [ "$old_uid" = "$new_uid" ]; then return; fi
        # The previous account may still have this inode open. Preserve its
        # output but give the new account a fresh file.
        previous=$(sudo mktemp "$log.previous.XXXXXX")
        sudo mv -f "$log" "$previous"
    fi
    sudo install -o "$role" -m 0600 /dev/null "$log"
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

# The builder's two LaunchDaemons (hgl-ai#1122). The script sets their labels
# (builder_label_a, _b) and the journal's path (builder_journal); builder_account
# names the account and its daemons' ready files. The root-owned journal names
# the selected daemon: "a", "b", "start X" (X starting, the other selected) or
# "switch X" (X was ready; the other retiring). A daemon that finds the other
# one selected when launchd (re)starts it exits 0 at once.
builder_status='`hgl-ai builder list`'
builder_busy=

builder_account() {
    builder_role=$1 builder_ready_a=$2 builder_ready_b=$3
}

builder_label() {
    case "$1" in a) echo "$builder_label_a" ;; b) echo "$builder_label_b" ;; esac
}
builder_other() {
    case "$1" in a) echo b ;; b) echo a ;; esac
}
ready_path() {
    case "$1" in a) echo "$builder_ready_a" ;; b) echo "$builder_ready_b" ;; esac
}

journal() {
    if [ -e "$builder_journal" ] || [ -L "$builder_journal" ]; then
        [ -f "$builder_journal" ] && [ ! -L "$builder_journal" ] || fail "unexpected builder journal"
        j=$(cat "$builder_journal")
        case "$j" in
            a|b|"start a"|"start b"|"switch a"|"switch b") echo "$j" ;;
            *) fail "invalid builder journal" ;;
        esac
    else
        echo legacy
    fi
}

set_journal() {
    log_directory "${builder_journal%/*}"
    printf '%s\n' "$1" | root_file "$builder_journal"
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

# Whether the builder daemon in slot $1 runs and has written its PID to its
# ready file.
builder_ready() {
    pid=$(daemon_pid "$(builder_label "$1")")
    [ -n "$pid" ] || return 1
    ready=$(sudo -u "$builder_role" cat "$(ready_path "$1")" 2>/dev/null) || return 1
    [ "$ready" = "$pid" ]
}

# The starting daemon in slot $1 failed: the incumbent stays selected.
builder_abandon() {
    label=$(builder_label "$1")
    sudo launchctl disable "system/$label"
    unload "system/$label"
    set_journal "$(builder_other "$1")"
}

# The daemon in slot $1 is ready: retire the other one, which finishes its
# running builds after SIGHUP and exits 0. Safe to replay.
builder_switch() {
    set_journal "switch $1"
    old=$(builder_label "$(builder_other "$1")")
    sudo launchctl disable "system/$old"
    if [ -n "$(daemon_pid "$old")" ]; then
        sudo launchctl kill HUP "system/$old" || [ -z "$(daemon_pid "$old")" ] ||
            fail "cannot signal the outgoing builder $old"
    else
        unload "system/$old"
    fi
    set_journal "$1"
}

# Before new configuration: finish or undo a handover an interrupted install
# journaled. While an outgoing builder drains, builder_busy is set and the
# running builder is left alone.
builder_prepare() {
    j=$(journal)
    case "$j" in
        "start "*)
            if builder_ready "${j#start }"; then
                builder_switch "${j#start }"
            else
                builder_abandon "${j#start }"
            fi ;;
        "switch "*) builder_switch "${j#switch }" ;;
    esac
    j=$(journal)
    [ "$j" != legacy ] || j=a
    if [ -n "$(daemon_pid "$(builder_label "$(builder_other "$j")")")" ]; then
        builder_busy=1
        echo "hgl-ai: builder: a handover is in progress; rerun this install, or hgl-ai builder handover, once the outgoing builder has finished ($builder_status)" >&2
    fi
}

# Start the builder from builder_plist_a or _b. A running builder of the same
# account hands over to the other daemon once that is ready; if it is not, the
# running one stays selected. Otherwise (the first install, a single daemon
# from before, a stopped builder, another account) the selected daemon
# restarts and the other is written disabled.
builder_daemon() {
    [ -z "$builder_busy" ] || return 0
    j=$(journal)
    current= current_pid= current_role=
    case "$j" in
        a|b)
            current=$j
            current_pid=$(daemon_pid "$(builder_label "$j")")
            current_role=$(plutil -extract UserName raw -o - "$(plist_path "$(builder_label "$j")")" 2>/dev/null) || current_role= ;;
    esac
    if [ -n "$current_pid" ] && [ "$current_role" = "$builder_role" ]; then
        new=$(builder_other "$current")
        label=$(builder_label "$new")
        plist=$(plist_path "$label")
        unload "system/$label"
        "builder_plist_$new" | root_file "$plist"
        sudo -u "$builder_role" rm -f "$(ready_path "$new")"
        set_journal "start $new"
        sudo launchctl enable "system/$label"
        sudo launchctl bootstrap system "$plist" || {
            builder_abandon "$new"
            fail "cannot start the incoming builder $label; the running one keeps serving"
        }
        tries=0
        until builder_ready "$new"; do
            if [ "$tries" -ge "$builder_ready_tries" ] || daemon_failed "$label"; then
                builder_abandon "$new"
                fail "the incoming builder $label did not become ready; the running one keeps serving (see the builder's daemon log)"
            fi
            tries=$((tries + 1))
            sleep 0.5
        done
        builder_switch "$new"
        echo "hgl-ai: builder: handed over to $label; the outgoing one finishes its running builds ($builder_status)"
        return 0
    fi
    new=${current:-a}
    for slot in a b; do unload "system/$(builder_label "$slot")"; done
    # The standby gets this account's plist too, disabled: not loaded at boot.
    other=$(builder_other "$new")
    sudo launchctl disable "system/$(builder_label "$other")"
    "builder_plist_$other" | root_file "$(plist_path "$(builder_label "$other")")"
    set_journal "$new"
    "builder_plist_$new" | daemon "$(builder_label "$new")"
}

# Up to five minutes for an incoming builder's hub connection and self-checks.
builder_ready_tries=600

# No builder on this host: both daemons and the journal go.
builder_remove() {
    for slot in a b; do
        label=$(builder_label "$slot")
        unload "system/$label"
        sudo rm -f "$(plist_path "$label")"
    done
    sudo rm -f "$builder_journal"
}
