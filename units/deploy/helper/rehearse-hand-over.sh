#!/bin/sh
# Inside a scratch, mapped-root tree only. Roll a pair whose old process works
# on after the switch, for longer than a step of the helper can take. A step
# that waits for it fails at that limit: it only ends when this script says so,
# or by force.
set -eu
src=$(cd "$(dirname "$0")" && pwd)
. "$src/rehearse-setup.sh"

# The helper tells versions by the program that runs, so each is a real one: a shell
# with its name behind it. Told to stop, a process says so, works on, and in the end
# fails.
program() {
    if [ "$1" = script ]; then printf '#!/bin/sh\nexit 1\n'; return; fi
    cat "$(readlink -f /bin/sh)"
    printf '\n%s\n' "$1"
}
cat > run.sh <<SCRIPT
trap 'echo told > $base/home/\$1.told; read -r go < $base/home/\$1.end; exit 3' TERM
version=\$(tail -n 1 /proc/\$\$/exe)
echo "\$version \$\$" > $base/home/\$1.runs
echo "\$version \$\$" > $base/home/\$1.up
systemd-notify --ready
tail -f /dev/null & wait
SCRIPT
chmod 644 run.sh
for slot in a b; do
    mkfifo "home/$slot.told" "home/$slot.end" "home/$slot.up"
    sed -i 's/^\[Service\]/&\nKillMode=mixed\nTimeoutStopSec=infinity/; s/^RestartSec=.*/RestartSec=0/' "$units/v3-$slot.service"
    sed -i "s|^ExecStart=.*|ExecStart=$base/program $base/run.sh $slot|" "$units/v3-$slot.service"
done
exec 6<> home/a.up 7<> home/b.up
chown -R 1:1 home
program one > program
echo 'hands_over maybe' >> profile
refuse 'hands_over takes yes' "$helper" selection
sed -i 's/maybe/yes/' profile
echo 60 > manager_seconds
( . ./common.sh; read_profile; cd "$base/private/a/new"; cp -p "$binary" .; manifest "" > digests )

# The process of SLOT, by version and PID. Its unit has STATE.
is() {
    [ "$(cat "home/$1.runs")" = "$2" ]
    [ "$(ctl show -P MainPID "v3-$1.service")" = "${2#* }" ]
    [ "$(ctl show -P ActiveState "v3-$1.service")" = "$3" ]
}
# Kill the process LAST of slot a, which systemd then starts again. Its line can be
# read already.
crash() {
    ctl reset-failed v3-a.service
    ctl kill --signal=SIGKILL --kill-whom=all v3-a.service
    until [ "$up" = "$1" ]; do read -r up <&6; done
    read -r up <&6
    ctl start v3-a.service
    is a "$up" active
}
idle() { [ "$(ctl show -P ActiveState "v3-$1.service")" = inactive ]; }
# The stop of an old slot is queued when the helper returns.
queued() {
    job=$(ctl show -P Job "v3-$1.service")
    [ "${job:-0}" != 0 ] || { echo "v3-$1.service was not told to stop" >&2; exit 1; }
    told "$1"
}
told() { read -r word < "home/$1.told"; [ "$word" = told ]; }
# Let the old process end, and wait until systemd has seen it.
let_end() {
    echo go > "home/$1.end"
    ctl stop "v3-$1.service"
}
selected() { [ "$("$helper" selection)" = "$1" ]; }

boot
ctl enable --now v3-a.service
"$helper" verify > out
grep -Fx 'hands_over yes' out
old=$(cat home/a.runs)
# A script runs as its interpreter, so nothing would tell its version.
refuse 'is no ELF program' stage script 9
is a "$old" active

# The new version fails, and is not given time to finish. The old process goes
# on, however often it is asked.
stage two 2
"$helper" start-b
"$helper" rollback
"$helper" abandon
idle b
for again in 1 2; do
    selected a
    is a "$old" active
    "$helper" abandon
