#!/usr/bin/env -S -i /bin/sh
# Run as root in a trusted checkout. No daemon or credential activation.
set -efu
export PATH=/usr/sbin:/usr/bin:/sbin:/bin
here=$(CDPATH='' cd -- "$(/usr/bin/dirname -- "$0")" && pwd)
. "$here/common.sh"

provision() {
    protected "$(/usr/bin/dirname "$home")" d
    protected "$(/usr/bin/dirname "$stage")" d
    if ! /usr/bin/id "$deploy_user" >/dev/null 2>&1; then
        printf 'u %s - "Hub deploy" %s /usr/sbin/nologin\n' "$deploy_user" "$home" |
            /usr/bin/systemd-sysusers -
    fi
    identities
    verify_account
    for dir in "$home" "$stage"; do
        if [ ! -e "$dir" ]; then
            /usr/bin/mkdir -m 0700 "$dir"
            /usr/bin/chown "$deploy_user" "$dir"
        fi
        private_dir "$dir"
    done
}

verify_account() {
    account_record=$(/usr/bin/getent passwd "$deploy_user")
    [ "$(printf '%s\n' "$account_record" | /usr/bin/cut -d: -f6,7)" = "$home:/usr/sbin/nologin" ] ||
        die 'wrong deploy home or shell'
    [ "$(/usr/bin/id -G "$deploy_user")" = "$(/usr/bin/id -g "$deploy_user")" ] ||
        die 'unexpected supplementary groups'
}

bootstrap() {
    # Seed status from D1, never by executing a binary as root. Reconfiguration
    # cannot bless a different installation or erase a rollback.
    if [ -L "$state/live" ]; then
        current
        match_set '' "$active"
        return
    fi
    /usr/bin/rm -rf "$state/a"
    /usr/bin/mkdir -p "$state/a/new"
    manifest '' > "$state/a/new/digests"
    for dest in $files; do
        /usr/bin/install -m 0755 "$dest" "$state/a/new/${dest##*/}"
    done
    match_set "$state/a/new" "$state/a/new"
    stamp=$(version "$server" "$binary")
    printf 'bootstrap %s over none\n' "$stamp" > "$state/a/journal"
    sync_set "$state/a/new"
    /usr/bin/sync -d "$state/a/journal"
    publish_phase "$state/a" complete
    /usr/bin/sync -d "$state" "$base"
    /usr/bin/ln -s a "$state/live"
    /usr/bin/sync -d "$state"
}

sudoers() {
    printf 'Defaults:%s env_reset, !setenv\n' "$deploy_user"
    for verb in check install rollback status; do
        printf '%s ALL=(root) NOPASSWD: NOSETENV: %s %s' "$deploy_user" "$helper" "$verb"
        case $verb in
            status|check) printf ', %s --supervised %s' "$helper" "$verb" ;;
            install) printf ', %s --reserved install' "$helper" ;;
        esac
        printf '\n'
    done
    for verb in start stop restart; do
        printf '%s ALL=(root) NOPASSWD: NOSETENV: /usr/bin/systemctl %s hgl-ai-scheduler.service\n' "$operator" "$verb"
    done
}

as_deploy() {
    /usr/bin/timeout --signal=KILL 30 /usr/bin/setpriv \
        --reuid="$deploy_user" --regid="$(/usr/bin/id -g "$deploy_user")" --init-groups \
        /usr/bin/env -i HOME="$home" USER="$deploy_user" LOGNAME="$deploy_user" \
        PATH=/usr/local/bin:/usr/bin:/bin "$@" 9<&-
}

