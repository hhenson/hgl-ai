#!/bin/sh
# From a single service to its pair and back (hgl-ai#4069), with the built installer,
# deploy's real helper and a real `systemd --user` of UID 1. Inside a mapped-root tree only.
# The host is played: it has its own /opt, /etc and /usr/local, and a sudo that lets the
# login run the lines of the installed rules and nothing else. Nothing polls: each wait is
# for systemd's answer or for a program that writes to a pipe.
set -eu
if [ "$1" != inside ] && [ "$1" != there ]; then
    [ "$(id -u)" = 0 ]
    group=/sys/fs/cgroup$(sed -n 's/^0:://p' /proc/self/cgroup)/pairs-$$
    mkdir "$group"
    trap 'find "$group" -depth -type d -exec rmdir {} +' EXIT
    unshare --mount --pid --fork --kill-child --mount-proc sh "$0" inside "$group" "$@"
    exit
fi
if [ "$1" = inside ]; then
    group=$2 case=$3 from=$4 program=$5 helper=$6
    # Root's own directories up to `/`, which in this namespace the host's are not.
    root=/mnt
    mount -t tmpfs -o mode=755 tmpfs $root
    cd $root
    umask 022
    mkdir -p usr/local/bin etc/sudoers.d opt proc sys dev run/user run/systemd/system tmp \
        var/tmp root t/real t/units t/given
    for dir in /usr/*; do
        [ -d "$dir" ] && [ ! -L "$dir" ] && [ "$dir" != /usr/local ] || continue
        mkdir ".$dir"
        mount --rbind "$dir" ".$dir"
    done
    for link in bin sbin lib lib64; do
        if [ -L "/$link" ]; then cp -P "/$link" .; fi
    done
    for file in passwd group nsswitch.conf ld.so.cache alternatives machine-id; do
        cp -RP "/etc/$file" etc/
    done
    for dir in proc sys dev; do mount --rbind "/$dir" $dir; done
    chmod 1777 tmp var/tmp
    chmod 700 root
    mkdir -m 700 run/user/1
    chown 1:1 run/user/1
    cp "$program" t/hgl-ai-install
    cp -R "$helper" t/helper
    cp "$0" t/pairs.sh
    cp -R "$from" t/home
    # The fixture's own home is where another UID may not be able to go.
    grep -rlF "$from" t/home | while read -r file; do sed -i "s|$from|/t/home|g" "$file"; done
    login=$(id -nu 1)
    sed -i "s/^user='.*'/user='$login'/" t/home/*.toml
    mkdir -p t/home/.local/state/hgl-v3/logs
    chmod 700 t/home/.local/state t/home/.local/state/hgl-v3 t/home/.local/state/hgl-v3/logs
    chown -R 1:1 t/home "$group"

    # The host's system manager knows nothing of this login's manager.
    cp /usr/bin/systemctl t/real/
    cat > t/systemctl <<'SCRIPT'
#!/bin/sh
# The wait for a slot ends when the case says so, and the slot is not ready.
case "$*" in
    *'--no-pager start hgl-v3-bridge-b.service')
        if [ -e /t/home/late ]; then read -r end < /t/home/late; exit 1; fi ;;
esac
case $1 in
    --system) [ "$*" = "--system is-active --quiet user@1.service" ] ;;
    *) exec /t/real/systemctl "$@" ;;
esac
SCRIPT
    cat > t/loginctl <<'SCRIPT'
#!/bin/sh
[ "$*" = "show-user --property=Linger --value $(id -nu 1)" ] && echo yes
SCRIPT
    cp /usr/bin/setpriv t/real/
    chmod 4755 t/real/setpriv
    cat > t/sudo <<'SCRIPT'
#!/bin/sh
[ "$1 $2" = "-n --" ] || exit 2
shift 2
# `verify` ends when the case says so, and fails.
if [ "$2" = verify ] && [ -e /t/home/verify ]; then read -r end < /t/home/verify; exit 1; fi
# Once, the way back dies in the middle of it.
if [ "$2" = rollback ] && rm /t/home/cut 2>/dev/null; then kill -KILL "$PPID"; exit 1; fi
exec /t/real/setpriv --reuid=0 --regid=0 --clear-groups -- /t/allowed "$(id -u)" "$@"
SCRIPT
    cat > t/allowed <<'SCRIPT'
#!/bin/sh
login=$1
shift
grep -Fxq "#$login ALL=(root) NOPASSWD: NOSETENV: $*" /etc/sudoers.d/hgl-v3-units ||
    { echo "sudo: UID $login may not run $*" >&2; exit 1; }
exec "$@"
SCRIPT
    # Of runuser, without the host's PAM.
    cat > t/runuser <<'SCRIPT'
#!/bin/sh
[ "$1 $3" = "-u --" ] || exit 2
uid=$(id -u "$2")
shift 3
exec setpriv --reuid="$uid" --regid="$uid" --clear-groups -- "$@"
SCRIPT
    # The helper's one word for a step on the disk. After the step that `cut-at` names, a kill
    # ends the helper and the shell that called it.
    cat > t/mv <<'SCRIPT'
#!/bin/sh
/usr/bin/mv "$@" || exit
[ -e /t/cut-at ] || exit 0
read -r left < /t/cut-at
left=$((left - 1))
echo "$left" > /t/cut-at
[ "$left" = 0 ] || exit 0
rm /t/cut-at
read -r stat < "/proc/$PPID/stat"
set -- ${stat##*) }
kill -KILL "$2" "$PPID"
SCRIPT
    chmod 755 t/mv
    sed -i 's|/usr/bin/mv |/t/mv |' t/helper/common.sh t/helper/hgl-ai-deploy
    for tool in systemctl loginctl sudo runuser; do
        chmod 755 "t/$tool" t/allowed
        path=$(readlink -f "/usr/bin/$tool" || readlink -f "/usr/sbin/$tool")
        [ -e "$path" ] || path=$(readlink -f "/usr/sbin/$tool")
        mount --bind "t/$tool" ".$path"
    done
    exec chroot $root /bin/sh /t/pairs.sh there "$group" "$case"
fi

group=$2 case=$3
cd /t
base=/opt/hgl-v3/units
units=/t/home/.config/systemd/user
for target in basic default; do echo '[Unit]' > "units/$target.target"; done
(cd /usr/lib/systemd/user && cp shutdown.target exit.target systemd-exit.service /t/units)
printf '[Socket]\nListenStream=%%t/bus\n' > units/dbus.socket
cat > units/dbus.service <<'UNIT'
[Unit]
Requires=dbus.socket
[Service]
Type=notify
ExecStart=/usr/bin/dbus-daemon --session --address=systemd: --nofork --nopidfile --systemd-activation
UNIT
cat > units/up.service <<'UNIT'
[Unit]
Requires=dbus.service
After=dbus.service
[Service]
Type=oneshot
ExecStart=/bin/sh -c 'echo up > /t/home/ran'
UNIT
printf '[Unit]\nWants=up.service\n' > units/default.target

login() {
    env -i PATH=/usr/bin:/bin HOME=/t/home XDG_RUNTIME_DIR=/run/user/1 \
        DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/1/bus \
        SYSTEMD_UNIT_PATH="$units:/t/units" \
        setpriv --reuid=1 --regid=1 --clear-groups -- "$@"
}
ctl() { login systemctl --user "$@"; }
install() { login /t/hgl-ai-install install "$@"; }
release() { printf '%040d.20261218-161000-2b3c4d' "$1"; }
fail() { echo "$*" >&2; exit 1; }
# The first argument is in the words of the refusal.
refuse() {
    words=$1
    shift
    if "$@" > out 2>&1; then fail "unexpected success: $*"; fi
    grep -F -- "$words" out || fail "not refused with: $words"
}
# A program that says when it starts. The helper takes no script for a unit that hands over
# (hgl-ai#4647), so each is a real bash with its name behind it. It first reads the file
# in BASH_ENV, which the user manager gives to its services: `played`. That one ends or execs, so
# bash never looks for the script that the agent's argument, `agent`, would name.
image() {
    cat "$(readlink -f /usr/bin/bash)" > "given/$1"
    printf '\n%s\n' "$1" >> "given/$1"
}
# `bad` never gets ready in a pair. `work` has work there, and ends it when it is asked to
# stop. So does `slow`, which never gets ready. The others end with the number that they are given.
cat > played <<'PROGRAM'
unset BASH_ENV
name=$(tail -n 1 "/proc/$$/exe")
echo "$name" > "$HOME/ran"
[ "$name" != bad ] || [ -z "${NOTIFY_SOCKET:-}" ] || exit 1
[ -n "${NOTIFY_SOCKET:-}" ] || exec tail -f /dev/null
case $name in
    work) set -- systemd-notify --ready --exec ';' -- ;;
    slow) set -- ;;
    *) exec systemd-notify --ready --exec ';' -- sh -c 'read -r end < "$HOME/end"; exit "$end"' ;;
esac
exec "$@" sh -c '
    trap "echo asked > $HOME/ran; read -r end < $HOME/end; echo done > $HOME/ran; exit" TERM
    echo works > "$HOME/ran"; tail -f /dev/null & wait'
PROGRAM
sum() { sha256sum "$1" | cut -d' ' -f1; }
# The next program that started.
next() {
    read -r ran <&5
    [ "$ran" = "$1" ] || fail "$ran started, not $1"
}
stage() {
    sed "s|^path=.*|path='/t/given/$1'|; s|^sha256=.*|sha256='$(sum "given/$1")'|" \
        "home/$app.toml" > stage.toml
    [ -z "${2:-}" ] || sed -i "s|^sha256=.*|&\nreplace=true|" stage.toml
    login /t/hgl-ai-install install stage < stage.toml
}
# A version by the helper, as deploy's agent installs it.
roll() {
    cp "given/$1" "$base/$unit/stage/program"
    printf '%s\n' "$(release "$2")" > "$base/$unit/stage/commit"
    chown 1 "$base/$unit/stage/program" "$base/$unit/stage/commit"
    "$base/$unit/hgl-ai-deploy" check
    "$base/$unit/hgl-ai-deploy" --reserved install < "$base/$unit/bin/$unit"
}
has() {
    cmp "given/$1" "$base/$unit/bin/$unit"
    "$base/$unit/hgl-ai-deploy" status > out
    grep -Fx "installed $(release "$2")" out
}
runs() {
    ctl is-active --quiet "$1"
    ctl is-enabled --quiet "$1"
}
rests() {
    [ "$(ctl show -P ActiveState "$1")" = inactive ] || fail "$1 is not idle"
    if ctl is-enabled --quiet "$1"; then fail "$1 is enabled"; fi
}
# Root's file, for the program that is given.
pairs() {
    (cd helper && sha256sum common.sh hgl-ai-deploy pair.sh systemd-user-pair) > sums
    cat > /root/pairs.toml <<FILE
account = '$(id -nu 1)'
[helper]
path = '/t/helper'
sha256 = '$(sum sums)'
[unit.$unit]
path = '/t/given/$1'
sha256 = '$(sum "given/$1")'
release = '$(release "$2")'
FILE
    # The owner's command, as the README has it.
    sh -euc 'umask 077; dir=$(mktemp -d ~root/pairs.XXXXXXXX)
cp -- "$1" "$dir/install"; cp -- "$2" "$dir/pairs.toml"; cd "$dir"
printf "%s  install\n%s  pairs.toml\n" "$3" "$4" | sha256sum -c --strict
chmod 700 install; ./install install pairs pairs.toml' pairs hgl-ai-install /root/pairs.toml \
        "$(sum hgl-ai-install)" "$(sum /root/pairs.toml)" > said 2>&1 || { cat said >&2; exit 1; }
    cat said
}

for version in one two three bad work slow; do image $version; done
mkfifo home/ran home/end
chown 1 home/ran home/end
exec 5<> home/ran 6<> home/end
sh -c 'echo $$ > "$1/cgroup.procs"; shift; "$@"; echo ended >&5' boot "$group" \
    env -i PATH=/usr/bin:/bin HOME=/t/home XDG_RUNTIME_DIR=/run/user/1 \
    SYSTEMD_UNIT_PATH="$units:/t/units" SYSTEMD_LOG_TARGET=console SYSTEMD_LOG_LEVEL=info \
    BASH_ENV=/t/played \
    setpriv --reuid=1 --regid=1 --clear-groups -- \
    /usr/lib/systemd/systemd --user > manager.log 2>&1 &
trap 'code=$?; [ $code = 0 ] || { ctl status --lines=0 'hgl-v3-*'; cat manager.log out home/.local/state/hgl-v3/logs/*; } >&2' EXIT
next up

case $case in
bridge)
    app=bridge unit=bridge
    single=hgl-v3-bridge.service a=hgl-v3-bridge-a.service b=hgl-v3-bridge-b.service
    stage one
    ctl enable --now $single
    next one
    refuse 'Root makes it once' install pair bridge

    # Root's step touches no service, and a second run changes nothing.
    pairs one 1
    runs $single
    has one 1
    find $base/bridge -printf '%P %m %U\n' | sort > before
    pairs two 2
    has one 1
    grep -F "$base/bridge: as it was" said
    find $base/bridge -printf '%P %m %U\n' | sort | cmp - before
    sed -i "s/^sha256 = .*/sha256 = '$(sum stage.toml)'/" /root/pairs.toml
    refuse 'not the reviewed' ./hgl-ai-install install pairs /root/pairs.toml
    # The login has these words alone.
    refuse 'may not run' login sudo -n -- $base/bridge/hgl-ai-deploy check

    install pair bridge
    next one
    runs $a
    rests $single
    rests $b
    install pair bridge > out 2>&1
    grep -F 'runs as a pair already' out
    login /t/hgl-ai-install doctor --json > doctor.json || :
    jq -e '.[] | select(.name == "bridge service") | .level == "ok"' doctor.json
    grep -F 'slot a of its pair' doctor.json

    # A move that was cut off has both sides enabled. A boot starts the slot alone, and the
    # next run ends the move.
    ctl enable $single
    ctl stop $a
    ctl start default.target
    # `up` of that target too, in either order.
    read -r first <&5
    read -r then <&5
    case "$first $then" in 'one up' | 'up one') ;; *) fail "$first and $then started" ;; esac
    ctl start $a
    [ "$(ctl show -P ActiveState $single)" = inactive ]
    install pair bridge
    runs $a
    rests $single
    # One request is a whole change of sides, in both directions: the other one has ended first.
    changes() {
        ctl reset-failed $single $a
        ctl --no-block start "$2"
        next one
        ctl start "$2"
        ended=$(ctl show -P InactiveEnterTimestampMonotonic "$1")
        began=$(ctl show -P ExecMainStartTimestampMonotonic "$2")
        [ "$(ctl show -P ActiveState "$1")" = inactive ] && [ "$ended" -le "$began" ] ||
            fail "$1 ended at $ended and $2 began at $began"
    }
    changes $a $single
    changes $single $a
    # Or it has a slot that runs and is not enabled. That one runs on.
    ctl enable $single
    ctl disable $a
    was=$(ctl show -P MainPID $a)
    install pair bridge
    runs $a
    rests $single
    [ "$(ctl show -P MainPID $a)" = "$was" ]
    # Or it has both sides enabled still. The whole command that was cut off ends it.
    ctl enable $single
    refuse "is not over, and it has $(release 1)" install pair bridge --release "$(release 2)"
    install pair bridge --release "$(release 1)"
    runs $a
    rests $single
    [ "$(ctl show -P MainPID $a)" = "$was" ]
    refuse 'runs as a pair already' install pair bridge --release "$(release 1)"

    # Deploy rolls it from now on, and a stage does not.
    printf '#!/bin/sh\nexit 1\n' > given/script
    refuse 'is no ELF program' roll script 2
    has one 1
    roll two 2
    $base/bridge/hgl-ai-deploy start-b
    next two
    $base/bridge/hgl-ai-deploy drain
    ctl stop $a
    runs $b
    has two 2
    refuse 'runs as a pair' stage three replace

    # Back, with the version that deploy brought.
    cp -p "$units/$a" slot-a
    install pair bridge --back
    next two
    runs $single
    cmp given/two home/.local/share/hgl-v3/services/bin/bridge
    [ ! -e "$units/$a" ] && [ ! -e "$units/$b" ]
    refuse 'is no pair here' install pair bridge --back
    # One that was cut off as it removed the files: systemd knows no slot b any more.
    cp -p slot-a "$units/$a"
    ctl daemon-reload
    install pair bridge --back
    runs $single
    [ ! -e "$units/$a" ]

    # The last check fails, and the slot has work by then. It ends that first.
    ctl stop $single
    stage work replace
    ctl start $single
    next work
    mkfifo home/verify moved
    chown 1 home/verify
    install pair bridge --release "$(release 8)" > moved 2>&1 &
    move=$!
    exec 7< moved
    next work
    next works
    echo no > home/verify
    next asked
    # It goes on with its work until the command is past the place where it could kill it.
    while read -r said <&7; do
        case $said in *'ends its work before the way back') break ;; esac
    done
    [ -n "$said" ] || fail 'the command does not wait for the work'
    echo 0 >&6
    next done
    next work
    if wait $move; then fail 'the move did not fail'; fi
    grep -F 'the single service runs again' <&7
    rm home/verify
    runs $single
    rests $b

    # One that never got ready can have work too, and ends it as well (hgl-ai#4304).
    ctl stop $single
    stage slow replace
    ctl start $single
    next slow
    mkfifo home/late
    chown 1 home/late
    install pair bridge --release "$(release 9)" > moved 2>&1 &
    move=$!
    exec 7< moved
    next slow
    next works
    echo over > home/late
    next asked
    while read -r said <&7; do
        case $said in *'did not get ready. It may end its work within 3600 s'*) break ;; esac
    done
    [ -n "$said" ] || fail 'the command does not wait for the work'
    echo 0 >&6
    next done
    next slow
    if wait $move; then fail 'the move did not fail'; fi
    grep -F 'the single service runs again' <&7
    rm home/late
    runs $single
    rests $b

    # The single service went on alone. The pair starts with its version.
    ctl stop $single
    stage three replace
    ctl start $single
    next three
    refuse 'Name its commit and build' install pair bridge
    runs $single
    install pair bridge --release "$(release 3)"
    next three
    runs $b
    rests $single
    has three 3

    # One that does not get ready there: the single service runs again.
    install pair bridge --back
    next three
    ctl stop $single
    ctl reset-failed $single
    stage bad replace
    ctl start $single
    next bad
    refuse 'the single service runs again' install pair bridge --release "$(release 4)"
    next bad
    next bad
    runs $single
    rests $a
    rests $b
    # The fix is a new version, by the same way.
    ctl stop $single
    # Else systemd refuses the sixth start in ten seconds.
    ctl reset-failed $single
    stage two replace
    ctl start $single
    # `install pair` asks for the slot, then waits for it by a second request. That one starts
    # the slot again if it has failed by then, so `bad` can have started once more.
    while read -r ran <&5 && [ "$ran" = bad ]; do :; done
    [ "$ran" = two ] || fail "$ran started, not two"
    install pair bridge --release "$(release 5)"
    next two
    runs $b
    has two 5
    ;;
