#!/bin/sh
set -eu
umask 077
cd "$(dirname "$0")"
/bin/sh -n bootstrap.sh
/bin/sh -n doubles.sh
fixture=$(mktemp -d "${TMPDIR:?}/bootstrap.XXXXXXXX")
cleanup() {
    # The intermediate Git directory is deliberately read-only in one test.
    if [ -d "$fixture/Library/versions" ]; then chmod u+w "$fixture/Library/versions"; fi
    rm -rf "$fixture"
}
trap cleanup EXIT
fixture=$(cd "$fixture" && pwd -P)
library=$fixture/Library
daemons=$library/LaunchDaemons
parent=$library/fixture-v3
stage=$parent/bootstrap
runner=$stage/bootstrap.sh
state=$fixture/state
mkdir -p "$daemons" "$stage/tools" "$parent/a" "$parent/b/toolchain/bin" "$state" "$fixture/commands"
chmod 755 "$library" "$daemons" "$parent" "$stage" "$stage/tools"
for cmd in scutil id dscl sysadminctl dseditgroup stat df sudo launchctl mkdir access chown mv; do
    install -m 755 doubles.sh "$fixture/commands/$cmd"
done
# Redirect the reviewed script like client/macos.rs tests. No root/test switch
# in the actual installer. Include the whole mock Library in ancestor checks.
sed -e "s|^library=/Library$|library=$library|" \
    -e "s|^export PATH=|export PATH=$fixture/commands:|" \
    -e "s|/bin/test |$fixture/commands/access |" \
    -e "s|^        root=/$|        root=$fixture/|" \
    -e "s|while \[ -n \"\$dir\" \]|while [ \"\$dir\" != \"$fixture\" ]|" \
    bootstrap.sh > "$runner"
chmod 755 "$runner"
grep -Fx "library=$library" "$runner" >/dev/null
grep -F "PATH=$fixture/commands:" "$runner" >/dev/null

printf '%s\n' host=fixture seat=_v3seat seat_uid=471 seat_gid=77 seat_home="$parent/a" \
    build=_v3build build_uid=472 build_gid=77 build_home="$parent/b" git_dir="$stage/tools" \
    min_free_kib=500 endpoint=nats://private.invalid:1234 > "$stage/profile"
cp "$stage/profile" "$state/profile"
echo 0 > "$state/root"
owner() {
    mkdir -p "$state/owners${1%/*}"
    echo "$2" > "$state/owners$1.uid"
}
group_of() {
    mkdir -p "$state/groups-of${1%/*}"
    echo "$2" > "$state/groups-of$1.gid"
}
owner "$parent/a" 471
owner "$parent/b" 472
owner "$parent/b/toolchain" 472
owner "$parent/b/toolchain/bin" 472
echo fixture > "$state/host"
echo staff > "$state/groups"
printf '%s\n' '_v3seat 471' '_v3build 472' '_old 470' > "$state/users"
account() {
    echo "UniqueID: $2" > "$state/$1.UniqueID"
    echo 'PrimaryGroupID: 77' > "$state/$1.PrimaryGroupID"
    echo 77 > "$state/$1.gid"
    echo 'dsAttrTypeNative:IsHidden: 1' > "$state/$1.IsHidden"
    echo "UserShell: /usr/bin/false" > "$state/$1.UserShell"
    echo "NFSHomeDirectory: $parent/$3" > "$state/$1.NFSHomeDirectory"
}
account _v3seat 471 a
account _v3build 472 b
for file in "$parent/b/toolchain/bin/cargo" "$parent/b/toolchain/bin/rustc"; do
    echo 'exit 99' > "$file"
    chmod 755 "$file"
    owner "$file" 472
done
# An admin-managed Git symlink to a hardlinked executable. Only the roles
# may probe it, and output from the probe must not reach the transcript.
mkdir "$library/package"
printf '%s\n' '#!/bin/sh' "state=$state" '
uid=$(id -u)
case "$uid:$*" in
    471:--version|472:--version) ;;
    *) touch "$state/forbidden"; exit 1 ;;
