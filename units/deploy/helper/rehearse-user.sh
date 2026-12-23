#!/bin/sh
# Inside a scratch, mapped-root tree only. Roll a pair in a real user manager,
# that of mapped UID 1, which sees no unit but the ones written here. Then with
# scripted managers: the same two labels in both, and answers that a real one
# does not give when asked. Nothing here polls: each wait is for systemd's
# answer or for a writer on a pipe.
set -eu
src=$(cd "$(dirname "$0")" && pwd)
[ "$(id -u)" = 0 ] && [ "$(stat -c %u .)" = 0 ]

# Podman keeps one mount namespace for all its commands. Take another, and
# processes that end with this script.
if [ "${1:-}" != inside ]; then
    group=/sys/fs/cgroup$(sed -n 's/^0:://p' /proc/self/cgroup)/rehearse-$$
    mkdir "$group"
    trap 'find "$group" -depth -type d -exec rmdir {} +' EXIT
    unshare --mount --pid --fork --kill-child --mount-proc sh "$src/rehearse-user.sh" inside "$group"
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

boot
ctl enable --now v3-a.service
"$helper" verify > out
cat out
grep -Fx "manager the user manager of $user" out
grep -Fx 'limit 540 seconds' out
grep -Fx 'ready to roll' out

# Two rolls, with nothing done by hand between them.
stage two 2
"$helper" start-b
ctl is-active --quiet v3-a.service
"$helper" drain
serves b two
stage three 3
"$helper" start-a
"$helper" drain
serves a three

# A version that does not become ready, and one more roll after it.
stage bad 4
refuse 'start v3-b.service: failed' "$helper" start-b
ctl is-active --quiet v3-a.service
"$helper" rollback
"$helper" abandon
serves a three
stage five 5
"$helper" start-b

# The switch is cut off after each of its steps. The version is put back.
for cut in 'enable v3-b.service' 'disable v3-a.service' 'stop v3-a.service'; do
    mv systemctl whole
    sed "s|^    --system)|    --user) $base/real/systemctl \"\$@\" \&\& [ \"\${*#--user }\" != \"$cut\" ] ;;\n&|" whole > systemctl
    chmod 755 systemctl
    umount /usr/bin/systemctl
    mount --bind systemctl /usr/bin/systemctl
    refuse "$cut: failed" "$helper" drain
    [ "$("$helper" selection)" = 'switch b' ]
    mv whole systemctl
    umount /usr/bin/systemctl
    mount --bind systemctl /usr/bin/systemctl
done
"$helper" rollback
"$helper" abandon
serves b three

# The login's manager ends in the middle of a start, and comes again.
stage six 6
"$helper" start-a
ctl exit
wait "$manager"
rm linger
refuse "the user manager of $user does not run" "$helper" drain
[ "$("$helper" selection)" = 'start a' ]
touch linger
boot
"$helper" rollback
"$helper" abandon
serves b three
"$helper" verify

# A pending job, a service of the wrong type, and one with another program.
mkfifo home/hold
cat > "$units/hold.service" <<UNIT
[Service]
Type=oneshot
ExecStart=/bin/sh -c 'read x < $base/home/hold'
UNIT
sed -i '1i [Unit]\nAfter=hold.service' "$units/v3-a.service"
ctl daemon-reload
ctl start --no-block hold.service
ctl start --no-block v3-a.service
refuse 'or a job is pending' "$helper" start-a
ctl stop v3-a.service hold.service
sed -i 's/^Type=.*/Type=exec/' "$units/v3-a.service"
ctl daemon-reload
refuse 'is not Type=notify' "$helper" start-a
sed -i "s|^Type=.*|Type=notify|; s|^ExecStart=.*|ExecStart=/usr/bin/true|" "$units/v3-a.service"
ctl daemon-reload
refuse "does not start $base/program" "$helper" start-a
rm "$units/v3-a.service"
ctl daemon-reload
refuse 'is not loaded' "$helper" start-a
[ "$("$helper" selection)" = b ]