done
is a "$old" active
[ "$(ctl show -P MainPID v3-b.service)" = 0 ]
# The same if the new slot was never started.
stage two 2
"$helper" rollback
"$helper" abandon
is a "$old" active
# And if the old process has ended by itself, the version put back starts.
stage two 2
ctl --no-block stop v3-a.service
told a
let_end a
"$helper" rollback
"$helper" abandon
is a "$(cat home/a.runs)" active
[ "$(cut -d' ' -f1 home/a.runs)" = one ]
[ "$(cat home/a.runs)" != "$old" ]
old=$(cat home/a.runs)

# The old process crashes while the new file is in place, and comes back as the
# new version. It ends on the version put back, and is then left alone.
came_back() {
    [ "${up% *}" = two ]
    "$helper" rollback
    "$helper" abandon
    selected a
    idle b
    old=$(cat home/a.runs)
    [ "${old% *}" = one ]
    "$helper" abandon
    is a "$old" active
}
stage two 2
crash "$old"
"$helper" start-b
came_back
stage two 2
"$helper" start-b
crash "$old"
came_back
# One that crashes after the file was put back has the right version.
stage two 2
"$helper" start-b
"$helper" rollback
crash "$old"
old=$up
[ "${old% *}" = one ]
"$helper" abandon
is a "$old" active
"$helper" abandon
is a "$old" active

# Nor is one ended that crashes right before the new file is renamed into place, or
# right after the old one is back, also where that rollback is cut off and comes again.
# At that rename, `how` says what happens.
mkfifo placing placed
exec 8<> placing 9<> placed
cp /usr/bin/mv real/mv
cat > mv <<SCRIPT
#!/bin/sh
case "\$*" in
    *" $base/program") read -r how < $base/how ;;
    *) how=go ;;
esac
case \$how in
    wait) echo placing > $base/placing; read -r go < $base/placed ;;
    cut) $base/real/mv "\$@"; exit 1 ;;
esac
exec $base/real/mv "\$@"
SCRIPT
chmod 755 mv
mount --bind mv /usr/bin/mv
right_version() {
    old=$up
    [ "${old% *}" = one ]
}
left_alone() {
    "$helper" rollback
    "$helper" abandon
    selected a
    idle b
    is a "$old" active
}
echo wait > how
{ stage two 2 || { echo failed >&8; false; }; } 9>&- &
staging=$!
read -r word <&8
[ "$word" = placing ]
crash "$old"
right_version
echo go >&9
wait "$staging"
echo go > how
"$helper" start-b
left_alone
stage two 2
"$helper" start-b
echo cut > how
if "$helper" rollback; then echo 'the rollback was not cut off' >&2; exit 1; fi
[ "$(cat private/live/phase)" = rollback ]
crash "$old"
right_version
echo go > how
left_alone
umount /usr/bin/mv