esac
echo "$uid" >> "$state/git-probes"
echo credential-value
echo credential-value >&2
[ ! -e "$state/git-error.$uid" ]' > "$library/package/git"
chmod 755 "$library/package/git"
ln "$library/package/git" "$library/package/git-link"
ln -s "$library/package/git" "$stage/tools/git"
chmod 775 "$stage/tools" "$library/package"
for path in "$stage/tools" "$library/package" "$library/package/git"; do owner "$path" 501; done
old=$library/retired
mkdir "$old"
echo preserve > "$old/data"
echo preserve > "$daemons/retired.builder.plist"
echo preserve > "$state/loaded.retired.builder"
label=org.hgl-ai.v3
out=$fixture/result
fail() { echo "FAIL $case_name" >&2; cat "$out" >&2; exit 1; }
run() {
    rc=0
    "$runner" "$@" <&- >"$out" 2>&1 || rc=$?
    [ ! -e "$state/forbidden" ] || fail
    if grep -Eq 'private.invalid|_v3|credential-value|/Library/' "$out"; then fail; fi
}
reject() {
    case_name=$1
    shift
    run "$@"
    [ "$rc" -ne 0 ] && grep -q '^failed ' "$out" || fail
}
before_writes() {
    reject "$1" apply
    [ ! -e "$state/writes" ] && [ ! -e "$parent/a/work" ] &&
        [ ! -e "$daemons/$label.bridge.plist" ] || fail
}
pass() {
    case_name="$*"
    run "$@"
    [ "$rc" -eq 0 ] || fail
}

# Both roles use the native IsHidden label on macOS 27.
pass plan
[ "$(cat "$state/git-probes")" = "$(printf "471\n472")" ] || fail
grep -q 'pending tester definition' "$out" || fail
grep -q 'pending cap shares' "$out" || fail
[ ! -e "$parent/a/work" ] && [ ! -e "$parent/cap-shares" ] && [ ! -e "$state/writes" ] || fail
printf '%s' 'IsHidden: 1' > "$state/_v3seat.IsHidden"
pass plan
for hidden in 'dsAttrTypeNative:IsHidden: 0' 'IsHidden: 0' '' 'foo: 1' \
    'IsHidden: 1\ndsAttrTypeNative:IsHidden: 1' 'dsAttrTypeNative:IsHidden: 1\n' 'IsHidden: 1\n'; do
    printf '%b\n' "$hidden" > "$state/_v3seat.IsHidden"
    before_writes "IsHidden $hidden"
    grep -q '^failed seat account and home$' "$out" || fail
done
account _v3seat 471 a
echo 501 > "$state/root"; before_writes authority; echo 0 > "$state/root"
echo wrong > "$state/host"; before_writes host; echo fixture > "$state/host"
chmod 644 "$stage/profile"; before_writes profile; chmod 600 "$stage/profile"
for edit in 's|private|credential-value@private|' 's|min_free_kib=500|min_free_kib=999|' \
    's|/tools|/../tools|' 's|build_uid=472|build_uid=471|'; do
    sed "$edit" "$state/profile" > "$stage/profile"
    before_writes "$edit"
done
cp "$state/profile" "$stage/profile"
chmod 775 "$parent"; before_writes parent; chmod 755 "$parent"
chmod 755 "$parent/b"; before_writes home-mode; chmod 700 "$parent/b"
owner "$parent/b" 470; before_writes home-owner; owner "$parent/b" 472
echo 'staff admin' > "$state/groups"; before_writes admin; echo staff > "$state/groups"
cp "$state/users" "$state/saved"
echo 'alias 471' >> "$state/users"; before_writes duplicate
grep -v _v3build "$state/saved" > "$state/users"; before_writes absent
cp "$state/saved" "$state/users"
echo 999 > "$state/_v3seat.gid"; before_writes seat-gid; echo 77 > "$state/_v3seat.gid"
for attr in NFSHomeDirectory IsHidden UserShell UniqueID PrimaryGroupID gid; do
    echo wrong > "$state/_v3build.$attr"
    before_writes "$attr"
    account _v3build 472 b
done
mv "$parent/b" "$parent/moved"; before_writes missing-home
ln -s "$parent/moved" "$parent/b"; before_writes home-link
rm "$parent/b"; mv "$parent/moved" "$parent/b"
ln -s "$old" "$parent/b/cache"; before_writes role-link; rm "$parent/b/cache"
chmod 600 "$parent/b/toolchain/bin/cargo"; before_writes tool; chmod 755 "$parent/b/toolchain/bin/cargo"
owner "$parent/b/toolchain/bin/cargo" 471; before_writes tool-owner; owner "$parent/b/toolchain/bin/cargo" 472
owner "$parent/b/toolchain" 0; before_writes toolchain-owner; owner "$parent/b/toolchain" 472
chmod 777 "$library/package"; before_writes writable-git; chmod 775 "$library/package"
chmod 600 "$library/package/git"; before_writes non-executable-git; chmod 755 "$library/package/git"
for uid in 471 472; do
    touch "$state/git-error.$uid"
    before_writes "git-version-$uid"
    rm "$state/git-error.$uid"
