#!/bin/sh
# Called by credential-isolation-integration in an empty, mapped working
# directory. Only the test copies have a relative root and an interruption.
set -eu
src=$(dirname "$0")
[ "$(id -u)" = 0 ] && [ "$(stat -c %u .)" = 0 ]
[ ! -e ./etc ] && [ ! -e ./usr ] || exit 2
chmod 0711 .
mkdir -p etc/hgl-ai usr/local/bin usr/local/libexec var/lib/hgl-ai-deploy/private stage
chmod 0711 usr usr/local usr/local/bin var var/lib var/lib/hgl-ai-deploy
chmod 0700 stage var/lib/hgl-ai-deploy/private
trap 'chown -R 0 stage' EXIT
# The fixture contains only synthetic data. Preserve probe diagnostics here.
# uutils sync with a file operand but no flag syncs every filesystem, so it
# waits for other builds. -d keeps each call on its operand (hgl-ai#3127).
sed 's|^root=/$|root=.|; s|/usr/bin/sudo |./sudo |; s| 2>/dev/null$||; s|/usr/bin/sync |&-d |' "$src/common.sh" > ./common.sh
sed 's|^\. /usr/local/libexec/hgl-ai-deploy-common.sh$|. ./common.sh|; s|/usr/bin/sync |&-d |' "$src/hgl-ai-deploy" > ./deploy
sed '/^        \/usr\/bin\/mv -fT "\$tmp"/a\
        exit 42
' ./deploy > ./interrupt
sed '/mv -Tf .*restored.*journal/i\
    exit 43
' ./deploy > ./before-journal
sed '/mv -Tf .*restored.*journal/a\
    exit 44
' ./deploy > ./after-journal
sed '/publish_phase .* grants-owed/a\
    exit 45
' ./deploy > ./before-grants
sed '/ln .*new\/hgl-ai.*probe\/hgl-ai/a\
    kill -KILL "$$"
' ./deploy > ./after-link
chmod 0755 ./deploy ./interrupt ./before-journal ./after-journal ./before-grants ./after-link
sed -n '/^bootstrap() {/,/^}/p; /^sudoers() {/,/^}/p; /^service_unit() {/,/^}/p; /^verify_supervision() (/,/^)/p' "$src/install.sh" |
    sed 's|/usr/bin/sync |&-d |' > ./setup
. ./common.sh
. ./setup

refuse() {
    if "$@" > out 2>&1; then echo "unexpected success: $*" >&2; exit 1; else result=$?; fi
    cat out
}

assert_clean() {
    [ -z "$(find "$base" -mindepth 1 -maxdepth 1 ! -name private -print)" ] ||
        { echo 'exposed probe files remain' >&2; exit 1; }
    [ ! -e "$state/dispatch" ] && [ ! -e "$state/setpriv" ]
}

# Before configuration exists, only usage errors are possible for bad verbs.
refuse ./deploy status extra
[ "$result" = 2 ]
refuse ./deploy --rollback
[ "$result" = 2 ]

cat > "$profile" <<EOF
deploy_user $(id -nu 1)
operator $(id -nu 4)
home /private-home
stage /stage
server $(id -nu 2) /server
service $(id -nu 3) /client
train $(id -nu 3) $(id -nu 5) demo
file /usr/local/bin/hgl-ai
file /usr/local/libexec/hgl-approve-and-merge
file /usr/local/bin/hgl-buildwatch
file /usr/local/bin/hgl-builder-step
EOF
read_profile
identities
sudoers > policy
service_unit > unit
grep -F "User=$deploy_user" unit
[ "$(grep -c "^$deploy_user ALL=" policy)" = 4 ]
[ "$(grep -c -- '--supervised' policy)" = 2 ]
grep -Fx "$deploy_user ALL=(root) NOPASSWD: NOSETENV: $helper install, $helper --reserved install" policy
for verb in status check; do
    grep -Fx "$deploy_user ALL=(root) NOPASSWD: NOSETENV: $helper $verb, $helper --supervised $verb" policy