# The rejected process crashes while its program is looked at. The one that systemd
# starts then has the version put back, and is not ended for the other.
chown 1 placing placed
cp /usr/bin/sha256sum real/sha256sum
cat > sha256sum <<SCRIPT
#!/bin/sh
sum=\$($base/real/sha256sum "\$@") || exit
case \$1 in
    /proc/*)
        read -r look < $base/look
        case \$look in
            wait) echo placing > $base/placing; read -r go < $base/placed ;;
            other) sum=0 ;;
        esac ;;
esac
printf '%s\n' "\$sum"
SCRIPT
chmod 755 sha256sum
echo wait > look
chmod 644 look
stage two 2
crash "$old"
[ "${up% *}" = two ]
"$helper" rollback
mount --bind sha256sum /usr/bin/sha256sum
{ "$helper" abandon || { echo failed >&8; false; }; } 9>&- &
looking=$!
read -r word <&8
[ "$word" = placing ]
crash "$up"
right_version
echo go > look
echo go >&9
wait "$looking"
is a "$old" active
# A program that is neither version is no success, and is not ended.
echo other > look
refuse 'runs neither' "$helper" abandon
is a "$old" active
# The same where the two releases have the same bytes. A process with those is left alone.
echo go > look
stage one 2
"$helper" rollback
cmp private/live/new/program private/live/old/program
"$helper" abandon
is a "$old" active
echo other > look
refuse 'runs neither' "$helper" abandon
is a "$old" active
umount /usr/bin/sha256sum
"$helper" abandon
is a "$old" active
exec 8>&- 9>&-

# The switch ends while the old process works on. No roll until it has ended.
stage two 2
"$helper" start-b
"$helper" drain
queued a
selected b
is a "$old" deactivating
ctl is-enabled --quiet v3-b.service
if ctl is-enabled --quiet v3-a.service; then exit 1; fi
two=$(cat home/b.runs)
"$helper" drain
is a "$old" deactivating
refuse 'is not running alone' stage three 3
refuse 'is not running alone' "$helper" start-a
refuse 'is not running alone' "$helper" verify
selected b
is b "$two" active
let_end a
[ "$(ctl show -P ActiveState v3-a.service)" = failed ]
"$helper" verify

# Healthy, and then not: the switch is over, so the new slot itself is ended at
# once and comes again with the version put back, once. The old one works on.
stage three 3
"$helper" start-a
"$helper" drain
queued b
"$helper" rollback
"$helper" abandon
selected a
is b "$two" deactivating
back=$(cat home/a.runs)
[ "${back% *}" = two ]
is a "$back" active
"$helper" abandon
is a "$back" active
is b "$two" deactivating
let_end b

# The same with a switch that was cut off after the old one was told.
stage four 4
"$helper" start-b
cut_after '--no-block stop v3-a.service'
refuse 'failed with 1' "$helper" drain
uncut
selected 'switch b'
queued a
"$helper" rollback
"$helper" abandon
selected b
is a "$back" deactivating
is b "$(cat home/b.runs)" active
[ "$(cut -d' ' -f1 home/b.runs)" = two ]
let_end a
"$helper" verify

# An old process that serves on after each stop that it gets, as one does whose handoff
# failed. A repeated drain signals it only if the agent noted that, and waits for nothing.
cat > run.sh <<SCRIPT
trap 'echo told > $base/home/\$1.told' TERM
echo "\$(tail -n 1 /proc/\$\$/exe) \$\$" > $base/home/\$1.runs
systemd-notify --ready
tail -f /dev/null &
while :; do wait; done
SCRIPT
# Each kill that the login's manager is asked for is written down.
uncounted=$(cat systemctl)
mv systemctl whole
printf '%s\n' "$uncounted" |
    sed "2i [ \"\${2:-}\" != kill ] || echo \"\$*\" >> $base/kills" > systemctl
chmod 755 systemctl
umount /usr/bin/systemctl
mount --bind systemctl /usr/bin/systemctl
install -o 1 -g 1 -m 644 /dev/null kills
kills() { [ "$(grep -c . kills)" = "$1" ] || { cat kills >&2; exit 1; }; }
stage five 5
"$helper" start-a
"$helper" drain
queued b
let_end b
stage six 6
"$helper" start-b
[ "$("$helper" drain)" = pending ]
told a
five=$(cat home/a.runs)
kills 0
[ "$("$helper" drain)" = pending ]
kills 0
for again in 1 2; do
    touch stage/again
    chown 1 stage/again
    [ "$("$helper" drain)" = pending ]
    kills "$again"
    told a
    [ ! -e stage/again ]
    is a "$five" deactivating
    selected b
done
# One that has ended is not signalled, and that is no failure.
ctl kill --signal=SIGKILL --kill-whom=all v3-a.service
ctl stop v3-a.service
kills 3
touch stage/again
chown 1 stage/again
[ -z "$("$helper" drain)" ]
kills 3
[ ! -e stage/again ]
"$helper" verify
trap - EXIT