done
cp "$state/git-probes" "$state/probes-before"
for uid in 471 472; do
    touch "$state/stat-error.$uid"
    before_writes "git-stat-$uid"
    rm "$state/stat-error.$uid"
done
owner "$library/package/git" invalid; before_writes git-nonnumeric; owner "$library/package/git" 501
chmod 700 "$library"; before_writes inaccessible-ancestor; chmod 755 "$library"
cmp "$state/git-probes" "$state/probes-before" || fail
rm "$stage/tools/git"
ln "$library/package/git" "$stage/tools/git"
pass plan
rm "$stage/tools/git"
mkdir -m 755 "$library/versions"
ln -s ../package "$library/versions/current"
ln -s "$library/versions/current/git" "$stage/tools/git"
chmod 777 "$library/versions"; before_writes writable-hop; chmod 555 "$library/versions"
for uid in 471 472; do
    owner "$library/versions" "$uid"
    before_writes "git-hop-owner-$uid"
done
owner "$library/versions" 501
pass plan
ln -s "$old/data" "$parent/launch-deploy"; before_writes executable; rm "$parent/launch-deploy"
ln -s "$old" "$parent/cap-shares"; before_writes shares-link; rm "$parent/cap-shares"
touch "$parent/cap-shares"; before_writes shares-file; rm "$parent/cap-shares"
mkdir -m 1770 "$parent/cap-shares"
group_of "$parent/cap-shares" 77
owner "$parent/cap-shares" 471; before_writes shares-owner; owner "$parent/cap-shares" 0
group_of "$parent/cap-shares" 20; before_writes shares-group; group_of "$parent/cap-shares" 77
chmod 770 "$parent/cap-shares"; before_writes shares-mode
rmdir "$parent/cap-shares"
rm -f "$state/owners$parent/cap-shares.uid" "$state/groups-of$parent/cap-shares.gid"
echo other > "$daemons/$label.deploy.plist"; before_writes occupied; rm "$daemons/$label.deploy.plist"
touch "$state/unreadable"; before_writes inspection; rm "$state/unreadable"
touch "$state/override-error"; before_writes overrides; rm "$state/override-error"
touch "$state/loaded.$label.deploy"; before_writes collision; rm "$state/loaded.$label.deploy"

mkdir "$parent/a/queue-bridge"
before_writes queue-owner
owner "$parent/a/queue-bridge" 471
touch "$parent/a/queue-bridge/ready"
before_writes stale-trigger
rm "$parent/a/queue-bridge/ready"

touch "$state/disabled.$label.bridge" "$state/refuse.$label.builder"
reject refused apply
[ ! -e "$state/disabled.$label.bridge" ] || fail
[ ! -e "$state/loaded.$label.builder" ] && [ -z "$(ls -A "$parent/b/queue-builder")" ] || fail
rm "$state/refuse.$label.builder"
touch "$state/interrupt.$label.tester"
reject interrupted apply
[ -f "$daemons/$label.builder.plist" ] && [ ! -e "$daemons/$label.deploy.plist" ] || fail
rm "$state/interrupt.$label.tester"
touch "$state/lost-reply"
pass apply
grep -q 'changed cap shares' "$out" || fail
grep -q 'changed tester registered' "$out" || fail
grep -q 'pending tester activation' "$out" || fail
grep -q 'pending bridge activation' "$out" || fail
grep -q 'pending automatic rolls' "$out" || fail
[ -d "$parent/cap-shares" ] && [ ! -L "$parent/cap-shares" ] &&
    [ "$(stat -f %Lp "$parent/cap-shares")" = 1770 ] &&
    [ "$(cat "$state/owners$parent/cap-shares.uid")" = 0 ] &&
    [ "$(cat "$state/groups-of$parent/cap-shares.gid")" = 77 ] || fail
