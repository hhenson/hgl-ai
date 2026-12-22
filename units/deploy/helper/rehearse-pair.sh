#!/bin/sh
# Inside a scratch, mapped-root tree only. Cut a drain off after each of its
# steps, put the old binary back and abandon. One enabled slot must run it.
set -eu
src=$(dirname "$0")
[ "$(id -u)" = 0 ] && [ "$(stat -c %u .)" = 0 ]
[ ! -e ./private ] || exit 2
chmod 0711 .
mkdir -m 700 private private/a slots
base=$(pwd)
sed "s|^root=/$|root=$base|" "$src/common.sh" > common.sh
cp "$src/hgl-ai-deploy" .
# The steps of systemd-pair, on files. A slot's file holds what it runs.
cat > manager <<'SCRIPT'
#!/bin/sh
set -eu
cd "${0%/*}"
# Fail after a step, as if the helper was killed there.
step() { [ "$(cat cut)" != "$1" ] || { echo none > cut; exit 9; }; }
case $1 in
    ready) test -e "slots/$2.active"; step ready ;;
    retire)
        touch "slots/$3.enabled"; step enable
        rm -f "slots/$2.enabled"; step disable
        rm -f "slots/$2.active"; step stop ;;
    abandon) rm -f "slots/$2.active" ;;
    restore) cat program > "slots/$2.active" ;;
    *) exit 2 ;;
esac
SCRIPT
printf 'binary %s/program\ndeploy_user %s\nstage %s\nmanager %s/manager\n' \
    "$base" "$(id -nu 1)" "$base" "$base" > profile
image=1111111111111111111111111111111111111111.20261218-161000-2b3c4d
printf 'bootstrap %s over none\n' "$image" > private/a/journal
echo complete > private/a/phase
ln -s a private/live
printf 'old' > program
chmod 755 manager hgl-ai-deploy program

for cut in ready enable disable stop; do
    for alive in yes no; do
        # The new process passed its health check in slot b.
        rm -f slots/*
        touch slots/a.enabled
        printf old > slots/a.active
        printf new > slots/b.active
        echo 'start b' > private/slot
        echo "$cut" > cut
        if "$base/hgl-ai-deploy" drain 2> out; then echo "no cut at $cut" >&2; exit 1; fi
        [ "$(cat cut)" = none ]
        # Then it failed the next one, and may have ended.
        [ "$alive" = yes ] || rm slots/b.active
        for again in 1 2; do
            "$base/hgl-ai-deploy" abandon
            [ "$(cat slots/*.active)" = old ]
            set -- slots/*.active
            [ "$#" = 1 ]
            slot=$(basename "$1" .active)
            [ "$(cd slots && echo ./*.enabled)" = "./$slot.enabled" ]
            [ "$("$base/hgl-ai-deploy" selection)" = "$slot" ]
        done
    done
done
