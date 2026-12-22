# Sourced by the root helper and the one-time installer. Never source the profile.
set -efu
umask 077
root=/
cd "$root"
prefix=${root%/}
profile=$prefix/etc/hgl-ai/deploy.conf
base=$prefix/var/lib/hgl-ai-deploy
state=$base/private
binary=$prefix/usr/local/bin/hgl-ai
helper=$prefix/usr/local/sbin/hgl-ai-deploy
library=$prefix/usr/local/libexec/hgl-ai-deploy-common.sh
unit=$prefix/etc/systemd/system/hgl-ai-deploy.service
policy=$prefix/etc/sudoers.d/hgl-ai-deploy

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
    deploy_user= home= stage= operator= server= services= files= trains=
    while read -r key value arg extra || [ -n "$key" ]; do
        if [ "$key" = train ]; then
            account "$value"
            account "$arg"
            case $extra in ''|[.-]*|*[!a-z0-9_.-]*) die 'invalid train repository' ;; esac
            [ "${#extra}" -le 100 ] || die 'long train repository'
            trains="$trains $value:$arg:$extra"
            continue
        fi
        [ -z "$extra" ] || die 'extra field'
        case $key in
            server|service)
                account "$value"
                absolute "$arg"
                services="$services $value:$arg"
                if [ "$key" = server ]; then
                    [ -z "$server" ] || die 'duplicate server'
                    server=$value:$arg
                fi
                continue ;;
        esac
        [ -z "$arg" ] || die 'extra argument'
        case $key in
            deploy_user) account "$value"; deploy_user=$value ;;
            operator) account "$value"; operator=$value ;;
            home) absolute "$value"; home=$prefix$value ;;
            stage) absolute "$value"; stage=$prefix$value ;;
            file)
                case $value in
                    /usr/local/bin/hgl-ai|/usr/local/libexec/hgl-approve-and-merge|/usr/local/bin/hgl-buildwatch|/usr/local/bin/hgl-builder-step) ;;
                    *) die 'unexpected deployment target' ;;
                esac
                case " $files " in *" $prefix$value "*) die 'duplicate target' ;; esac
                files="$files $prefix$value" ;;
            '') ;;
            *) die 'unknown profile key' ;;
        esac
    done < "$profile"
    [ -n "$deploy_user" ] && [ -n "$home" ] && [ -n "$stage" ] && [ "$home" != "$stage" ] &&
        [ -n "$server" ] && [ -n "$operator" ] || die 'incomplete profile'
    case " $files " in *" $binary "*) ;; *) die 'missing binary' ;; esac
}

identities() {
    deploy_uid=$(/usr/bin/id -u "$deploy_user")
    operator_uid=$(/usr/bin/id -u "$operator")
    [ "$deploy_uid" != 0 ] && [ "$deploy_uid" != "$operator_uid" ] || die 'unsafe deploy user'
    for entry in $services; do
        uid=$(/usr/bin/id -u "${entry%%:*}")
        [ "$uid" != 0 ] && [ "$uid" != "$deploy_uid" ] && [ "$uid" != "$operator_uid" ] ||
            die 'roles overlap'
    done
    for train in $trains; do
        case " $services" in *" ${train%%:*}:"*) ;; *) die 'unknown train caller' ;; esac
        rest=${train#*:}
        uid=$(/usr/bin/id -u "${rest%%:*}")
        [ "$uid" != 0 ] && [ "$uid" != "$deploy_uid" ] && [ "$uid" != "$operator_uid" ] ||
            die 'unsafe lander'
    done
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

as_service() { run_probe normal "$@"; }

# The lifetime of the PID namespace is the timeout process's lifetime.
# Its exit also tears down descendants that created their own sessions.
run_probe() (
    mode=$1
    shift
    who=${1%%:*}
    shift
    record=$(/usr/bin/getent passwd "$who")
    uid=$(/usr/bin/id -u "$who")
    [ "$uid" != 0 ] && [ "$uid" != "$deploy_uid" ] || die 'unsafe service'
    service_home=$(printf '%s\n' "$record" | /usr/bin/cut -d: -f6)
    nnp=--no-new-privs
    if [ "$mode" = train ]; then
        # Only this fixed, installed read-only crossing may use setuid sudo.
        nnp=
        set -- /usr/bin/sudo -n -u "$1" -- "$prefix/usr/local/libexec/hgl-approve-and-merge" --check-train "$2"
    fi
    drop=/usr/bin/setpriv
    if [ "$mode" = builder ]; then drop=$state/setpriv; fi
    set -- /usr/bin/prlimit --fsize=8388608:8388608 -- \
        "$drop" --reuid="$uid" --regid="$(/usr/bin/id -g "$who")" --init-groups $nnp \
        /usr/bin/env -i HOME="$service_home" USER="$who" LOGNAME="$who" \
        PATH="$prefix/usr/local/bin:/usr/bin:/bin" XDG_RUNTIME_DIR="/run/user/$uid" \
        "$@"
    if [ "$mode" = wrapper ]; then
        # Exercise the actual script without importing a recipe or landing.
        # Only its private mount namespace sees the argument recorder.
        set -- /usr/bin/unshare --mount --propagation private /bin/sh -ec '
            /usr/bin/mount -n --bind "$1" "$2"
            shift 2
            exec "$@"
        ' sh "$probe/record-args" "$binary" "$@"
    elif [ "$mode" = builder ]; then
        # Keep the real UID drop at a root-private path. Only the call
        # from the unprivileged builder script should reach the recorder.
        : > "$drop"
        set -- /usr/bin/unshare --mount --propagation private /bin/sh -ec '
            /usr/bin/mount -n --bind /usr/bin/setpriv "$1"
            /usr/bin/mount -n --bind "$2" /usr/bin/setpriv
            shift 2
            exec "$@"
        ' sh "$drop" "$probe/record-args" "$@"
    fi
    # If the helper dies, unshare still holds the deployment lock until
    # namespace teardown. Close it only in the supervised command, before
    # the UID change, so a service cannot release or retain the lock.
    exec /usr/bin/unshare --pid --fork --kill-child \
        /usr/bin/timeout --signal=KILL 120 /bin/sh -ec 'exec "$@" 8<&- 9<&-' sh "$@" </dev/null 2>/dev/null
)

check_trains() {
    for train in $trains; do
        rest=${train#*:}
        run_probe train "${train%%:*}" "${rest%%:*}" "${rest#*:}" >/dev/null || return 1
    done
}

version() {
    /usr/bin/rm -f "$state/version"
    as_service "$1" "$2" --version > "$state/version" || die 'version failed'
    /usr/bin/jq -Rser 'capture("^hgl-ai [^[:space:]]+ \\((?<id>[0-9a-f]{12})\\)\\n?\\z").id' \
        "$state/version" || die 'missing build stamp'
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