[ -d "$parent/a/logins" ] && [ -d "$parent/b/credentials" ] || fail
pass apply
if grep -q '^changed' "$out"; then fail; fi
grep -q '^unchanged cap shares$' "$out" || fail
pass verify
rmdir "$parent/cap-shares"
reject missing-shares verify
grep -q '^failed cap shares directory$' "$out" || fail
pass apply
pass verify
[ "$(grep -c '^bootstrap ' "$state/writes")" -eq 5 ] || fail
[ -z "$(ls -A "$parent/b/queue-builder")" ] && [ -z "$(ls -A "$parent/b/queue-tester")" ] || fail
cp "$state/loaded.$label.builder" "$state/ours"
echo other > "$state/loaded.$label.builder"
reject foreign verify
mv "$state/ours" "$state/loaded.$label.builder"

# Lose registration after the first inspection, before verify reports it.
cp "$state/loaded.$label.builder" "$state/ours"
touch "$state/unload.$label.builder"
reject lost-registration verify
grep -q '^failed builder registration' "$out" || fail
mv "$state/ours" "$state/loaded.$label.builder"

# A disabled override survives loading. Repair just that override on apply.
touch "$state/disabled.$label.builder" "$state/disabled.$label.builder-other"
cp "$state/loaded.$label.builder" "$state/ours"
reject disabled verify
pass plan
grep -q '^pending builder enable' "$out" || fail
[ -f "$state/disabled.$label.builder" ] || fail
pass apply
grep -q '^changed builder enabled' "$out" || fail
[ ! -e "$state/disabled.$label.builder" ] && [ -f "$state/disabled.$label.builder-other" ] || fail
cmp "$state/ours" "$state/loaded.$label.builder" || fail
pass verify
[ "$(grep -c '^bootstrap ' "$state/writes")" -eq 5 ] || fail

# A removed request cannot hide a live process. Refuse the mismatch
# without unloading it, even if launchd still reports only its PID.
cp "$state/writes" "$state/before"
for job in builder tester; do
    record=$state/loaded.$label.$job
    queue=$parent/b/queue-$job
    cp "$record" "$state/dormant"
    if [ "$job" = builder ]; then
        sed 's/state = not running/state = running/' "$state/dormant" > "$record"
    fi
    echo 'pid = 123' >> "$record"
    cp "$record" "$state/live"
    touch "$queue/ready"
    pass verify
    rm "$queue/ready"
    reject "$job-running" apply
    grep -q "^failed $job active without a valid request" "$out" || fail
    reject "$job-running" verify
    cmp "$record" "$state/live" || fail
    cmp "$state/writes" "$state/before" || fail
    mv "$state/dormant" "$record"
done
rm "$state/loaded.$label.builder" "$state/loaded.$label.tester"
pass apply
pass verify
for job in builder tester; do
    grep -q "^pending $job activation" "$out" || fail
    grep -q '^state = not running$' "$state/loaded.$label.$job" || fail
done

# Distinct role primary groups get a root-owned sticky 1777 shares directory.
rmdir "$parent/cap-shares"
rm -f "$state/owners$parent/cap-shares.uid" "$state/groups-of$parent/cap-shares.gid"
sed 's|build_gid=77|build_gid=88|' "$state/profile" > "$stage/profile"
echo 'PrimaryGroupID: 88' > "$state/_v3build.PrimaryGroupID"
echo 88 > "$state/_v3build.gid"
pass apply
[ -d "$parent/cap-shares" ] && [ "$(stat -f %Lp "$parent/cap-shares")" = 1777 ] &&
    [ "$(cat "$state/groups-of$parent/cap-shares.gid")" = 0 ] || fail
pass verify
rmdir "$parent/cap-shares"
rm -f "$state/owners$parent/cap-shares.uid" "$state/groups-of$parent/cap-shares.gid"
cp "$state/profile" "$stage/profile"
account _v3build 472 b

# Exercise the README owner transaction in a fresh mock Library. Replace only
# the outer sudo and temporary directory. The same script must then verify.
case_name=owner
sed -n '/^sudo -n \/usr\/bin\/env /,/^.*profile_sha.*dev\/null$/p' README.md |
    sed -e 's/^sudo -n //' -e "s|^    library=/Library$|    library=$library|" > "$fixture/owner"