done
# Exercise the installer's refusal check with the mapped root helper. The
# installed verification also tests the real login, policy and sudo transport.
as_deploy() {
    [ "$1" = /usr/bin/sudo ] && [ "$2" = -n ] && [ "$3" = "$helper" ] || exit 2
    shift 3
    ./deploy "$@" 9<&-
}
chown 1 stage
other=./usr/local/libexec/hgl-approve-and-merge
cat > ./sudo <<'EOF'
#!/bin/sh
set -eu
[ "$(id -u)" = 3 ]
grep -Eq '^NoNewPrivs:[[:space:]]+0$' /proc/self/status
[ "$*" = "-n -u $(id -nu 5) -- ./usr/local/libexec/hgl-approve-and-merge --check-train demo" ]
[ ! -e refuse-train ]
EOF
chmod 0755 ./sudo

# Wait for a different session to hold the lock, then let the main process
# exit. Namespace teardown must release it before the probe returns.
mkfifo -m 0666 ready hold
touch guard
chmod 0644 guard
as_service "$server" /bin/sh -ec '
    setsid /bin/sh -ec "exec 8<guard; flock 8; echo ready > ready; read done < hold" &
    read signal < ready
    test "$signal" = ready
'
flock -n guard true

cat > "$binary" <<'EOF'
#!/bin/sh
set -eu
[ -z "${POISON-}" ]
grep -Eq '^NoNewPrivs:[[:space:]]+1$' /proc/self/status
case $(id -u) in 2) config=/server ;; 3) config=/client ;; *) exit 5 ;; esac
if [ "$*" = 'config check /server' ] && [ "$0" != ./usr/local/bin/hgl-ai ] && [ -e pause-probe ]; then
    echo started > probe-started
    read resume < probe-release
    if [ -d /proc/self/fd/9 ]; then
        echo inherited-lock
    elif grep -qx '# held candidate' "$0"; then
        echo original
    else
        echo replaced
    fi > probe-observed
fi
case "$*" in
    --version) echo 'hgl-ai 1 (aaaaaaaaaaaa)' ;;
    "config check $config") exit 0 ;;
    "--config $config doctor --json")
        printf '[{"level":"fail","name":"existing","detail":"private"}'
        if [ "$config" = /client ]; then printf ',{"level":"fail","name":"landing train demo"}'; fi
        echo ']'
        exit 1 ;;
    '--config /server server user apply --dry-run') [ "$0" = ./usr/local/bin/hgl-ai ] && [ ! -e refuse-grants ] ;;
    *) exit 9 ;;
esac
EOF
# Keep the inherited directory. Even "cd ." can resolve through private
# ancestors that the mapped service UID cannot traverse.
sed '/^cd \//d; s|    /usr/local/bin/hgl-ai --config|    ./usr/local/bin/hgl-ai --config|' \
    "$src/../hgl-approve-and-merge" > "$other"
echo '# original' >> "$other"
chmod 0755 "$binary" "$other"
for name in hgl-buildwatch hgl-builder-step; do
    install -m 0755 "$src/../$name" "./usr/local/bin/$name"
    cp "$src/../$name" "stage/$name"
    chown 1 "stage/$name"
done
verify_supervision
sha256sum $files > original
(lock_state; bootstrap)
export POISON=1
./deploy status | grep '^installed aaaaaaaaaaaa$'
refuse ./deploy rollback
sed s/aaaaaaaaaaaa/bbbbbbbbbbbb/ "$binary" > good
sed s/original/updated/ "$other" > wrapper
cp wrapper stage/hgl-approve-and-merge
chown 1 stage/hgl-approve-and-merge
cp good stage/hgl-ai
refuse ./deploy check
grep 'wrong owner or type' out
rm stage/hgl-ai
ln -s ../good stage/hgl-ai
chown -h 1 stage/hgl-ai
refuse ./deploy check
grep 'wrong owner or type' out
rm stage/hgl-ai

