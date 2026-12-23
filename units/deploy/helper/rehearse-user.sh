#!/bin/sh
# Inside a scratch, mapped-root tree only. Roll a pair in a real user manager.
# Then with scripted managers: the same two labels in both, and answers that a
# real one does not give when asked.
set -eu
src=$(cd "$(dirname "$0")" && pwd)
. "$src/rehearse-setup.sh"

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
    cut_after "$cut"
    refuse "$cut: failed" "$helper" drain
    [ "$("$helper" selection)" = 'switch b' ]
    uncut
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
