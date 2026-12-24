#!/bin/sh
# Inside a scratch, mapped-root tree only. The program of a pair is replaced
# before one of its services starts, and never under one that runs or will.
set -eu
src=$(cd "$(dirname "$0")" && pwd)
. "$src/rehearse-setup.sh"

# Check a version, then give it to the helper by VERB.
give() {
    program "$2" > stage/program
    image "$3" > stage/commit
    echo >> stage/commit
    chown 1 stage/program stage/commit
    "$helper" check
    "$helper" --reserved "$1" < program
}
has() {
    grep -Fx "# $1" program
    "$helper" status > out
    grep -Fx "installed $(image "$2")" out
}
busy='so the pair is in use'

# A pair that never ran. An ordinary install still wants a running slot.
boot
refuse 'is not running alone' give install two 2
give install-idle two 2
has two 2
[ "$("$helper" selection)" = a ]

# Somebody starts a slot just as the helper has asked about it for the Nth time.
start_after() {
    echo "$1" > home/race
    chown 1 home/race
    mv systemctl whole
    cat > systemctl <<SCRIPT
#!/bin/sh
$base/whole "\$@" || exit
case "\$*" in
    *'=UnitFileState --value v3-b.service')
        read -r n < $base/home/race
        echo \$((n - 1)) > $base/home/race
        [ "\$n" != 1 ] || $base/real/systemctl --user start v3-a.service || : ;;
esac
SCRIPT
    chmod 755 systemctl
    umount /usr/bin/systemctl
    mount --bind systemctl /usr/bin/systemctl
}
# After the first look it has the old program, and that stays the installed one.
start_after 1
refuse 'a service started meanwhile' give install-idle three 3
uncut
[ "$(cat home/race)" = 0 ]
has two 2
[ "$(cat home/a.runs)" = two ]
ctl is-active --quiet v3-a.service
ctl stop v3-a.service
# After the second there is no program to start, and then only the new one.
rm home/a.runs
start_after 2
give install-idle three 3
uncut
[ "$(cat home/race)" = 0 ]
has three 3
[ ! -e home/a.runs ]
ctl stop v3-a.service
give install-idle two 2
ctl enable --now v3-a.service
serves a two

# It runs: no.
refuse "$busy" give install-idle three 3
has two 2
serves a two
stage three 3
"$helper" start-b
"$helper" drain
serves b three

# Taken out of use, and into use again. The slot stays the selected one.
ctl stop v3-b.service
refuse "$busy" give install-idle four 4
ctl disable v3-b.service
give install-idle four 4
[ "$("$helper" selection)" = b ]
ctl enable --now v3-b.service
serves b four
"$helper" verify
stage five 5
"$helper" start-a
"$helper" drain
serves a five

# A start that waits for another service.
ctl disable --now v3-a.service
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
refuse "$busy" give install-idle six 6
ctl stop v3-a.service hold.service

give install-idle six 6
has six 6

# Services that no roll could use.
sed -i 's/^Type=.*/Type=exec/' "$units/v3-a.service"
ctl daemon-reload
refuse 'is not Type=notify' give install-idle seven 7
sed -i "s|^Type=.*|Type=notify|; s|^ExecStart=.*|ExecStart=/usr/bin/true|" "$units/v3-a.service"
ctl daemon-reload
refuse "does not start $base/program" give install-idle seven 7

# Without its services it is no pair.
rm "$units/v3-a.service" "$units/v3-b.service"
ctl daemon-reload
refuse 'is not loaded' give install-idle seven 7
has six 6

# A helper without a manager has no pair to fill.
sed -i '/^manager/d' profile
( . ./common.sh; read_profile; for d in private/*/new private/*/old; do
    [ ! -e "$d/digests" ] || { manifest "$base/$d" > d; cp d "$d/digests"; }; done )
refuse 'not a service' give install-idle seven 7
