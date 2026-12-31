#!/bin/sh
# Inside a scratch, mapped-root tree only. The helper still checks ownership,
# pins the stage inode and uses its real two journals and reservation.
set -eu
src=$(dirname "$0")
# Every sync goes through fsync() in common.sh, one operand at a time (hgl-ai#3207).
if grep -Hn 'bin/[a-z]*sync' "$src/common.sh" "$src/hgl-ai-deploy" | grep -v '/common.sh:[0-9]*:.*fsync_tool=/usr/bin/'; then exit 1; fi
[ "$(id -u)" = 0 ] && [ "$(stat -c %u .)" = 0 ]
[ ! -e ./private ] || exit 2
chmod 0711 .
mkdir -m 700 stage private
trap 'chown -R 0 stage' EXIT
base=$(pwd)
sed "s|^root=/$|root=$base|" "$src/common.sh" > common.sh
cp "$src/hgl-ai-deploy" .
chmod 0755 hgl-ai-deploy
printf 'binary %s/program\ndeploy_user %s\nstage %s/stage\n' "$base" "$(id -nu 1)" "$base" > profile
cat > manager <<'SCRIPT'
#!/bin/sh
set -eu
cd "${0%/*}"
echo "$*" >> calls
case $1 in
    settled) test ! -e busy ;;
    ready) test -e ready ;;
esac
SCRIPT
chmod 755 manager
printf 'manager %s/manager\n' "$base" >> profile
echo a > private/slot
chown 1 stage
printf 'old' > program
chmod 755 program
. ./common.sh
read_profile
old=1111111111111111111111111111111111111111.20261218-161000-2b3c4d
new=2222222222222222222222222222222222222222.20261218-161001-2b3c4e
mkdir -p private/a/new
cp -p program private/a/new
manifest '' > private/a/new/digests
printf 'install %s over %s\nrollback %s over %s\n' "$new" "$old" "$old" "$new" > private/a/journal
mkdir private/a/old
cp -p private/a/new/program private/a/new/digests private/a/old/
echo complete > private/a/phase
ln -s a private/live

refuse() {
    if "$@" > out 2>&1; then echo "unexpected success: $*" >&2; exit 1; else result=$?; fi
    cat out
}


refuse "$helper" status extra
[ "$result" = 2 ]
refuse "$helper" --rollback
[ "$result" = 2 ]
printf 'new' > stage/program
echo "$new" > stage/commit
refuse "$helper" check
chown 1 stage/program stage/commit
"$helper" check > checked
grep -Fx "checked $new over $old" checked
printf 'changed' > stage/program
cp program program.deploy-next
"$helper" --reserved install < program
[ ! -e program.deploy-next ]
[ "$(cat private/live/journal)" = "install $new over $old" ]
[ "$(cat program)" = new ]
"$helper" status | grep -Fx "installed $new"
refuse "$helper" --reserved install < program
touch busy
refuse "$helper" start-b
[ "$("$helper" selection)" = a ]
rm busy
"$helper" start-b
[ "$("$helper" selection)" = 'start b' ]
refuse "$helper" drain
[ "$("$helper" selection)" = 'start b' ]
touch ready
"$helper" drain
[ "$("$helper" selection)" = b ]
grep -Fx 'retire a b' calls
"$helper" start-a
"$helper" rollback
[ "$(cat private/live/journal)" = "rollback $old over $new" ]
"$helper" abandon
[ "$("$helper" selection)" = b ]
grep -Fx 'abandon a' calls
grep -Fx 'restore b' calls
[ "$(cat program)" = old ]
"$helper" status | grep -Fx "previous $new"
refuse "$helper" rollback
rm stage/program
ln -s "$binary" stage/program
refuse "$helper" check