stage_good() {
    cp good stage/hgl-ai
    chown 1 stage/hgl-ai
}
stage_good
unshare --setuid 1 sh -ec 'test -w stage/hgl-ai && test ! -w usr/local/bin/hgl-ai && test ! -r var/lib/hgl-ai-deploy/private'
./deploy status > out
grep '^artifact hgl-ai$' out
grep '^artifact hgl-approve-and-merge$' out
grep '^artifact hgl-buildwatch$' out
grep '^artifact hgl-builder-step$' out
touch refuse-train
refuse ./deploy check
grep 'installed landing check failed' out
rm refuse-train
sed 's/landing train demo/landing train other/' good > stage/hgl-ai
refuse ./deploy check
grep 'uncovered landing train' out
truncate -s 536870913 stage/hgl-ai
refuse ./deploy check
grep 'size limit for hgl-ai' out
stage_good
echo broken > stage/hgl-approve-and-merge
refuse ./deploy check
grep 'invalid script' out
sed 's/import --review/import --broken/' wrapper > stage/hgl-approve-and-merge
refuse ./deploy check
grep 'wrong review dispatch' out
assert_clean
sed 's/gh approve-and-merge "$@"/gh approve-and-merge "$1" "$2" "$4" "$3"/' wrapper > stage/hgl-approve-and-merge
refuse ./deploy check
grep 'wrong merge dispatch' out
sed 's/ --source-repo "$source_repo"//' wrapper > stage/hgl-approve-and-merge
refuse ./deploy check
grep 'wrong source dispatch' out
sed 's/release-stale-local/broken-stale/' wrapper > stage/hgl-approve-and-merge
refuse ./deploy check
grep 'wrong stale dispatch' out
# A wrapper that ties dry-run to JSON gets both diagonal cases right.
sed 's/case "$action" in check)/case "$output" in json)/; s/;; release)/;; text)/' \
    wrapper > stage/hgl-approve-and-merge
refuse ./deploy check
grep 'wrong stale-check-text dispatch' out
sed 's/json) set -- --json "$@"/json) if [ "$action" = check ]; then set -- --json "$@"; fi/' \
    wrapper > stage/hgl-approve-and-merge
refuse ./deploy check
grep 'wrong stale-release-json dispatch' out
cp wrapper stage/hgl-approve-and-merge
printf '%s\n' '#!/bin/sh' '# exec hgl-ai build watch' 'exit 1' > stage/hgl-buildwatch
refuse ./deploy check
grep 'watcher probe returned' out
assert_clean
sed 's/--after/--broken/' "$src/../hgl-buildwatch" > stage/hgl-buildwatch
refuse ./deploy check
grep 'wrong watcher dispatch' out
sed 's/exec hgl-ai build watch --after "$after"/hgl-ai build watch --after "$after" || exit 0/' \
    "$src/../hgl-buildwatch" > stage/hgl-buildwatch
refuse ./deploy check
grep 'watcher probe returned 0, expected 37' out
cp "$src/../hgl-buildwatch" stage/hgl-buildwatch
printf '%s\n' '#!/bin/sh' '# exec /usr/bin/setpriv' 'exit 1' > stage/hgl-builder-step
refuse ./deploy check
grep 'builder probe returned' out
assert_clean
sed 's/--clear-groups/--keep-groups/' "$src/../hgl-builder-step" > stage/hgl-builder-step
refuse ./deploy check
grep 'wrong builder dispatch' out
assert_clean
sed 's|^exec /usr/bin/setpriv|/usr/bin/setpriv|; s/"$@"$/"$@" || exit 0/' \
    "$src/../hgl-builder-step" > stage/hgl-builder-step
refuse ./deploy check
grep 'builder probe returned 0, expected 38' out
cp "$src/../hgl-builder-step" stage/hgl-builder-step
for name in hgl-buildwatch hgl-builder-step; do
    printf '\n# staged variant of %s\n' "$name" >> "stage/$name"
    if cmp -s "stage/$name" "./usr/local/bin/$name"; then exit 1; fi
done
(cd stage && sha256sum hgl-buildwatch hgl-builder-step) > updated

