# Sourced by rehearse-user.sh and rehearse-hand-over.sh, which set `src`.
# A pair in the user manager of mapped UID 1, which sees no unit but the ones
# written here. Nothing polls: each wait is for systemd's answer or for a writer
# on a pipe.
[ "$(id -u)" = 0 ] && [ "$(stat -c %u .)" = 0 ]

# Podman keeps one mount namespace for all its commands. Take another, and
# processes that end with this script.
if [ "${1:-}" != inside ]; then
    group=/sys/fs/cgroup$(sed -n 's/^0:://p' /proc/self/cgroup)/rehearse-$$
    mkdir "$group"
    trap 'find "$group" -depth -type d -exec rmdir {} +' EXIT
    unshare --mount --pid --fork --kill-child --mount-proc sh "$src/${0##*/}" inside "$group"
    exit
fi
group=$2

# UID 1 can enter this tree, which the scratch directory need not allow. All of
# its parents are root's, so the scripts are used as they are.
mount -t tmpfs -o mode=755 tmpfs /mnt
base=/mnt/unit
mkdir "$base"
cd "$base"
mkdir -m 700 private stage
mkdir -p private/a/new real home/.config/systemd/user
cp "$src/common.sh" "$src/pair.sh" "$src/hgl-ai-deploy" "$src/systemd-user-pair" "$src/systemd-pair" .
chmod 755 hgl-ai-deploy systemd-user-pair systemd-pair
user=$(id -nu 1)
echo "$user 1" > service-user
echo 'v3-a.service v3-b.service' > labels
printf 'binary %s/program\ndeploy_user %s\nstage %s/stage\nmanager %s/systemd-user-pair\n' \
    "$base" "$user" "$base" "$base" > profile
chown 1 stage

# The host's system manager knows nothing of this login's manager.
mount -t tmpfs -o mode=755 tmpfs /run/user
mkdir -m 700 /run/user/1
chown 1:1 /run/user/1
for tool in systemctl busctl timeout; do cp "/usr/bin/$tool" real/; done
cat > systemctl <<SCRIPT
#!/bin/sh
case \$1 in
    --system) [ "\$*" = "--system is-active --quiet user@1.service" ] && [ -e $base/linger ] ;;
    *) exec $base/real/systemctl "\$@" ;;
esac
SCRIPT
chmod 755 systemctl
touch linger
mount --bind systemctl /usr/bin/systemctl

# A version of the program is ready at once, or ends before it is. The second
# one ends with an error when it is stopped.
program() {
    printf '#!/bin/sh\n# %s\n' "$1"
    if [ "$1" = bad ]; then echo 'exit 1'; else
        echo "echo $1 > $base/home/\$1.runs"
        [ "$1" != two ] || echo "trap 'kill \$!; exit 3' TERM"
        echo 'systemd-notify --ready'
        [ "$1" != two ] || echo 'tail -f /dev/null & wait'
        echo 'exec tail -f /dev/null'
    fi
}
units=home/.config/systemd/user
for slot in a b; do
    cat > "$units/v3-$slot.service" <<UNIT
[Service]
Type=notify
NotifyAccess=all
ExecStart=$base/program $slot
Restart=on-failure
RestartSec=10
[Install]
WantedBy=default.target
UNIT
done
for target in basic default; do echo '[Unit]' > "$units/$target.target"; done
(cd /usr/lib/systemd/user && cp shutdown.target exit.target systemd-exit.service "$base/$units")
printf '[Socket]\nListenStream=%%t/bus\n' > "$units/dbus.socket"
cat > "$units/dbus.service" <<'UNIT'
[Unit]
Requires=dbus.socket
[Service]
Type=notify
ExecStart=/usr/bin/dbus-daemon --session --address=systemd: --nofork --nopidfile --systemd-activation
UNIT
cat > "$units/up.service" <<UNIT
[Unit]
Requires=dbus.service
After=dbus.service
[Service]
Type=oneshot
ExecStart=/bin/sh -c 'echo up > $base/home/up'
UNIT
printf '[Unit]\nWants=up.service\n' > "$units/default.target"
program one > program
chmod 755 program
chown -R 1:1 home "$group"

as_user() {
    env -i PATH=/usr/bin:/bin HOME="$base/home" XDG_RUNTIME_DIR=/run/user/1 \
        SYSTEMD_UNIT_PATH="$base/$units" \
        setpriv --reuid=1 --regid=1 --clear-groups -- "$@"
}
# Its last unit writes `up`. If the manager ends before that, this shell writes.
boot() {
    rm -f home/up
    mkfifo home/up
    chown 1 home/up
    exec 5<> home/up
    sh -c 'echo $$ > "$1/cgroup.procs"; shift; "$@"; echo ended >&5' boot "$group" \
        env -i PATH=/usr/bin:/bin HOME="$base/home" XDG_RUNTIME_DIR=/run/user/1 \
        SYSTEMD_UNIT_PATH="$base/$units" SYSTEMD_LOG_TARGET=console \
        setpriv --reuid=1 --regid=1 --clear-groups -- \
        /usr/lib/systemd/systemd --user > manager.log 2>&1 &
    manager=$!
    read -r up <&5
    [ "$up" = up ]
}
trap 'cat manager.log out 2>/dev/null >&2' EXIT
helper=$base/hgl-ai-deploy
ctl() { as_user systemctl --user "$@"; }
# FILE holds the words of the refusal.
refuse() {
    words=$1
    shift
    if "$@" > out 2>&1; then echo "unexpected success: $*" >&2; exit 1; fi
    grep -F -- "$words" out || { echo "not refused with: $words" >&2; exit 1; }
}
serves() {
    [ "$("$helper" selection)" = "$1" ]
    ctl is-active --quiet "v3-$1.service"
    ctl is-enabled --quiet "v3-$1.service"
    [ "$(cat "home/$1.runs")" = "$2" ]
    case $1 in a) idle=b ;; b) idle=a ;; esac
    [ "$(ctl show -P ActiveState "v3-$idle.service")" = inactive ]
    if ctl is-enabled --quiet "v3-$idle.service"; then exit 1; fi
}
image() { printf '%040d.20261218-161000-2b3c4d' "$1"; }
stage() {
    program "$1" > stage/program
    image "$2" > stage/commit
    echo >> stage/commit
    chown 1 stage/program stage/commit
    "$helper" check
    "$helper" --reserved install < program
}

# The initial image and journal, as install supplies them.
( . ./common.sh; read_profile; cd "$base/private/a/new"; cp -p "$binary" .; manifest "" > digests )
printf 'bootstrap %s over none\n' "$(image 1)" > private/a/journal
echo complete > private/a/phase
ln -s a private/live
echo a > private/slot

# systemctl does this one step in the login's manager, and says that it failed.
cut_after() {
    mv systemctl whole
    sed "s|^    --system)|    --user) $base/real/systemctl \"\$@\" \&\& [ \"\${*#--user }\" != \"$1\" ] ;;\n&|" whole > systemctl
    chmod 755 systemctl
    umount /usr/bin/systemctl
    mount --bind systemctl /usr/bin/systemctl
}
uncut() {
    mv whole systemctl
    umount /usr/bin/systemctl
    mount --bind systemctl /usr/bin/systemctl
}
