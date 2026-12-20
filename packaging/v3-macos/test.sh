#!/bin/sh
set -eu
umask 077
cd "$(dirname "$0")"
/bin/sh -n bootstrap.sh
/bin/sh -n doubles.sh
fixture=$(mktemp -d "${TMPDIR:?}/bootstrap.XXXXXXXX")
trap 'rm -rf "$fixture"' EXIT
fixture=$(cd "$fixture" && pwd -P)
library=$fixture/Library
daemons=$library/LaunchDaemons
parent=$library/fixture-v3
stage=$parent/bootstrap
runner=$stage/bootstrap.sh
state=$fixture/state
mkdir -p "$daemons" "$stage/bin" "$stage/tools" "$parent/a" "$parent/b/toolchain/bin" "$state" "$fixture/commands"
chmod 755 "$library" "$daemons" "$parent" "$stage" "$stage/bin" "$stage/tools"
for cmd in scutil id dscl sysadminctl dseditgroup stat df sudo launchctl; do
    install -m 755 doubles.sh "$fixture/commands/$cmd"
done
# Redirect the reviewed script like client/macos.rs tests. No root/test switch
# in the actual installer. Include the whole mock Library in ancestor checks.
sed -e "s|^library=/Library$|library=$library|" \
    -e "s|^export PATH=|export PATH=$fixture/commands:|" \
    -e "s|while \[ -n \"\$dir\" \]|while [ \"\$dir\" != \"$fixture\" ]|" \
    bootstrap.sh > "$runner"
chmod 755 "$runner"
grep -Fx "library=$library" "$runner" >/dev/null
grep -F "PATH=$fixture/commands:" "$runner" >/dev/null

printf '%s\n' host=fixture seat=_v3seat seat_uid=471 seat_home="$parent/a" \
    build=_v3build build_uid=472 build_home="$parent/b" git_dir="$stage/tools" \
    min_free_kib=500 endpoint=nats://private.invalid:1234 multi_host=none > "$stage/profile"
cp "$stage/profile" "$state/profile"
echo 0 > "$state/root"
echo 472 > "$state/build-owner"
echo fixture > "$state/host"
echo staff > "$state/groups"
printf '%s\n' '_v3seat 471' '_v3build 472' '_old 470' > "$state/users"
account() {
    echo "UniqueID: $2" > "$state/$1.UniqueID"
    echo "IsHidden: 1" > "$state/$1.IsHidden"
    echo "UserShell: /usr/bin/false" > "$state/$1.UserShell"
    echo "NFSHomeDirectory: $parent/$3" > "$state/$1.NFSHomeDirectory"
}
account _v3seat 471 a
account _v3build 472 b
for file in "$stage/tools/git" "$parent/b/toolchain/bin/cargo" "$parent/b/toolchain/bin/rustc"; do
    echo 'exit 99' > "$file"
    chmod 755 "$file"
done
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

pass plan
grep -q 'pending tester definition' "$out" || fail
[ ! -e "$parent/a/work" ] && [ ! -e "$state/writes" ] || fail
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
echo 470 > "$state/build-owner"; before_writes home-owner; echo 472 > "$state/build-owner"
echo 'staff admin' > "$state/groups"; before_writes admin; echo staff > "$state/groups"
cp "$state/users" "$state/saved"
echo 'alias 471' >> "$state/users"; before_writes duplicate
grep -v _v3build "$state/saved" > "$state/users"; before_writes absent
cp "$state/saved" "$state/users"
for attr in NFSHomeDirectory IsHidden UserShell UniqueID; do
    echo wrong > "$state/_v3build.$attr"
    before_writes "$attr"
    account _v3build 472 b
done
mv "$parent/b" "$parent/moved"; before_writes missing-home
ln -s "$parent/moved" "$parent/b"; before_writes home-link
rm "$parent/b"; mv "$parent/moved" "$parent/b"
ln -s "$old" "$parent/b/cache"; before_writes role-link; rm "$parent/b/cache"
chmod 600 "$parent/b/toolchain/bin/cargo"; before_writes tool; chmod 755 "$parent/b/toolchain/bin/cargo"
ln -s "$old/data" "$stage/bin/deploy"; before_writes executable; rm "$stage/bin/deploy"
echo other > "$daemons/$label.deploy.plist"; before_writes occupied; rm "$daemons/$label.deploy.plist"
touch "$state/unreadable"; before_writes inspection; rm "$state/unreadable"
touch "$state/loaded.$label.deploy"; before_writes collision; rm "$state/loaded.$label.deploy"

touch "$state/interrupt.$label.tester"
reject interrupted apply
[ -f "$daemons/$label.builder.plist" ] && [ ! -e "$daemons/$label.tester.plist" ] || fail
rm "$state/interrupt.$label.tester"
pass apply
grep -q 'changed tester definition' "$out" || fail
grep -q 'pending tester multi-host support' "$out" || fail
grep -q 'pending bridge program' "$out" || fail
grep -q 'pending automatic rolls' "$out" || fail
[ -d "$parent/a/logins" ] && [ -d "$parent/b/credentials" ] || fail
pass apply
if grep -q '^changed' "$out"; then fail; fi
pass verify
reject missing start bridge
[ "$(wc -l < "$state/writes")" -eq 5 ] || fail
for job in bridge builder tester deploy; do
    plist=$daemons/$label.$job.plist
    case "$job" in bridge|deploy) role=_v3seat ;; *) role=_v3build ;; esac
    [ "$(plutil -extract UserName raw -o - "$plist")" = "$role" ] || fail
    [ "$(plutil -extract Disabled raw -o - "$plist")" = true ] || fail
    [ "$(stat -f %Lp "$plist")" = 600 ] || fail
    install -m 755 doubles.sh "$stage/bin/$job"
done
pass apply
reject singleton start builder
reject singleton start tester
sed 's/multi_host=none/multi_host=builder/' "$state/profile" > "$stage/profile"
reject singleton start tester
[ "$(wc -l < "$state/writes")" -eq 5 ] || fail
sed 's/multi_host=none/multi_host=both/' "$state/profile" > "$stage/profile"
touch "$state/refuse"
reject refused start bridge
rm "$state/refuse"
touch "$state/lost-reply"
for job in bridge builder tester deploy; do
    pass start "$job"
    grep -q "changed $job loaded" "$out" || fail
    pass start "$job"
    grep -q "unchanged $job loaded" "$out" || fail
done
pass verify
[ "$(grep -c '^bootstrap ' "$state/writes")" -eq 5 ] || fail
echo other > "$state/loaded.$label.builder"
reject foreign verify
for file in "$old/data" "$daemons/retired.builder.plist" "$state/loaded.retired.builder"; do
    [ "$(cat "$file")" = preserve ] || fail
done
[ "$(ls -A "$old")" = data ] || fail
echo 'PASS syntax, preflight refusals, offline apply, retry, four launches and isolation (macOS doubles)'