# From here on both managers are scripts. Each keeps its own state of the same
# two labels and notes which login asked.
ctl exit
wait "$manager"
umount /usr/bin/systemctl
mkdir -m 777 both
for m in system user; do echo a > "both/$m"; chmod 666 "both/$m"; done
: > both/calls
: > both/login
chmod 666 both/calls both/login
cat > fake <<SCRIPT
#!/bin/sh
cd $base/both
echo "\$(id -u) \$*" >> calls
m=\${1#--}
if [ "\$m" = user ]; then
    grep -E '^(Groups|Cap...|NoNewPrivs):' /proc/\$\$/status
    readlink /proc/\$\$/fd/0 /proc/\$\$/fd/2 /proc/\$\$/fd/8 /proc/\$\$/fd/9
    [ "\$(ps -o sid= -p \$\$)" != "\$(ps -o sid= -p 1)" ] || echo 'the session of root'
    env
fi >> login
case "\$*" in
    *' is-active --quiet user@1.service') exit 0 ;;
    *' show --property=LoadState '*) echo loaded ;;
    *' show --property=Type '*) echo notify ;;
    *' show --property=ExecStart '*) echo "{ path=$base/program ; }" ;;
    *' call '*)
        for u in a b; do
            if grep -q "\$u" "\$m"; then s='"active","running"'; else s='"inactive","dead"'; fi
            set -- "\$@" "[\"v3-\$u.service\",\"\",\"loaded\",\$s,\"\",\"/\",0,\"\",\"/\"]"
        done
        while [ "\$#" -gt 2 ]; do shift; done
        printf '{"type":"a(ssssssouso)","data":[[%s,%s]]}\n' "\$1" "\$2" ;;
    *' start v3-b.service') echo b >> "\$m" ;;
    *' stop v3-a.service') echo b > "\$m" ;;
    *' is-active --quiet v3-b.service') grep -q b "\$m" ;;
    *' is-failed '*) exit 1 ;;
esac
SCRIPT
chmod 755 fake
mount --bind fake /usr/bin/systemctl
mount --bind fake /usr/bin/busctl

# The same journal steps in one manager leave the other as it was.
echo a > private/slot
stage seven 7
"$helper" start-b
"$helper" drain
[ "$(cat both/user)" = b ] && [ "$(cat both/system)" = a ]
[ "$(grep -v ' --user ' both/calls | sort -u)" = '0 --system is-active --quiet user@1.service' ]
if grep '^0 --user' both/calls; then exit 1; fi
sed -E 's/[[:space:]]+/ /g; s/ $//; /^(PWD|OLDPWD|SHLVL|_)=/d' both/login | sort -u > out
sort > expected <<'LOGIN'
/dev/null
CapAmb: 0000000000000000
CapBnd: 0000000000000000
CapEff: 0000000000000000
CapInh: 0000000000000000
CapPrm: 0000000000000000
DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/1/bus
Groups:
NoNewPrivs: 1
PATH=/usr/bin:/bin
XDG_RUNTIME_DIR=/run/user/1
LOGIN
diff expected out
: > both/calls
echo a > private/slot
echo a > both/user
sed -i 's/systemd-user-pair/systemd-pair/' profile
refuse 'service-user is for systemd-user-pair' "$helper" start-b
[ ! -s both/calls ]
mv service-user pinned
"$helper" start-b
"$helper" drain
[ "$(cat both/user)" = a ] && [ "$(cat both/system)" = b ]
if grep -v '^0 --system' both/calls; then exit 1; fi

# No pinned login, a login with another UID, and root.
: > both/calls
echo a > private/slot
sed -i 's/systemd-pair/systemd-user-pair/' profile
refuse 'unprotected' "$helper" start-b
for wrong in "$user 2" "$user 0" "root 0" "$user" "$user 1 1"; do
    echo "$wrong" > service-user
    refuse 'deploy: ' "$helper" start-b
done
mv pinned service-user
chown 1 service-user
refuse 'unprotected' "$helper" start-b
chown 0 service-user
[ ! -s both/calls ]

# The time that a verb can take. \`timeout\` notes it, and says it has passed.
printf '#!/bin/sh\necho "$*" > %s/both/timeout\nexit 124\n' "$base" > late
chmod 755 late
mount --bind late /usr/bin/timeout
refuse 'no answer within 540 seconds' "$helper" start-b
echo 20 > manager_seconds
refuse 'no answer within 20 seconds' "$helper" start-b
grep -Eq '^--kill-after=5 (20|1[0-9]) ' both/timeout
echo 0 > manager_seconds
refuse 'no answer within 20 seconds (manager_seconds refused' "$helper" start-b
rm manager_seconds
refuse 'no answer within 540 seconds' "$helper" start-b
[ "$("$helper" selection)" = a ]
trap - EXIT
