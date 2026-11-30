# Executed as the owner. Privileged steps use only system tools.
set -eu
PATH=/usr/bin:/bin:/usr/sbin:/sbin
export PATH
umask 077

fail() { echo "hgl-ai: $*" >&2; exit 1; }

# Recheck the source of any implicit account choice under the installation
# lock. A saved script must not revert a later change of owner or role.
verify_daemon() {
    plist=/Library/LaunchDaemons/$1.plist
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

create_account() {
    name=$1 home=$2
    if ! id -u "$name" >/dev/null 2>&1; then
        sudo sysadminctl -addUser "$name" -roleAccount -home "$home" -shell /usr/bin/false
        # sysadminctl may report errors with exit status zero.
        id -u "$name" >/dev/null || fail "could not create $name"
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

daemon() {
    label=$1
    dest=/Library/LaunchDaemons/$label.plist
    # The plist arrives on stdin. Only root can replace the staging file.
    sudo /bin/sh -eu -c '
        tmp=$(mktemp "$1.XXXXXX")
        trap '\''rm -f "$tmp"'\'' EXIT
        cat >"$tmp"
        chmod 0644 "$tmp"
        mv -f "$tmp" "$1"
    ' sh "$dest"
    sudo launchctl enable "system/$label"
    sudo launchctl bootstrap system "$dest"
}