grep -Fx "    library=$library" "$fixture/owner" >/dev/null || fail
rm "$parent"/launch-* "$daemons"/"$label".*.plist "$state"/loaded."$label".* "$state/writes"
script_sha=$(shasum -a 256 "$runner" | cut -d ' ' -f 1)
profile_sha=$(shasum -a 256 "$stage/profile" | cut -d ' ' -f 1)
export script_sha profile_sha
if (cd "$stage" && script_sha=wrong /bin/sh "$fixture/owner" <&- >"$out" 2>&1); then fail; fi
sed '/^    cd "\$d"$/a\
    kill -HUP $$
' "$fixture/owner" > "$fixture/disconnect"
rc=0
(cd "$stage" && /bin/sh "$fixture/disconnect" <&- >"$out" 2>&1) || rc=$?
[ "$rc" = 130 ] || fail
if ls -A "$library" | grep -q '^\.v3-install\.'; then fail; fi
[ ! -e "$state/writes" ] || fail
(cd "$stage" && /bin/sh "$fixture/owner" <&- >"$out" 2>&1) || fail
[ "$(grep -c '^unchanged .* registered$' "$out")" -eq 4 ] || fail
echo 501 > "$state/root"
reject no-root apply
sudo=$fixture/commands/sudo
printf '%s\n' '#!/bin/sh' 'id -u >> "$HOME/ran.${0##*/}"' > "$fixture/reviewed"
for job in bridge builder tester deploy; do
    case_name=$job
    plist=$daemons/$label.$job.plist
    case "$job" in
        bridge|deploy) role=_v3seat uid=471 home=$parent/a verb=start ;;
        builder|tester) role=_v3build uid=472 home=$parent/b verb=start-multi-host ;;
    esac
    [ "$(stat -f %Lp "$plist")" = 600 ] || fail
    [ "$(plutil -extract UserName raw -o - "$plist")" = "$role" ] || fail
    if plutil -extract RunAtLoad raw -o - "$plist" >/dev/null 2>&1; then fail; fi
    if plutil -extract KeepAlive xml1 -o - "$plist" >/dev/null 2>&1; then fail; fi
    queue=$(plutil -extract QueueDirectories.0 raw -o - "$plist")
    launcher=$(plutil -extract ProgramArguments.0 raw -o - "$plist")
    action=$(plutil -extract ProgramArguments.1 raw -o - "$plist")
    [ "$queue" = "$home/queue-$job" ] && [ -z "$(ls -A "$queue")" ] || fail
    [ "$launcher" = "$parent/launch-$job" ] && [ "$action" = run ] || fail
    [ "$(stat -f %Lp "$launcher")" = 755 ] || fail
    as_role() { "$sudo" -n -H -u "$role" "$@" <&- >"$out" 2>&1; }
    if as_role "$launcher" "$verb"; then fail; fi
    as_role /usr/bin/install -m 700 "$fixture/reviewed" "$home/bin/$job" || fail
    owner "$home/bin/$job" 0
    if as_role "$launcher" "$verb"; then fail; fi
    owner "$home/bin/$job" "$uid"
    if as_role "$launcher" run; then fail; fi
    if [ "$verb" != start ] && as_role "$launcher" start; then fail; fi
    # Simulate launchd reloading a queue-only job with its program staged.
    reload_job() {
        [ ! -e "$state/disabled.$label.$job" ] || fail
        if [ -n "$(ls -A "$queue")" ]; then as_role "$launcher" "$action" || fail; fi
    }
    reload_job
    [ ! -e "$queue/ready" ] && [ ! -e "$home/ran.$job" ] || fail
    as_role "$launcher" "$verb" || fail
    grep -q "changed $job requested" "$out" || fail
    # Deliver QueueDirectories as the registered UserName, with no root.
    [ -f "$queue/ready" ] || fail
    if ROLE=0 "$launcher" "$action" <&-; then fail; fi
    if ROLE=473 "$launcher" "$action" <&-; then fail; fi
    reload_job
    as_role "$launcher" "$verb" || fail
    grep -q "^unchanged $job requested" "$out" || fail
    [ "$(cat "$home/ran.$job")" = "$uid" ] || fail
done
[ ! -e "$state/forbidden" ] || fail
for file in "$old/data" "$daemons/retired.builder.plist" "$state/loaded.retired.builder"; do
    [ "$(cat "$file")" = preserve ] || fail
done
[ "$(ls -A "$old")" = data ] || fail
echo 'PASS syntax, preflight refusals, retry, owner transaction, four role-only launches and isolation (macOS doubles)'
