#!/bin/sh
# Inside a scratch, mapped-root tree only. Roll a pair whose old process works
# on after the switch, for longer than a step of the helper can take. A step
# that waits for it fails at that limit: it only ends when this script says so,
# or by force.
set -eu
src=$(cd "$(dirname "$0")" && pwd)
. "$src/rehearse-setup.sh"

# Told to stop, a process says so, works on, and in the end fails.
program() {
    printf '#!/bin/sh\n# %s\n' "$1"
    cat <<SCRIPT
trap 'echo told > $base/home/\$1.told; read -r go < $base/home/\$1.end; exit 3' TERM
echo "$1 \$\$" > $base/home/\$1.runs
echo "$1 \$\$" > $base/home/\$1.up
systemd-notify --ready
tail -f /dev/null & wait
SCRIPT
}
for slot in a b; do
    mkfifo "home/$slot.told" "home/$slot.end" "home/$slot.up"
    sed -i 's/^\[Service\]/&\nKillMode=mixed\nTimeoutStopSec=infinity/; s/^RestartSec=.*/RestartSec=0/' "$units/v3-$slot.service"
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
# The same after a reboot in between, with the uptime counted from zero.
stage two 2
echo 'another-boot 99999999999' > "private/$(readlink private/live)/from"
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
echo 'another-boot 99999999999' > "private/$(readlink private/live)/until"
"$helper" abandon
is a "$old" active

# One that crashes during the install, with the new file not yet in place, has
# the right version too. The helper waits there until this script goes on.
mkfifo placing placed
exec 8<> placing 9<> placed
cp /usr/bin/install real/install
cat > install <<SCRIPT
#!/bin/sh
$base/real/install "\$@" || exit
echo placing > $base/placing
read -r go < $base/placed
SCRIPT
chmod 755 install
mount --bind install /usr/bin/install
{ stage two 2 || { echo failed >&8; false; }; } 8<> placing 9>&- &
staging=$!
read -r word <&8
[ "$word" = placing ]
ctl reset-failed v3-a.service
crash "$old"
old=$up
[ "${old% *}" = one ]
echo go >&9
wait "$staging"
umount /usr/bin/install
exec 8>&- 9>&-
"$helper" start-b
"$helper" rollback
"$helper" abandon
idle b
is a "$old" active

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
trap - EXIT
