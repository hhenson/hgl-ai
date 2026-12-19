#!/usr/bin/env -S -i /bin/sh
# One owner session for the hub host's pending root steps (hgl-ai#2371):
# review-recipe staging, the lander (switched off), the deploy account and
# helper, the grants reload, then the checks. Run as root from a reviewed,
# protected checkout:
#
#   bootstrap.sh plan PROFILE    show what apply would change; change nothing
#   bootstrap.sh apply PROFILE   change it; a second run changes nothing
#   bootstrap.sh verify          the checks alone
#
# Only the lander's Forge token is asked for, when its file is missing.
# docs/install-profiles.md "Hub bootstrap" has the profile and each way back.
set -efu
export PATH=/usr/sbin:/usr/bin:/sbin:/bin
umask 077
here=$(CDPATH='' cd -- "$(/usr/bin/dirname -- "$0")" && pwd)

root=/
hgl=/usr/local/bin/hgl-ai
systemctl=/usr/bin/systemctl
visudo=/usr/sbin/visudo
sudo=/usr/bin/sudo
setpriv=/usr/bin/setpriv
deploy_installer=$here/install.sh
deploy_common=$here/common.sh

cd "$root"
top=$(pwd)
prefix=${root%/}
etc=$prefix/etc/hgl-ai
profile=$etc/bootstrap.conf
landing=$etc/landing.toml
state=$prefix/var/lib/hgl-ai-bootstrap
units=$prefix/etc/systemd/system
sudoers_d=$prefix/etc/sudoers.d
lander_unit=$units/hgl-ai-lander.service
deploy_unit=hgl-ai-deploy.service
helper=/usr/local/libexec/hgl-approve-and-merge
begin='# hgl-ai bootstrap: forge_install tables'
end='# end hgl-ai bootstrap'
# The first repository the lander serves (hgl-ai#2153); checked before its switch.
first=hgl-ai

mode=
step=
changed=0
failed=0
echo_off=

die() { echo "bootstrap: $*" >&2; exit 1; }
say() { printf '%s\n' "$*"; }

# A failed step stops the script; the trap says which. Steps before it are done.
finish() {
    rc=$?
    if [ -n "$echo_off" ]; then /usr/bin/stty echo < /dev/tty || true; fi
    if [ "$rc" != 0 ] && [ -n "$step" ]; then
        say "FAILED at step: $step. Nothing after it ran; see its way back in the docs." >&2
    fi
    exit "$rc"
}
trap finish EXIT
trap 'exit 130' INT TERM HUP

# Report a change, or what apply would change. Returns 1 in plan mode.
change() {
    changed=$((changed + 1))
    if [ "$mode" = plan ]; then
        say "  would change: $*"
        return 1
    fi
    say "  changed: $*"
}
same() { say "  unchanged: $*"; }

account() {
    case $1 in ''|[!a-z_]*|*[!a-z0-9_.-]*) die "invalid account: $1" ;; esac
}

absolute() {
    case $1 in /*) ;; *) die "absolute path required: $1" ;; esac
    case /$1/ in */../*|*/./*|*[!a-zA-Z0-9_./-]*) die "invalid path: $1" ;; esac
    case $1 in *//*|*/) die "noncanonical path: $1" ;; esac
}

# Root-owned and not group- or world-writable, every ancestor too.
protected() (
    path=$1
    kind=$2
    while [ "$path" != "$root" ] && [ "$path" != . ]; do
        [ "$(/usr/bin/find "$path" -maxdepth 0 -type "$kind" -uid 0 ! -perm /022 -print)" = "$path" ] ||
            die "unprotected $path"
        kind=d
        path=$(/usr/bin/dirname -- "$path")
    done
)

# The lander may traverse the state directory to check a candidate configuration;
# every file in it is private (umask 077).
ensure_state() {
    [ -d "$state" ] || /usr/bin/mkdir -m 0711 "$state"
    protected "$state" d
}

# What this script made or replaced, for the way back: only these are undone.
record() {
    ensure_state
    /usr/bin/grep -qxF -- "$1" "$state/created" 2>/dev/null || printf '%s\n' "$1" >> "$state/created"
}