verify_supervision() (
    # Keep even a regressed check from modifying state. A missing socket
    # must fail before flock, with the exact helper diagnostic, never busy.
    lock_state
    for verb in status check; do
        rc=0
        reply=$(printf '' | as_deploy /usr/bin/sudo -n "$helper" --supervised "$verb" 2>&1) || rc=$?
        [ "$rc" = 1 ] && [ "$reply" = 'deploy: cancellation socket required' ] ||
            die "supervised $verb did not refuse pipe input before locking"
    done
    rc=0
    reply=$(as_deploy /usr/bin/sudo -n "$helper" --reserved install </dev/null 2>&1) || rc=$?
    [ "$rc" = 1 ] && [ "$reply" = 'deploy: executable reservation required' ] ||
        die 'reserved install did not refuse missing executable before locking'
    # A real reservation must pass sudo intact, then fail at our D2 lock.
    exec 8< "$binary"
    /usr/bin/flock -xn 8 || die 'handover in progress'
    rc=0
    reply=$(as_deploy /usr/bin/sudo -n "$helper" --reserved install <&8 8<&- 2>&1) || rc=$?
    [ "$rc" = 1 ] && [ "$reply" = 'deploy: busy' ] ||
        die 'sudo did not preserve the executable reservation'
)

service_unit() {
    cat <<EOF
[Unit]
Description=Deploy the landed hub software
After=network-online.target

[Service]
User=$deploy_user
WorkingDirectory=$home
Environment=HOME=$home
Environment=PATH=$home/.cargo/bin:/usr/local/bin:/usr/bin:/bin
Environment=HGL_AI_DEPLOY_STAGE=$stage
ExecStart=$binary host deploy
Nice=19
UMask=0077
Restart=on-failure
RestartSec=30s

[Install]
WantedBy=multi-user.target
EOF
}

case $1 in
install)
    [ "$#" = 2 ] || die 'install ABSOLUTE_PROFILE'
    absolute "$2"
    protected "$2" f
    for dir in /etc/hgl-ai /usr/local/libexec /usr/local/sbin "$base"; do
        protected "$(/usr/bin/dirname "$dir")" d
        if [ ! -e "$dir" ]; then /usr/bin/mkdir -m 0755 "$dir"; fi
        protected "$dir" d
    done
    if [ ! -e "$state" ]; then /usr/bin/mkdir -m 0700 "$state"; fi
    lock_state
    if [ -f "$profile" ]; then
        /usr/bin/cmp "$2" "$profile" || die 'different profile already installed'
    else
        /usr/bin/install -m 0600 "$2" "$profile"
    fi
    read_profile
    provision
    /usr/bin/install -m 0644 "$here/common.sh" "$library"
    /usr/bin/install -m 0755 "$here/hgl-ai-deploy" "$helper"
    ;;
configure)
    lock_state
    read_profile
    identities
    bootstrap
    service_unit > "$state/unit"
    sudoers > "$state/policy"
    /usr/sbin/visudo -cf "$state/policy"
    /usr/bin/install -m 0644 "$state/unit" "$unit"
    /usr/bin/install -m 0440 "$state/policy" "$policy"
    /usr/bin/systemctl daemon-reload
    ;;
verify)
    read_profile
    identities
    verify_account
    private_dir "$home"
    private_dir "$stage"
    protected "$state" d
    [ "$(/usr/bin/stat -c %d "$stage")" = "$(/usr/bin/stat -c %d "$state")" ] ||
        die 'stage and state must share a filesystem'
    for file in "$helper" "$library" "$policy" "$unit" $files; do protected "$file" f; done
    /usr/bin/cmp "$here/hgl-ai-deploy" "$helper"
    /usr/bin/cmp "$here/common.sh" "$library"
    sudoers | /usr/bin/cmp - "$policy"
    service_unit | /usr/bin/cmp - "$unit"
    /usr/sbin/visudo -c
    /usr/bin/systemd-analyze verify "$unit"
    /usr/bin/sudo -l -U "$deploy_user"
    check_trains || die 'installed landing check failed'
    for entry in $services; do
        for path in "$home" "$stage" "$state" "$helper" "$library" "$profile" "$unit" "$policy" $files; do
            as_service "$entry" /usr/bin/test ! -w "$path" || die "writable by ${entry%%:*}: $path"
        done
        echo "${entry%%:*}: no deploy writes"
    done
    verify_supervision
    as_deploy /usr/bin/sudo -n "$helper" status </dev/null
    as_deploy "$binary" host verify-deploy </dev/null
    echo 'verified supervised deployment status'
    ;;
*) die 'install PROFILE | configure | verify' ;;
esac
