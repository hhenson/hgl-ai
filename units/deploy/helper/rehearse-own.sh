#!/bin/sh
# Inside a scratch, mapped-root tree only. Deploy's own program: the helper is cut
# off after its commit N of an `install` or of the way back, by a kill of the service
# or by a reboot. The agents are scripts. The service has what units/install gives it:
# a note of the program that a run began with, and the way back once a run has failed.
# CUT is `install N kill`, `back N reboot` and so on.
set -eu
src=$(cd "$(dirname "$0")" && pwd)
. "$src/rehearse-setup.sh"
read -r verb n how <<CASE
$CUT
CASE

# One service, and so a directory without a manager. `root` is its sudo.
sed -i '/^manager/d' profile
cp /usr/bin/setpriv real/root
chmod 4755 real/root
mark=$base/home/lock.rolling
mkfifo home/ran cutoff
exec 6<> home/ran 7<> cutoff
# Each says which one it is once it runs. The new one does not get ready.
agent() {
    printf '#!/bin/sh\n# %s\n' "$1"
    if [ "$1" = new ]; then echo "echo new > $base/home/ran; exit 1"; else
        echo "trap 'kill \$!; exit 75' USR1"
        echo "systemd-notify --ready; echo old > $base/home/ran"
        echo 'tail -f /dev/null & wait'
    fi
}
echo "stat -L -c %d:%i $base/program > \$RUNTIME_DIRECTORY/program" > note.sh
cat > back.sh <<SCRIPT
[ "\$SERVICE_RESULT" != success ] || exit 0
read -r to < $mark || exit 0
read -r ran < "\$RUNTIME_DIRECTORY/program"
[ "\$ran" = "\$(stat -L -c %d:%i $base/program)" ] || exit 0
root="$base/real/root --reuid=0 --regid=0 --clear-groups -- $helper"
set -- \$(\$root status)
case \$1 in installed|install) has=\$2 ;; rollback) has=\$4 ;; *) exit 1 ;; esac
[ "\$has" != "\$to" ] || \$root rollback
SCRIPT
cat > "$units/agent.service" <<UNIT
[Unit]
StartLimitIntervalSec=0
[Service]
Type=notify
NotifyAccess=all
RuntimeDirectory=agent
ExecStartPre=/bin/sh $base/note.sh
ExecStart=$base/program
ExecStopPost=/bin/sh $base/back.sh
SuccessExitStatus=75
RestartForceExitStatus=75
Restart=on-failure
RestartSec=0
UNIT
mkdir "$units/default.target.wants"
ln -s ../agent.service "$units/default.target.wants/"

# A commit of the helper is an `mv`. After the one to cut at, it says so and hangs.
cp /usr/bin/mv real/mv
echo 0 > left
cat > mv <<SCRIPT
#!/bin/sh
$base/real/mv "\$@" || exit
read -r left < $base/left
echo \$((left - 1)) > $base/left
[ "\$left" != 1 ] || { echo cut > $base/cutoff; exec tail -f /dev/null; }
SCRIPT
chmod 755 mv
mount --bind mv /usr/bin/mv

agent old > program
( . ./common.sh; read_profile; new=$base/private/a/new
  cp -p "$binary" "$new/program"; manifest "$new" > "$base/digests"; cp "$base/digests" "$new" )
agent new > stage/program
image 2 > stage/commit
echo >> stage/commit
chown 1 stage/program stage/commit
chown -R 1:1 home

starts() { read -r name <&6; [ "$name" = "$1" ] || { echo "$name started, not $1" >&2; exit 1; }; }
disk() { grep -Fx "# $1" program; }
# The cut helper holds its lock until it is ended, so `status` has no answer yet.
journal() {
    [ "$(cat private/live/phase)" = "$1" ]
    [ "$(tail -n 1 private/live/journal)" = "$2" ]
}
says() { "$helper" status > out; grep -Fx "$1" out; }
one=$(image 1) two=$(image 2)

boot
starts old
"$helper" check
echo "$two" > "$mark"
[ "$verb" = back ] || echo "$n" > left
# A group of its own, so that the cut ends the helper with all that it started.
setsid sh -c '"$1" --reserved install < program; echo done > cutoff' install "$helper" &
install=$!
read -r end <&7
if [ "$verb" = back ]; then
    [ "$end" = done ]
    echo "$n" > left
    ctl kill --kill-whom=main --signal=USR1 agent.service
    starts new
    read -r end <&7
fi
[ "$end" = cut ]

# What the cut leaves on disk, and so what runs next. A failed run that began with
# another program than the one there now puts nothing back.
rolled="install $two over $one" undone="rollback $one over $two"
case $verb$n in
    install1) disk old; journal complete "bootstrap $one over none"; next=old ;;
    install2) disk old; journal install "$rolled"; next=old ;;
    install3) disk new; journal install "$rolled"; next='new old' ;;
    install4) disk new; journal complete "$rolled"; next='new old' ;;
    back1) disk new; journal rollback "$rolled"; next='new old' ;;
    back2) disk old; journal rollback "$rolled"; next=old ;;
    back3) disk old; journal rollback "$undone"; next=old ;;
    back4) disk old; journal complete "$undone"; next=old ;;
esac
[ "$verb" = back ] || /usr/bin/kill -KILL -- "-$install"
case $how in
    kill) echo 1 > "$group$(ctl show -P ControlGroup agent.service | sed "s|.*/rehearse-[0-9]*||")/cgroup.kill" ;;
    reboot)
        echo 1 > "$group/cgroup.kill"
        wait "$manager" || :
        mount -t tmpfs -o mode=755 tmpfs /run/user
        mkdir -m 700 /run/user/1
        chown 1:1 /run/user/1
        boot ;;
esac
for name in $next; do starts "$name"; done
ctl is-active --quiet agent.service

# The old agent runs. What is left of the install it can always undo.
says "installed $one" || "$helper" rollback
says "installed $one"
disk old
[ "$(cat "$mark")" = "$two" ]
