#!/bin/sh
# Inside a scratch, mapped-root tree only. Roll a pair whose old process works
# on after the switch, for longer than a step of the helper can take. A step
# that waits for it fails at that limit: it only ends when this script says so.
set -eu
src=$(cd "$(dirname "$0")" && pwd)
. "$src/rehearse-setup.sh"

# Told to stop, a process says so, works on, and in the end fails.
program() {
    printf '#!/bin/sh\n# %s\n' "$1"
    cat <<SCRIPT
trap 'echo told > $base/home/\$1.told; read -r go < $base/home/\$1.end; exit 3' TERM
echo "$1 \$\$" > $base/home/\$1.runs
systemd-notify --ready
tail -f /dev/null & wait
SCRIPT
}
for slot in a b; do
    mkfifo "home/$slot.told" "home/$slot.end"
    sed -i 's/^\[Service\]/&\nKillMode=mixed\nTimeoutStopSec=infinity/' "$units/v3-$slot.service"
done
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
# Each stop but that of a new slot is queued when the helper returns.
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

# The new version fails. The old process goes on, however often it is asked.
stage two 2
"$helper" start-b
"$helper" rollback
"$helper" abandon &
told b
echo go > home/b.end
wait $!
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

# Healthy, and then not: the switch is over, so the new slot itself is told to
# stop and comes again with the version put back, once.
stage three 3
"$helper" start-a
"$helper" drain
queued b
"$helper" rollback
"$helper" abandon
queued a
selected a
is b "$two" deactivating
echo go > home/a.end
ctl start v3-a.service
back=$(cat home/a.runs)
[ "${back% *}" = two ]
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
queued b
selected b
is a "$back" deactivating
echo go > home/b.end
ctl start v3-b.service
[ "$(cut -d' ' -f1 home/b.runs)" = two ]
let_end a
"$helper" verify
trap - EXIT