# Recovery must leave lookalikes alone, even when a symlink points at one.
mkdir "$base/probe.keep"
echo unrelated > "$base/probe.keep/hgl-ai"
ln -s probe.keep "$base/probe"
refuse ./deploy check
grep 'unprotected .*probe' out
rm "$base/probe"
refuse ./after-link check
[ "$result" = 137 ]
cmp good "$base/probe/hgl-ai"
./deploy status > out
cmp good "$base/probe/hgl-ai"
./deploy check
grep '^unrelated$' "$base/probe.keep/hgl-ai"
rm "$base/probe.keep/hgl-ai"
rmdir "$base/probe.keep"
assert_clean

# Kill the helper during a direct probe, outside the version subshell.
# The orphan must retain its original pathname until its namespace exits.
mkfifo -m 0666 probe-started probe-release probe-observed
touch pause-probe
echo '# held candidate' >> stage/hgl-ai
./deploy check > held-check 2>&1 &
helper_pid=$!
read started < probe-started
[ "$started" = started ]
kill -KILL "$helper_pid"
rc=0
wait "$helper_pid" || rc=$?
[ "$rc" = 137 ]
rm pause-probe
stage_good
retry=0
./deploy check > out 2>&1 || retry=$?
echo resume > probe-release
read observed < probe-observed
[ "$retry" = 1 ]
grep '^deploy: busy$' out
[ "$observed" = original ]
# Wait on the actual release event, then let the next check reclaim the path.
flock "$state" /usr/bin/true
./deploy check
cmp good "$state/checked/new/hgl-ai"
assert_clean

sed s/existing/different/ good > stage/hgl-ai
refuse ./deploy check
grep 'installed .*existing' out
grep 'candidate .*different' out
grep 'new doctor failure' out
! grep private out
refuse ./deploy install
sed 's/exit 0/exit 5/' good > stage/hgl-ai
refuse ./deploy check
grep 'config check failed' out
sed 's/"fail"/"invalid"/' good > stage/hgl-ai
refuse ./deploy check
grep 'invalid doctor' out

stage_good
./deploy check
echo damaged >> "$state/checked/new/hgl-ai"
refuse ./deploy install
grep 'digest mismatch' out
sha256sum -c original
./deploy check
echo unchecked > stage/hgl-ai
(
    exec 8< "$binary"
    flock -xn 8
    ./deploy --reserved install <&8 8<&-
)
cmp good "$binary"
cmp wrapper "$other"
(cd ./usr/local/bin && sha256sum -c -) < updated
./deploy status > out
grep '^installed bbbbbbbbbbbb$' out
grep '^previous aaaaaaaaaaaa$' out
refuse ./deploy install
./deploy rollback
sha256sum -c original
refuse ./deploy rollback

stage_good
./deploy check
refuse ./interrupt install
[ "$result" = 42 ]
cmp good "$binary"
grep '^# original$' "$other"
refuse ./deploy status
grep 'incomplete' out
refuse ./deploy check
refuse ./before-journal rollback
[ "$result" = 43 ]
sha256sum -c original
refuse ./deploy status
grep 'incomplete rollback' out
refuse ./after-journal rollback
[ "$result" = 44 ]
refuse ./deploy status
grep 'incomplete rollback' out
./deploy rollback
sha256sum -c original
./deploy status | grep '^rollback aaaaaaaaaaaa over bbbbbbbbbbbb$'

./deploy check
refuse ./before-grants install
[ "$result" = 45 ]
refuse ./deploy status
grep grants-owed out
inode=$(stat -c %i "$binary")
touch refuse-grants
refuse ./deploy check
refuse ./deploy status
grep grants-failed out
rm refuse-grants
touch refuse-train
refuse ./deploy check
refuse ./deploy status
grep landing-failed out
rm refuse-train
./deploy check | grep '^verified installed$'
[ "$(stat -c %i "$binary")" = "$inode" ]
refuse ./deploy install
touch refuse-grants
refuse ./deploy rollback
refuse ./deploy status
grep grants-failed out
rm refuse-grants
./deploy check | grep '^verified installed$'
sha256sum -c original
refuse ./deploy rollback
