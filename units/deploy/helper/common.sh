# Installed beside the helper in a root-owned directory for ONE unit.
# Never source the profile. All paths and both labels are chosen by install.
set -efu
umask 077
root=/
cd "$root"
profile=$base/profile
state=$base/private
helper=$base/hgl-ai-deploy

die() { echo "deploy: $*" >&2; exit 1; }

# Check every directory entry, including ancestors. No symlink traversal.
protected() (
    path=$1
    kind=$2
    while [ "$path" != "$root" ]; do
        [ "$(/usr/bin/find "$path" -maxdepth 0 -type "$kind" -uid 0 ! -perm /022 -print)" = "$path" ] ||
            die "unprotected $path"
        kind=d
        path=$(/usr/bin/dirname -- "$path")
    done
)

account() {
    case $1 in ''|[!a-z_]*|*[!a-z0-9_-]*) die 'invalid account' ;; esac
}

absolute() {
    case $1 in /*) ;; *) die 'absolute path required' ;; esac
    case /$1/ in */../*|*/./*|*[!a-zA-Z0-9_./-]*) die 'invalid path' ;; esac
    case $1 in *//*|*/) die 'noncanonical path' ;; esac
}


read_profile() {
    protected "$profile" f
    deploy_user= stage= binary= manager= hands_over=
    while read -r key value extra || [ -n "$key" ]; do
        [ -z "$extra" ] || die 'extra field'
        case $key in
            deploy_user) account "$value"; deploy_user=$value ;;
            stage) absolute "$value"; stage=$value ;;
            binary) absolute "$value"; binary=$value ;;
            manager) absolute "$value"; manager=$value; protected "$manager" f ;;
            hands_over) [ "$value" = yes ] || die 'hands_over takes yes'; hands_over=yes ;;
            '') ;;
            *) die 'unknown profile key' ;;
        esac
    done < "$profile"
    [ -n "$deploy_user" ] && [ -n "$stage" ] && [ -n "$binary" ] || die 'incomplete profile'
    deploy_uid=$(/usr/bin/id -u "$deploy_user")
    [ "$deploy_uid" != 0 ] || die 'unsafe deploy user'
    files=$binary
}

private_dir() {
    protected "$(/usr/bin/dirname "$1")" d
    [ -d "$1" ] && [ ! -L "$1" ] &&
        [ "$(/usr/bin/stat -c %u:%a "$1")" = "$deploy_uid:700" ] || die "unsafe $1"
}

lock_state() {
    protected "$state" d
    [ "$(/usr/bin/stat -c %a "$state")" = 700 ] || die 'unsafe state'
    exec 9< "$state"
    /usr/bin/flock -n 9 || die 'busy'
}

# All destinations are existing root-owned executables. The manifest binds
# the checked bytes to the exact policy, including the service list.
manifest() (
    /usr/bin/sha256sum "$profile"
    for dest in $files; do
        file=$dest
        if [ -n "$1" ]; then file=$1/${dest##*/}; fi
        protected "$file" f
        [ "$(/usr/bin/stat -c %a "$file")" = 755 ] || die "wrong mode $file"
        hash=$(/usr/bin/sha256sum "$file")
        printf '%s  %s\n' "${hash%% *}" "$dest"
    done
)

match_set() {
    actual=$(manifest "$1")
    expected=$(/usr/bin/cat "$2/digests")
    [ "$actual" = "$expected" ] || die 'digest mismatch or incomplete deployment'
}

# A full fsync of each file or directory, so modes and renames last too. uutils
# sync has no such form: with no flag it syncs every filesystem and waits for
# unrelated writes, and -d is fdatasync. Its Ubuntu package requires gnusync.
# Elsewhere sync is GNU's, or a slower sync of everything.
fsync_tool=/usr/bin/gnusync
[ -x "$fsync_tool" ] || fsync_tool=/usr/bin/sync
fsync() { "$fsync_tool" -- "$@"; }

sync_set() {
    for dest in $files; do fsync "$1/${dest##*/}"; done
    fsync "$1/digests" "$1"
}

publish_phase() {
    printf '%s\n' "$2" > "$1/phase.tmp"
    fsync "$1/phase.tmp"
    /usr/bin/mv -Tf "$1/phase.tmp" "$1/phase"
    fsync "$1"
}

current() {
    live=$state/$(/usr/bin/readlink "$state/live")
    last=$(/usr/bin/tail -n 1 "$live/journal")
    phase=$(/usr/bin/cat "$live/phase")
    read -r action installed over previous <<EOF
$last
EOF
    case $action in
        bootstrap|install) active=$live/new ;;
        rollback) active=$live/old ;;
        *) die 'bad journal' ;;
    esac
}


