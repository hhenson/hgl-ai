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

cd "$root"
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

# A non-root account that exists.
login() {
    account "$1"
    uid=$(/usr/bin/id -u "$1" 2>/dev/null) || die "no account $1"
    [ "$uid" != 0 ] || die "root cannot be $2"
}

home_of() { /usr/bin/getent passwd "$1" | /usr/bin/cut -d: -f6; }

# Run as another account with a clean environment, as its unit would.
as_user() {
    who=$1
    shift
    "$setpriv" --reuid="$(/usr/bin/id -u "$who")" --regid="$(/usr/bin/id -g "$who")" --init-groups \
        /usr/bin/env -i HOME="$(home_of "$who")" USER="$who" LOGNAME="$who" \
        PATH=/usr/local/bin:/usr/bin:/bin "$@"
}

# The lander's own, not a link, and writable by no one else.
lander_owned() {
    [ "$(/usr/bin/find "$1" -maxdepth 0 -type "$2" -user "$lander" ! -perm /022 -print)" = "$1" ] ||
        die "unsafe $1"
}

# A private directory of the lander's under its home, every component checked
# from the home down; missing ones are made 0700.
private_dir() {
    lander_owned "$lander_home" d
    [ "$1" != "$lander_home" ] || return 0
    case $1 in "$lander_home"/*) ;; *) die "$1 is outside the lander home" ;; esac
    private_dir_parent=$(/usr/bin/dirname "$1")
    private_dir "$private_dir_parent"
    if [ ! -e "$1" ] && [ ! -L "$1" ]; then
        /usr/bin/mkdir -m 0700 "$1"
        /usr/bin/chown "$lander:" "$1"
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

# The deploy rows go to deploy.conf as they are (packaging/hub-deploy/common.sh
# checks them); the other rows are this script's.
read_profile() {
    deploy_rows= operator= controller= tables= token= mirror_host= admin_cred= server= server_config=
    while read -r key value arg extra || [ -n "$key" ]; do
        case $key in
            ''|'#'*) continue ;;
            deploy_user|home|stage|service|train|file)
                deploy_rows="$deploy_rows$key $value${arg:+ $arg}${extra:+ $extra}
" ;;
            operator)
                [ -z "$arg" ] || die 'extra argument after operator'
                login "$value" operator; operator=$value
                deploy_rows="${deploy_rows}operator $value
" ;;
            server)
                [ -z "$extra" ] || die 'extra argument after server'
                login "$value" server; absolute "$arg"; server=$value; server_config=$arg
                deploy_rows="${deploy_rows}server $value $arg
" ;;
            controller) login "$value" controller; controller=$value ;;
            lander_tables) absolute "$value"; tables=$value ;;
            lander_token) absolute "$value"; token=$value ;;
            mirror_host)
                case $value in ''|-*|*[!a-zA-Z0-9.:-]*) die 'invalid mirror_host' ;; esac
                mirror_host=$value ;;
            admin_credential) absolute "$value"; admin_cred=$value ;;
            *) die "unknown profile key: $key" ;;
        esac
        case $key in
            controller|lander_tables|lander_token|mirror_host|admin_credential)
                [ -z "$arg" ] || die "extra argument after $key" ;;
        esac
    done < "$1"
    [ -n "$operator" ] && [ -n "$controller" ] && [ -n "$tables" ] && [ -n "$token" ] &&
        [ -n "$mirror_host" ] && [ -n "$server" ] || die 'incomplete profile'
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

# 1. The profile, kept root-owned; deploy.conf and the landing tables come from it.
# Apply reads the root copy, never the operator's file again, and prints it.
step_profile() {
    step=profile
    say "1. profile"
    for dir in "$etc" "$sudoers_d" "$units"; do protected "$dir" d; done
    protected "$hgl" f
    protected "$prefix$helper" f
    [ ! -e "$state" ] || protected "$state" d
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
        /usr/bin/sed 's/^/    /' "$profile"
    fi
    tables_copy=$state/landing-tables.toml
    if [ -f "$tables_copy" ] || [ -L "$tables_copy" ]; then
        protected "$tables_copy" f
        # A run on the installed profile trusts the root copy alone.
        [ "$1" = "$profile" ] || /usr/bin/cmp -s "$tables" "$tables_copy" ||
            die "the landing tables differ from the copy in $state; remove it to replace it"
        same 'landing tables copy'
        return
    fi
    # The end marker must start its own line, so the tables end with one.
    [ -s "$tables" ] && [ -z "$(/usr/bin/tail -c 1 "$tables")" ] ||
        die "$tables must be non-empty and end with a newline"
    if change "copy $tables to $state:"; then
        ensure_state
        publish "$tables_copy" root:root 0600 < "$tables"
        /usr/bin/sed 's/^/    /' "$tables_copy"
    else
        tables_copy=$tables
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

# 3. The lander: landing tables, its Forge token, its mirror key, its unit.
step_lander() {
    step=lander
    say "3. lander (switched off)"
    protected "$landing" f
    if /usr/bin/grep -qxF "$begin" "$landing"; then
        /usr/bin/sed -n "/^$begin\$/,/^$end\$/p" "$landing" | /usr/bin/sed '1d;$d' |
            /usr/bin/cmp -s - "$tables_copy" ||
            die "the bootstrap tables in $landing differ from the profile's; reconcile by hand"
        same "$landing tables"
    elif /usr/bin/grep -q '^\[forge_install' "$landing"; then
        die "$landing already has [forge_install] tables; reconcile by hand"
    elif change "add the forge_install tables to $landing"; then
        ensure_state
        [ -f "$state/landing.toml.before" ] || /usr/bin/cp -p "$landing" "$state/landing.toml.before"
        # The lander checks the candidate as it will read it, from a directory
        # it may only traverse.
        [ -d "$state/check" ] || /usr/bin/mkdir -m 0711 "$state/check"
        protected "$state/check" d
        candidate=$state/check/landing.toml
        owner=$(/usr/bin/stat -c %U:%G "$landing")
        perms=$(/usr/bin/stat -c %a "$landing")
        { /usr/bin/cat "$landing"; printf '\n%s\n' "$begin"
          /usr/bin/cat "$tables_copy"; printf '%s\n' "$end"; } |
            publish "$candidate" "$owner" "$perms"
        as_user "$lander" "$hgl" config check "$candidate" ||
            die "the landing configuration with the new tables does not check"
        publish "$landing" "$owner" "$perms" < "$candidate"
        /usr/bin/rm -f "$candidate"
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
        printf '%s\n' "$secret" | publish "$file" "$lander:" 0600
        secret=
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
    fi
    known=$(/usr/bin/ssh-keygen -F "$mirror_host" -f "$prefix/root/.ssh/known_hosts" | /usr/bin/grep -v '^#' || true)
    [ -n "$known" ] || die "root knows no host key for $mirror_host"
    if [ -e "$ssh/known_hosts" ] || [ -L "$ssh/known_hosts" ]; then lander_owned "$ssh/known_hosts" f; fi
    if [ -f "$ssh/known_hosts" ] && /usr/bin/ssh-keygen -F "$mirror_host" -f "$ssh/known_hosts" >/dev/null; then
        same "lander known_hosts"
    elif change "lander known_hosts entry for $mirror_host"; then
        printf '%s\n' "$known" | as_user "$lander" /bin/sh -c 'cat >> "$1"' sh "$ssh/known_hosts"
    fi

    if [ -L "$lander_unit" ]; then
        say "  kept: $lander_unit is a link (as a system install keeps it)"
    elif [ ! -e "$lander_unit" ]; then
        if change "$lander_unit, disabled"; then
            printf '%s\n' "$unit_text" | publish "$lander_unit" root:root 0644
            "$systemctl" daemon-reload
        fi
    elif printf '%s\n' "$unit_text" | /usr/bin/cmp -s - "$lander_unit"; then
        same "$lander_unit"
    else
        say "  kept: $lander_unit differs from the rendered unit (hand edits are kept)"
    fi
}

# 4. Grants reload and stream provisioning, as the server account.
step_grants() {
    step=grants
    say "4. grants reload"
    data=$(as_user "$server" env HGL_AI_CONFIG="$server_config" "$hgl" config path data-dir)
    conf=$prefix$data/nats.conf
    before=$(/usr/bin/sha256sum < "$conf")
    if [ "$mode" = plan ]; then
        say "  would run: server user apply and init as $server (changes only what is pending)"
        return
    fi
    as_user "$server" env HGL_AI_CONFIG="$server_config" "$hgl" server user apply
    if [ "$before" = "$(/usr/bin/sha256sum < "$conf")" ]; then
        same "hub grants"
    else
        changed=$((changed + 1))
        say "  changed: hub grants reloaded"
    fi
    if [ -n "$admin_cred" ]; then
        as_user "$server" env HGL_AI_CONFIG="$server_config" HGL_AI_HUB_CREDENTIAL="$admin_cred" "$hgl" init
        say "  checked: hub streams and buckets (init)"
    fi
}

# 5. The deploy account, helper, sudoers and disabled unit (hgl-ai#2159).
step_deploy() {
    step=deploy
    say "5. deploy account and helper (unit disabled)"
    if [ -f "$etc/deploy.conf" ] && printf '%s' "$deploy_rows" | /usr/bin/cmp -s - "$etc/deploy.conf" &&
        "$deploy_installer" verify > /dev/null 2>&1; then
        same "deploy installation (verified)"
        return
    fi
    change "deploy installation" || return 0
    ensure_state
    [ -d "$state/saved" ] || /usr/bin/mkdir -m 0700 "$state/saved"
    printf '%s' "$deploy_rows" > "$state/deploy.conf"
    # The hand-made helper and its sudoers fragment, kept for the way back.
    for old in "$prefix/usr/local/sbin/hgl-ai-deploy" "$sudoers_d/hgl-ai-deploy"; do
        saved=$state/saved/$(printf '%s' "$old" | /usr/bin/tr / _)
        if [ -f "$old" ] && [ ! -e "$saved" ] && ! /usr/bin/cmp -s "$old" "$here/hgl-ai-deploy"; then
            /usr/bin/cp -p "$old" "$saved"
            say "  saved: $old"
        fi
    done
    "$deploy_installer" install "$state/deploy.conf"
    "$deploy_installer" configure
    "$deploy_installer" verify
}

# 6. The checks. The lander's own preflight reads the Forge and the mirror.
step_checks() {
    step=checks
    say "6. checks"
    if "$sudo" -l -U "$controller" | /usr/bin/grep -qF -- "$helper --review-recipe"; then
        say "  pass: review-recipe staging for $controller"
    else
        say "  FAIL: review-recipe staging for $controller"; failed=$((failed + 1))
    fi
    enabled=$("$systemctl" is-enabled hgl-ai-lander.service 2>/dev/null || true)
    active=$("$systemctl" is-active hgl-ai-lander.service 2>/dev/null || true)
    if /usr/bin/grep -q '^[[:space:]]*lander_serves[[:space:]]*=[[:space:]]*true' "$landing"; then
        say "  note: a repository is switched on; lander unit $enabled, $active"
    elif [ "$enabled" = disabled ] && [ "$active" != active ]; then
        say "  pass: lander unit disabled and inactive"
    else
        say "  FAIL: lander unit is $enabled and $active before the switch"; failed=$((failed + 1))
    fi
    # Before the switch the preflight checks $first as its switch would serve it.
    if as_user "$lander" "$hgl" --config "${landing#"$prefix"}" doctor --landing preflight \
        --landing-candidate "$first"; then
        say "  pass: lander preflight for $first (Forge, hub and mirror read as the lander)"
    else
        say "  FAIL: lander preflight for $first; its lines above name the failed check."
        say "  If the mirror read failed, authorize the lander's key on $mirror_host:"
        /usr/bin/cat "$lander_home/.ssh/id_ed25519.pub" 2>/dev/null || true
        failed=$((failed + 1))
    fi
}

summary() {
    step=
    say ''
    if [ "$mode" = plan ]; then
        say "plan: $changed change(s) to make; nothing changed"
    elif [ "$changed" = 0 ]; then
        say "nothing changed"
    else
        say "$changed change(s) made"
    fi
    say "The lander is prepared and switched off. After hgl-ai#2275, #2313 and #2154 land,"
    say "the one switch for hgl-ai is, in /etc/hgl-ai/landing.toml (root):"
    say "  [github.gate.hgl-ai] lander_serves = true   (train and coordinator_lands false)"
    say "with the same gate in the coordinator's and controller's configurations, then the"
    say "exclusive switch of docs/install-profiles.md \"Lander service\"."
    [ "$failed" = 0 ] || { say "$failed check(s) failed"; exit 1; }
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
    protected "$deploy_installer" f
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
    read_profile "$profile"
    lander_account
    step_checks
    summary
    ;;
*) die 'plan PROFILE | apply [PROFILE] | verify' ;;
esac