# Keep a file this script replaces, once, under its path with / as _.
saved_copy() { printf '%s/saved/%s\n' "$state" "$(printf '%s' "${1#"$prefix"}" | /usr/bin/tr / _)"; }

keep() {
    ensure_state
    [ -d "$state/saved" ] || /usr/bin/mkdir -m 0700 "$state/saved"
    saved=$(saved_copy "$1")
    if [ -f "$1" ] && [ ! -e "$saved" ]; then
        /usr/bin/cp -p "$1" "$saved"
        say "  saved: $1"
    fi
}

# A non-root account that exists.
login() {
    account "$1"
    uid=$(/usr/bin/id -u "$1" 2>/dev/null) || die "no account $1"
    [ "$uid" != 0 ] || die "root cannot be $2"
}

home_of() { /usr/bin/getent passwd "$1" | /usr/bin/cut -d: -f6; }

# Run as another account with a clean environment, as its unit would. With
# $recorder set, the run sees it in place of the staging helper; only its
# private mount namespace does (as common.sh's wrapper probe).
recorder=
as_user() {
    who=$1
    shift
    set -- "$setpriv" --reuid="$(/usr/bin/id -u "$who")" --regid="$(/usr/bin/id -g "$who")" --init-groups \
        /usr/bin/env -i HOME="$(home_of "$who")" USER="$who" LOGNAME="$who" \
        PATH=/usr/local/bin:/usr/bin:/bin "$@"
    if [ -n "$recorder" ]; then
        set -- /usr/bin/unshare --mount --propagation private /bin/sh -ec '
            /usr/bin/mount -n --bind "$1" "$2"
            shift 2
            exec "$@"
        ' sh "$recorder" "$prefix$helper" "$@"
    fi
    "$@"
}

# The lander's own, not a link, and writable by no one else.
lander_owned() {
    [ "$(/usr/bin/find "$1" -maxdepth 0 -type "$2" -user "$lander" ! -perm /022 -print)" = "$1" ] ||
        die "unsafe $1"
}

# A private directory of the lander's under its home, every component checked
# from the home down; the lander makes missing ones 0700, root writes nothing there.
private_dir() {
    lander_owned "$lander_home" d
    [ "$1" != "$lander_home" ] || return 0
    case $1 in "$lander_home"/*) ;; *) die "$1 is outside the lander home" ;; esac
    private_dir_parent=$(/usr/bin/dirname "$1")
    private_dir "$private_dir_parent"
    if [ ! -e "$1" ] && [ ! -L "$1" ]; then
        as_user "$lander" /usr/bin/mkdir -m 0700 "$1"
    fi
    lander_owned "$1" d
}

# Write standard input to $1 by one rename, with owner $2 and mode $3.
publish() {
    tmp=$1.bootstrap.$$
    /usr/bin/cat > "$tmp"
    /usr/bin/chown "$2" "$tmp"
    /usr/bin/chmod "$3" "$tmp"
    /usr/bin/mv -f "$tmp" "$1"
}

# Values that go into landing.toml as TOML strings: no quote, backslash,
# space or control character can reach it.
plain() {
    case $2 in ''|-*|*[!a-zA-Z0-9@:/._~{}-]*) die "invalid $1" ;; esac
}

# The deploy rows go to deploy.conf as they are, after the deploy parser
# (packaging/hub-deploy/common.sh) accepts them; the other rows are this script's.
read_profile() {
    deploy_rows= operator= controller= controller_seat= token= mirror_host= admin_cred= server= server_config=
    forge_product= forge_version= forge_binary= forge_profile= forge_key= forge_user=
    mirror_url= off_host_dir= deploy_user= deploy_home= deploy_stage=
    while read -r key value arg extra || [ -n "$key" ]; do
        case $key in
            ''|'#'*) continue ;;
            deploy_user|home|stage|service|train|file)
                deploy_rows="$deploy_rows$key $value${arg:+ $arg}${extra:+ $extra}
"
                case $key in
                    deploy_user) deploy_user=$value ;;
                    home) deploy_home=$value ;;
                    stage) deploy_stage=$value ;;
                esac
                continue ;;
        esac
        case $key in
            server|forge|backup) ;;
            *) [ -z "$arg" ] || die "extra argument after $key" ;;
        esac
        case $key in
            forge) ;;
            *) [ -z "$extra" ] || die "extra argument after $key" ;;
        esac
        case $key in
            operator)
                login "$value" operator; operator=$value
                deploy_rows="${deploy_rows}operator $value
" ;;
            server)
                login "$value" server; absolute "$arg"; server=$value; server_config=$arg
                deploy_rows="${deploy_rows}server $value $arg
" ;;
            controller) login "$value" controller; controller=$value ;;
            # The bridge passes its seat, not its login, as the helper's last argument.
            controller_seat)
                case $value in [a-z0-9]*) ;; *) die 'invalid controller_seat' ;; esac
                case $value in *[!a-z0-9_-]*|?????????????????????????????????*) die 'invalid controller_seat' ;; esac
                controller_seat=$value ;;
            lander_token) absolute "$value"; token=$value ;;
            mirror_host)
                case $value in ''|-*|*[!a-zA-Z0-9.:-]*) die 'invalid mirror_host' ;; esac
                mirror_host=$value ;;
            admin_credential) absolute "$value"; admin_cred=$value ;;
            forge)
                case $value in ''|[.-]*|*[!a-z0-9._-]*) die 'invalid forge product' ;; esac
                case $arg in *[!0-9.]*|.*|*.|*..*|*.*.*.*) die 'invalid forge version' ;; esac
                case $arg in [0-9]*.[0-9]*.[0-9]*) ;; *) die 'invalid forge version' ;; esac
                absolute "$extra"
                forge_product=$value forge_version=$arg forge_binary=$extra ;;
            forge_profile)
                case $value in ''|[.-]*|*[!a-zA-Z0-9._-]*) die 'invalid forge_profile' ;; esac
                forge_profile=$value ;;
            forge_attestation_key)
                case $value in U*) ;; *) die 'invalid forge_attestation_key' ;; esac
                case $value in *[!A-Z0-9]*) die 'invalid forge_attestation_key' ;; esac
                forge_key=$value ;;
            lander_forge_user)
                case $value in ''|[.-]*|*[!a-z0-9._-]*) die 'invalid lander_forge_user' ;; esac
                forge_user=$value ;;
            backup)
                plain mirror_url "$value"
                case $value in *'{repo}'*) ;; *) die 'mirror_url needs {repo}' ;; esac
                case $arg in *'{'*|*'}'*|*/../*) die 'invalid off_host_dir' ;; esac
                plain off_host_dir "$arg"
                mirror_url=$value off_host_dir=$arg ;;
            *) die "unknown profile key: $key" ;;
        esac
    done < "$1"
    [ -n "$operator" ] && [ -n "$controller" ] && [ -n "$controller_seat" ] && [ -n "$token" ] && [ -n "$mirror_host" ] &&
        [ -n "$server" ] && [ -n "$admin_cred" ] && [ -n "$forge_product" ] && [ -n "$forge_key" ] &&
        [ -n "$forge_user" ] && [ -n "$mirror_url" ] && [ -n "$forge_profile" ] || die 'incomplete profile'
    # The deploy installer's own parser, on the rows deploy.conf will hold.
    printf '%s' "$deploy_rows" | (
        . "$deploy_common"
        cd "$top"
        protected() { :; }
        profile=/dev/stdin
        read_profile
    ) || die 'the deploy rows are refused by the deploy parser'
}

# The three tables the lander needs, rendered from the typed profile rows: the
# token file is lander_token, the role is the lander's, and nothing else.
render_tables() {
    printf '[forge_install]\nproduct = "%s"\nlts_line = "%s"\nversion = "%s"\n' \
        "$forge_product" "${forge_version%%.*}" "$forge_version"
    # The lander serves only a Forgejo profile of [forge] (its preflight refuses others).
    printf 'profile = "%s"\n' "$forge_profile"
    printf 'binary = "%s"\nattestation_key = "%s"\n\n' "$forge_binary" "$forge_key"
    printf '[forge_install.credential]\nuser = "%s"\nrole = "lander"\nfile = "%s"\n\n' "$forge_user" "$token"
    printf '[forge_install.backup]\nmirror_url = "%s"\noff_host_dir = "%s"\n' "$mirror_url" "$off_host_dir"
}

# The lander's account comes from the installed binary's install profile,
# through the same renderer a system install uses, run as the server account.
lander_account() {
    unit_text=$(as_user "$server" "$hgl" server install --print-lander-unit) ||
        die 'the installed hgl-ai cannot render the lander unit; deploy landed main first'
    lander=$(printf '%s\n' "$unit_text" | /usr/bin/sed -n 's/^User=//p')
    login "$lander" lander
    lander_home=$prefix$(home_of "$lander")
}

# What every run and verify rely on: root-owned, unwritable by anyone else.
check_paths() {
    for dir in "$etc" "$sudoers_d" "$units"; do protected "$dir" d; done
    protected "$hgl" f
    protected "$prefix$helper" f
    protected "$deploy_installer" f
    protected "$deploy_common" f
    [ ! -e "$state" ] || protected "$state" d
}

# 1. The profile, kept root-owned. Apply reads the root copy, never the
# operator's file again, and prints it.
step_profile() {
    step=profile
    say "1. profile"
    check_paths
    if [ -f "$profile" ] || [ -L "$profile" ]; then
        protected "$profile" f
        /usr/bin/cmp -s "$1" "$profile" ||
            die "a different profile is installed at $profile; remove it to replace it"
        read_profile "$profile"
        lander_account
        same "$profile"
    elif [ "$mode" = plan ]; then
        read_profile "$1"
        lander_account
        change "install $profile" || true
    else
        publish "$profile.new" root:root 0600 < "$1"
        read_profile "$profile.new"
        lander_account
        /usr/bin/mv -f "$profile.new" "$profile"
        change "install $profile:"
        record "created ${profile#"$prefix"}"
        /usr/bin/sed 's/^/    /' "$profile"
    fi
}

# 2. Sudoers: review-recipe staging from the controller's own login (hgl-ai#2248).
review_policy() {
    printf 'Defaults!%s env_reset, !setenv\n' "$helper"
    printf '%s ALL=(%s) NOPASSWD: NOSETENV: %s --review-recipe *\n' "$controller" "$lander" "$helper"
}

# The operator starts and stops the lander and deploy units; their
# configuration stays root's (hgl-ai#2356, conflict 14).
units_policy() {
    for unit in hgl-ai-lander.service "$deploy_unit"; do
        for verb in start stop restart enable disable; do
            printf '%s ALL=(root) NOPASSWD: NOSETENV: /usr/bin/systemctl %s %s\n' "$operator" "$verb" "$unit"
        done
    done
}

install_policy() {
    name=$1
    shift
    dest=$sudoers_d/$name
    text=$("$@")
    if [ -f "$dest" ] && printf '%s\n' "$text" | /usr/bin/cmp -s - "$dest"; then
        same "$dest"
    elif change "write $dest"; then
        ensure_state
        printf '%s\n' "$text" > "$state/$name.new"
        "$visudo" -cf "$state/$name.new" >/dev/null || die "visudo refused $name"
        if [ -e "$dest" ] || [ -L "$dest" ]; then
            keep "$dest"
            record "replaced ${dest#"$prefix"}"
        else
            record "created ${dest#"$prefix"}"
        fi
        publish "$dest" root:root 0440 < "$state/$name.new"
        /usr/bin/rm -f "$state/$name.new"
    fi
}

step_policies() {
    step=sudoers
    say "2. sudoers"
    install_policy hgl-ai-review-recipe review_policy
    install_policy hgl-ai-units units_policy
}

# The marked tables in landing.toml are the profile's, as rendered.
tables_installed() {
    [ "$(/usr/bin/sed -n "/^$begin\$/,/^$end\$/p" "$landing" | /usr/bin/sed '1d;$d')" = "$(render_tables)" ]
}

# Append the tables to landing.toml once the lander's own check accepts the result.
add_tables() {
    ensure_state
    [ -f "$state/landing.toml.before" ] || /usr/bin/cp -p "$landing" "$state/landing.toml.before"
    # The lander checks the candidate as it will read it, from a directory
    # it may only traverse.
    [ -d "$state/check" ] || /usr/bin/mkdir -m 0711 "$state/check"
    protected "$state/check" d
    candidate=$state/check/landing.toml
    owner=$(/usr/bin/stat -c %U:%G "$landing")
    perms=$(/usr/bin/stat -c %a "$landing")
    { /usr/bin/cat "$landing"; printf '\n%s\n%s\n%s\n' "$begin" "$tables" "$end"; } |
        publish "$candidate" "$owner" "$perms"
    # The existing text is kept byte for byte. The tables add only the three
    # [forge_install] headers and quoted plain values, and TOML refuses a
    # repeated table or key, so the gates, the repositories and every runner
    # switch read as before.
    /usr/bin/cmp -s -n "$(/usr/bin/stat -c %s "$landing")" "$landing" "$candidate" ||
        die "the candidate does not keep $landing"
    as_user "$lander" "$hgl" config check "$candidate" ||
        die "the landing configuration with the new tables does not check"
    publish "$landing" "$owner" "$perms" < "$candidate"
    /usr/bin/rm -f "$candidate"
    record "added the forge_install tables to ${landing#"$prefix"}"
}

# 3. The lander: landing tables, its Forge token, its mirror key, its unit.
step_lander() {
    step=lander
    say "3. lander (switched off)"
    protected "$landing" f
    tables=$(render_tables)
    if /usr/bin/grep -qxF "$begin" "$landing"; then
        tables_installed || die "the bootstrap tables in $landing differ from the profile's; reconcile by hand"
        same "$landing tables"
    elif /usr/bin/grep -q '^[[:space:]]*\[[[:space:]]*forge_install' "$landing"; then
        die "$landing already has [forge_install] tables; reconcile by hand"
    else
        rc=0
        change "add the forge_install tables to $landing:" || rc=1
        printf '%s\n' "$tables" | /usr/bin/sed 's/^/    /'
        [ "$rc" = 1 ] || add_tables
    fi

    case $token in "$(home_of "$lander")"/*) ;; *) die 'lander_token must be in the lander home' ;; esac
    file=$prefix$token
    if [ -e "$file" ] || [ -L "$file" ]; then
        private_dir "$(/usr/bin/dirname "$file")"
        [ -s "$file" ] && [ ! -L "$file" ] &&
            [ "$(/usr/bin/stat -c %U:%a "$file")" = "$lander:600" ] ||
            die "$token is not a private non-empty file of $lander"
        same "lander Forge token"
    elif change "lander Forge token (asked for now)"; then
        private_dir "$(/usr/bin/dirname "$file")"
        [ -r /dev/tty ] || die 'no terminal to read the lander Forge token on'
        printf 'Forge token of the lander account (input hidden): ' > /dev/tty
        echo_off=1
        /usr/bin/stty -echo < /dev/tty
        IFS= read -r secret < /dev/tty || secret=
        /usr/bin/stty echo < /dev/tty
        echo_off=
        printf '\n' > /dev/tty
        [ -n "$secret" ] || die 'empty token'
        # The lander writes it: a fresh private file, then a link that never
        # replaces one.
        printf '%s\n' "$secret" | as_user "$lander" /bin/sh -c \
            'umask 077; t=$(mktemp "$1.XXXXXX") || exit 1; cat > "$t" && ln "$t" "$1"; rc=$?; rm -f "$t"; exit "$rc"' \
            sh "$file" || die "could not write $token"
        secret=
        record "created token $token"
    fi

    ssh=$lander_home/.ssh
    if [ -e "$ssh" ] || [ -L "$ssh" ]; then private_dir "$ssh"; fi
    if [ -e "$ssh/id_ed25519" ] || [ -L "$ssh/id_ed25519" ]; then
        lander_owned "$ssh/id_ed25519" f
        same "lander mirror key"
    elif change "lander mirror key"; then
        private_dir "$ssh"
        as_user "$lander" /usr/bin/ssh-keygen -q -t ed25519 -N '' -C hgl-ai-lander-mirror \
            -f "$ssh/id_ed25519"
        record "created key ${ssh#"$prefix"}/id_ed25519"
    fi
    known=$(/usr/bin/ssh-keygen -F "$mirror_host" -f "$prefix/root/.ssh/known_hosts" | /usr/bin/grep -v '^#' || true)
    [ -n "$known" ] || die "root knows no host key for $mirror_host"
    if [ -e "$ssh/known_hosts" ] || [ -L "$ssh/known_hosts" ]; then lander_owned "$ssh/known_hosts" f; fi
    if [ -f "$ssh/known_hosts" ] && /usr/bin/ssh-keygen -F "$mirror_host" -f "$ssh/known_hosts" >/dev/null; then
        same "lander known_hosts"
    elif change "lander known_hosts entry for $mirror_host"; then
        printf '%s\n' "$known" | as_user "$lander" /bin/sh -c 'cat >> "$1"' sh "$ssh/known_hosts"
        record "added known_hosts entry for $mirror_host"
    fi

    # A reload owed by an earlier run that stopped before it is still owed.
    pending=$state/reload-pending
    if [ -L "$lander_unit" ]; then
        say "  kept: $lander_unit is a link (as a system install keeps it)"
    elif [ ! -e "$lander_unit" ]; then
        if change "$lander_unit, disabled"; then
            ensure_state
            : > "$pending"
            printf '%s\n' "$unit_text" | publish "$lander_unit" root:root 0644
            record "created unit ${lander_unit#"$prefix"}"
        fi
    elif printf '%s\n' "$unit_text" | /usr/bin/cmp -s - "$lander_unit"; then
        same "$lander_unit"
    else
        say "  kept: $lander_unit differs from the rendered unit (hand edits are kept)"
    fi
    loaded=$("$systemctl" show -p NeedDaemonReload --value hgl-ai-lander.service 2>/dev/null || true)
    if [ -e "$pending" ] || [ "$loaded" = yes ]; then
        if change "systemd daemon-reload"; then
            "$systemctl" daemon-reload
            /usr/bin/rm -f "$pending"
        fi
    fi
}

# 4. Grants reload and stream provisioning, as the server account. Done once
# for each registry, binary and server configuration; a later run skips it.
# The evidence is one line each. Apply prints the digest of the registry it made
# the hub serve under the registry lock, which writers hold from their load until
# the hub serves the result; a later read takes the lock shared. The lock file is
# opened, never created: plan writes nothing. A failed read is no evidence.
sum_of() {
    if [ -f "$2" ]; then
        sum=$(/usr/bin/sha256sum < "$2") || return 1
        printf '%s %s\n' "$1" "${sum%% *}"
    elif [ -e "$2" ] || [ -L "$2" ]; then
        return 1
    else
        printf '%s absent\n' "$1"
    fi
}

registry_now() {
    data=$(as_user "$server" env HGL_AI_CONFIG="$server_config" "$hgl" config path data-dir) || return 1
    absolute "$data"
    as_user "$server" /bin/sh -c '
        if [ -e "$1" ]; then exec 9< "$1" || exit 1; /usr/bin/flock -s 9 || exit 1; fi
        if [ -f "$2" ]; then
            sum=$(/usr/bin/sha256sum < "$2") || exit 1
            echo "registry ${sum%% *}"
        elif [ -e "$2" ] || [ -L "$2" ]; then exit 1
        else echo registry absent
        fi' sh "$prefix$data/hub-users.lock" "$prefix$data/hub-users.toml"
}

other_inputs() {
    binary=$(sum_of binary "$hgl") && config=$(sum_of config "$prefix$server_config") || return 1
    printf '%s\n%s\n' "$binary" "$config"
}

# Always in a command substitution: a refused path ends only that.
grants_inputs() {
    registry=$(registry_now) && others=$(other_inputs) || return 1
    printf '%s\n%s\n' "$registry" "$others"
}

# Complete evidence: registry, binary and configuration, each a digest (or absent).
complete() {
    printf '%s\n' "$1" | /usr/bin/awk '
        BEGIN { want[1] = "registry"; want[2] = "binary"; want[3] = "config" }
        NF != 2 || $1 != want[NR] { bad = 1 }
        !($2 == "absent" && NR != 2) && (length($2) != 64 || $2 ~ /[^0-9a-f]/) { bad = 1 }
        END { exit bad || NR != 3 }'
}

# Provisioning evidence: complete, published after init, for these inputs.
grants_recorded() {
    [ -f "$state/grants.done" ] || return 1
    recorded=$(/usr/bin/cat "$state/grants.done") || return 1
    complete "$recorded" && [ "$recorded" = "$1" ]
}

grants_done() {
    now=$(grants_inputs) && complete "$now" && grants_recorded "$now"
}

step_grants() {
    step=grants
    say "4. grants reload and streams"
    inputs=$(grants_inputs) && complete "$inputs" ||
        die 'cannot read the hub registry, binary or server configuration'
    if grants_recorded "$inputs"; then
        same "hub grants and streams (done for this registry, binary and configuration)"
        return
    fi
    change "server user apply and init as $server" || return 0
    # Listed before the reload, so a failed apply or init has its way back.
    record "reloaded hub grants"
    /usr/bin/rm -f "$state/grants.done"
    out=$(as_user "$server" env HGL_AI_CONFIG="$server_config" "$hgl" server user apply \
        --print-registry-digest) || { printf '%s\n' "$out"; die 'server user apply failed'; }
    printf '%s\n' "$out" | /usr/bin/sed '$d'
    # Apply may itself rewrite the registry (finishing pending removals): the
    # evidence holds what the hub serves now, not what was read before.
    evidence=$(printf '%s\n' "$out" | /usr/bin/tail -n 1; printf '%s\n' "$inputs" | /usr/bin/sed 1d)
    complete "$evidence" || die 'server user apply printed no registry digest'
    as_user "$server" env HGL_AI_CONFIG="$server_config" HGL_AI_HUB_CREDENTIAL="$admin_cred" "$hgl" init
    # A change after apply let go of its lock (another writer's unserved save, a
    # new binary or configuration) is not what was provisioned.
    now=$(grants_inputs) || die 'cannot read the hub registry, binary or server configuration after init'
    [ "$now" = "$evidence" ] ||
        die 'the hub registry, binary or server configuration changed during the grants step; run apply again'
    printf '%s\n' "$evidence" | publish "$state/grants.done" root:root 0600
}

# 5. The deploy account, helper, sudoers and disabled unit (hgl-ai#2159).
# What the deploy installer writes: files, then directories.
deploy_paths() {
    printf '%s\n' "$etc/deploy.conf" "$prefix/usr/local/libexec/hgl-ai-deploy-common.sh" \
        "$prefix/usr/local/sbin/hgl-ai-deploy" "$units/$deploy_unit" "$sudoers_d/hgl-ai-deploy" \
        "$prefix/var/lib/hgl-ai-deploy/private" "$prefix/var/lib/hgl-ai-deploy" \
        "$prefix$deploy_home" "$prefix$deploy_stage"
}

deploy_conf_installed() {
    [ -f "$etc/deploy.conf" ] && printf '%s' "$deploy_rows" | /usr/bin/cmp -s - "$etc/deploy.conf"
}

# Before the installer runs: which of its paths and its account exist; files kept.
deploy_before() {
    deploy_existed=
    for path in $(deploy_paths); do
        if [ -e "$path" ] || [ -L "$path" ]; then
            deploy_existed="$deploy_existed $path "
            [ -d "$path" ] || keep "$path"
        fi
    done
    deploy_account=
    if /usr/bin/id "$deploy_user" > /dev/null 2>&1; then deploy_account=1; fi
}

# After it ran, or stopped: each path it made or changed, one line each.
deploy_records() {
    for path in $(deploy_paths); do
        case $deploy_existed in
            *" $path "*)
                if [ -f "$path" ] && ! /usr/bin/cmp -s "$path" "$(saved_copy "$path")"; then
                    record "replaced ${path#"$prefix"}"
                fi ;;
            *)
                if [ -e "$path" ] || [ -L "$path" ]; then record "created ${path#"$prefix"}"; fi ;;
        esac
    done
    if [ -z "$deploy_account" ] && /usr/bin/id "$deploy_user" > /dev/null 2>&1; then
        record "created account $deploy_user"
    fi
}

step_deploy() {
    step=deploy
    say "5. deploy account and helper (unit disabled)"
    # The installer refuses a different deploy.conf; so does this, before anything runs.
    if [ -e "$etc/deploy.conf" ] && ! deploy_conf_installed; then
        die "a different $etc/deploy.conf is installed; reconcile by hand"
    fi
    if deploy_conf_installed && "$deploy_installer" verify > /dev/null 2>&1; then
        same "deploy installation (verified)"
        return
    fi
    change "deploy installation" || return 0
    ensure_state
    printf '%s' "$deploy_rows" > "$state/deploy.conf"
    deploy_before
    "$deploy_installer" install "$state/deploy.conf" || { deploy_records; die 'deploy install failed'; }
    "$deploy_installer" configure || { deploy_records; die 'deploy configure failed'; }
    deploy_records
    "$deploy_installer" verify
}

# 6. The checks. The lander's own preflight reads the Forge and the mirror.
check() {
    if [ "$1" = 0 ]; then say "  pass: $2"; else say "  FAIL: $2"; failed=$((failed + 1)); fi
}

step_checks() {
    step=checks
    say "6. checks"
    check_paths
    protected "$profile" f
    protected "$landing" f
    rc=0; tables_installed || rc=1
    check "$rc" "landing.toml has the profile's tables"
    rc=0; deploy_conf_installed || rc=1
    check "$rc" "deploy.conf holds the profile's deploy rows"
    rc=0; [ ! -e "$state/reload-pending" ] || rc=1
    check "$rc" "no systemd reload owed"
    rc=0; grants_done || rc=1
    check "$rc" "hub grants and streams provisioned for the current registry, binary and configuration"
    rc=0; printf '%s\n' "$(review_policy)" | /usr/bin/cmp -s - "$sudoers_d/hgl-ai-review-recipe" || rc=1
    check "$rc" "review-recipe sudoers as rendered"
    rc=0; printf '%s\n' "$(units_policy)" | /usr/bin/cmp -s - "$sudoers_d/hgl-ai-units" || rc=1
    check "$rc" "unit control sudoers as rendered"
    # The exact staging command, as the controller's bridge runs it, without a
    # password: from its login, ending in its seat.
    zero=0000000000000000000000000000000000000000
    rc=0; "$sudo" -n -l -U "$controller" -u "$lander" "$helper" --review-recipe "$first" 1 \
        "$zero" "$controller_seat" > /dev/null 2>&1 || rc=1
    check "$rc" "$controller may stage review recipes as $lander"
    # The controller runs that exact command itself, ignoring cached authentication.
    # A recorder stands in for the helper, so nothing is staged; it must be
    # reached with the arguments as given.
    ensure_state
    [ -d "$state/check" ] || /usr/bin/mkdir -m 0711 "$state/check"
    protected "$state/check" d
    printf '%s\n' '#!/bin/sh' 'printf "%s\n" "$@"' | publish "$state/check/record-args" root:root 0755
    recorder=$state/check/record-args
    rc=0; ran=$(as_user "$controller" "$sudo" -k -n -u "$lander" "$helper" --review-recipe "$first" 1 \
        "$zero" "$controller_seat" < /dev/null 2> /dev/null) || rc=1
    recorder=
    /usr/bin/rm -f "$state/check/record-args"
    [ "$ran" = "$(printf '%s\n' --review-recipe "$first" 1 "$zero" "$controller_seat")" ] || rc=1
    check "$rc" "$controller runs the staging helper as $lander without a password"
    rc=0; "$deploy_installer" verify > /dev/null 2>&1 || rc=1
    check "$rc" "deploy installation"
    enabled=$("$systemctl" is-enabled hgl-ai-lander.service 2>/dev/null || true)
    active=$("$systemctl" is-active hgl-ai-lander.service 2>/dev/null || true)
    rc=0; [ "$enabled" = disabled ] && [ "$active" = inactive ] || rc=1
    check "$rc" "lander unit disabled and inactive (is ${enabled:-unknown}, ${active:-unknown})"
    # Before the switch the preflight checks $first as its switch would serve it.
    rc=0; as_user "$lander" "$hgl" --config "${landing#"$prefix"}" doctor --landing preflight \
        --landing-candidate "$first" || rc=1
    check "$rc" "lander preflight for $first (Forge, hub and mirror read as the lander)"
    if [ "$rc" != 0 ]; then
        say "  If the mirror read failed, authorize the lander's key on $mirror_host:"
        /usr/bin/cat "$lander_home/.ssh/id_ed25519.pub" 2>/dev/null || true
    fi
}

summary() {
    step=
    say ''
    if [ "$mode" = plan ]; then
        say "plan: $changed change(s) to make; nothing changed. apply runs the checks."
        return
    elif [ "$changed" = 0 ]; then
        say "nothing changed"
    else
        say "$changed change(s) made"
    fi
    if [ "$failed" != 0 ]; then
        say "$failed check(s) failed; the lander is not ready for its switch"
        exit 1
    fi
    say "The lander is prepared and switched off. After hgl-ai#2275, #2313 and #2154 land,"
    say "follow docs/install-profiles.md \"Exclusive switch\" in order: stop new asks,"
    say "drain the operator's forge-land.sh, stop every runner, and with the switch still"
    say "off pass, as the lander:"
    say "  hgl-ai --config /etc/hgl-ai/landing.toml doctor --landing-released hgl-ai"
    say "Only then set the one switch in /etc/hgl-ai/landing.toml (root):"
    say "  [github.gate.hgl-ai] lander_serves = true   (train and coordinator_lands false)"
    say "with the same gate in the coordinator's and controller's configurations. Start"
    say "the unit only after, in \"Lander service\", doctor --landing protection as the"
    say "Forge administrator and doctor --landing preflight as the lander both pass."
}

[ "$(/usr/bin/id -u)" = 0 ] || die 'run as root'
case ${1:-} in
plan|apply)
    mode=$1
    if [ "$#" = 2 ]; then
        absolute "$2"
        source=$2
    elif [ "$#" = 1 ] && [ -f "$profile" ]; then
        source=$profile
    else
        die "$1 PROFILE"
    fi
    step_profile "$source"
    step_policies
    step_lander
    step_grants
    step_deploy
    [ "$mode" = plan ] || step_checks
    summary
    ;;
verify)
    [ "$#" = 1 ] || die 'verify takes no arguments'
    mode=verify
    step=checks
    check_paths
    protected "$profile" f
    read_profile "$profile"
    lander_account
    step_checks
    summary
    ;;
*) die 'plan PROFILE | apply [PROFILE] | verify' ;;
esac