# A/B journal shared with the service manager. A replay resumes at the
# recorded slot. The manager is fixed by install, never part of an artifact.
select_slot() {
    printf '%s\n' "$1" > "$state/slot.tmp"
    fsync "$state/slot.tmp"
    /usr/bin/mv -Tf "$state/slot.tmp" "$state/slot"
    fsync "$state"
}

digest() {
    sum=$(/usr/bin/sha256sum "$1")
    printf '%s\n' "${sum%% *}"
}

# A unit that hands over is told by the program that its process runs. A script runs as
# its interpreter, whatever its version, so FILE has to be a program itself.
native() {
    [ "$(/usr/bin/head -c 4 "$1" | /usr/bin/od -An -tx1 | /usr/bin/tr -d ' \n')" = 7f454c46 ] ||
        die "$1 is no ELF program, which a unit with hands_over must be"
}

# For a unit that hands over. A process that runs the version just rolled back has
# to go, whether the switch or a crash of the old one started it. One that runs the
# version put back has work under way, and is left alone. What it runs says which,
# not when it started: a slot can start at any moment of a replacement. So a
# repeated `abandon` does nothing more.
put_back() {
    if [ -z "$hands_over" ]; then "$manager" restore "$1"; return; fi
    rejected= good=
    if [ "$action" = rollback ]; then
        rejected=$(digest "$live/new/${binary##*/}")
        good=$(digest "$live/old/${binary##*/}")
    fi
    "$manager" keep "$1" "$rejected" "$good"
}

# The agent notes in its stage that the new process still stands by, as the handoff that
# the switch asked for can have failed. Without that note nothing is signalled: to most
# programs a second stop signal says to cut their work short.
ask_again() {
    [ -e "$stage/again" ] || return 0
    private_dir "$stage"
    /usr/bin/rm -f -- "$stage/again"
    "$manager" again "$1" "$2"
}
pair() {
    [ -n "$manager" ] || die 'not a service'
    retire=retire abandon=abandon
    [ -z "$hands_over" ] || retire=release abandon=cut
    selection=$(/usr/bin/cat "$state/slot")
    case $selection in
        a|'start a'|'switch a') incoming=a; old=b ;;
        b|'start b'|'switch b') incoming=b; old=a ;;
        *) die 'bad selection' ;;
    esac
    case $1 in
        selection) printf '%s\n' "$selection" ;;
        start-a|start-b)
            [ "$selection" = "$incoming" ] && [ "$1" = "start-$old" ] || die 'stale selection'
            "$manager" settled "$incoming" "$old"
            select_slot "start $old"
            "$manager" start "$old" ;;
        drain)
            if [ "$selection" = "$incoming" ]; then
                ask_again "$old" "$incoming"
            else
                "$manager" ready "$incoming"
                select_slot "switch $incoming"
                "$manager" "$retire" "$old" "$incoming"
                select_slot "$incoming"
            fi
            # `pending` while the old process works on. Any other has ended by now.
            [ -z "$hands_over" ] || "$manager" works "$old" "$incoming" ;;
        abandon)
            case $selection in
                "start "*) "$manager" "$abandon" "$incoming"; select_slot "$old"; incoming=$old ;;
                # A cut-off drain. The old slot can be stopped already, so
                # finish the switch. The new one can be down. It starts below,
                # from the binary that was put back.
                "switch "*) "$manager" "$retire" "$old" "$incoming"; select_slot "$incoming" ;;
            esac
            put_back "$incoming" ;;
    esac
}