agent)
    app=deploy-agent unit=deploy
    single=hgl-v3-deploy-agent.service a=hgl-v3-deploy-agent-a.service
    marker=/t/home/agent.lock.rolling rules=/etc/sudoers.d/hgl-v3-units
    # Ends it with an error. What systemd starts then has seen the way back at work.
    broke() {
        echo 1 >&6
        next "$1"
        ctl start $a
    }
    stage one
    ctl enable --now $single
    next one
    pairs one 1
    install pair deploy
    next one
    runs $a
    rests $single
    [ ! -e "$units/hgl-v3-deploy-agent-b.service" ]
    # Else each start after an error waits ten seconds, and the sixth is refused.
    mkdir "$units/$a.d"
    printf '[Unit]\nStartLimitIntervalSec=0\n[Service]\nRestartSec=100ms\n' > "$units/$a.d/fast.conf"
    ctl daemon-reload

    # It ends for a new version by itself, and runs that one.
    echo "$(release 2)" > $marker
    refuse "Leave deploy in the agent's settings" install pair deploy --back
    roll two 2
    echo 75 >&6
    next two
    ctl start $a
    [ "$(ctl show -P Result $a)" = success ]
    has two 2
    rm $marker

    # The next version does not start, so the one before comes back.
    # The marker's last byte may be missing.
    release 3 > $marker
    roll bad 3
    echo 75 >&6
    next bad
    next two
    ctl start $a
    runs $a
    has two 2

    # The way back is cut off, and refused the next time. The agent starts again all the
    # same, and its next failure ends the way back.
    login touch home/cut
    release 4 > $marker
    roll bad 4
    cp $rules rules
    sed -i '/ rollback$/d' $rules
    echo 75 >&6
    next bad
    next bad
    next bad
    [ ! -e home/cut ]
    # What systemd runs after that failure asks the helper too, and one of two that ask at
    # once is refused. The stop returns once that has ended, and nothing starts it again.
    ctl stop $a
    has bad 4
    cp rules $rules
    ctl --no-block start $a
    while read -r ran <&5 && [ "$ran" = bad ]; do :; done
    [ "$ran" = two ]
    ctl start $a
    runs $a
    has two 2
    grep -F "cannot put back $(release 4)" home/.local/state/hgl-v3/logs/deploy-agent.log

    # Or it is cut off after a step on the disk, of which it has four. The agent before runs
    # again, with nobody's help, and the helper can end what was cut off.
    for step in 1 2 3 4; do
        release 6 > $marker
        roll bad 6
        echo $step > cut-at
        echo 75 >&6
        next bad
        while read -r ran <&5 && [ "$ran" = bad ]; do :; done
        [ "$ran" = two ] && [ ! -e cut-at ] || fail "$ran runs after step $step"
        ctl start $a
        runs $a
        "$base/$unit/hgl-ai-deploy" status > out
        grep -q '^installed' out || login sudo -n -- "$base/$unit/hgl-ai-deploy" rollback
        has two 2
    done

    # The old agent fails after the install. That says nothing of the new version.
    release 7 > $marker
    roll three 7
    broke three
    has three 7
    login sudo -n -- "$base/$unit/hgl-ai-deploy" rollback
    ctl restart $a
    next two

    # It puts back nothing else: one back already, another version, or no order.
    release 4 > $marker
    broke two
    has two 2
    roll three 5
    broke three
    has three 5
    # No whole version: an empty line, or one that was cut off.
    for part in '' "$(release 5 | cut -c1-20)"; do
        echo "$part" > $marker
        broke three
        has three 5
    done
    rm $marker
    broke three
    has three 5
    # Nor after an end that is no failure, with the version that the marker has.
    release 5 > $marker
    ctl restart $a
    next three
    has three 5
    rm $marker

    rm -r "$units/$a.d"
    ctl daemon-reload
    # An agent that has not read its settings can still have the unit.
    touch home/.local/share/hgl-v3/services/deploy-agent.toml
    refuse 'since before its settings changed' install pair deploy --back
    ctl restart $a
    next three
    install pair deploy --back
    next three
    runs $single
    cmp given/three home/.local/share/hgl-v3/services/bin/deploy-agent
    [ ! -e "$units/$a" ]
    ;;
esac
