#!/bin/sh
# Run from the checkout on macOS arm64 under a cap. No live accounts or jobs.
set -eu
umask 077
: "${TMPDIR:?}" "${CARGO_TARGET_DIR:?}" "${CARGO_HOME:?}"
[ "$(uname -sm)" = "Darwin arm64" ]
root=$(pwd -P)
b=$(mktemp -d "$TMPDIR/macbridge.XXXXXX")
b=$(cd -P "$b" && pwd)
trap 'rm -rf "$b"' EXIT
export GIT_CONFIG_GLOBAL=/dev/null RUST_TEST_THREADS=4 CARGO_PROFILE_DEV_DEBUG=0
export HGL_AI_BUILD_COMMIT=$(git rev-parse HEAD)
builder=$b/build seat=$b/seat hub=$b/hub
set_=$builder/set
kit=$seat/golive
mkdir -p "$builder/queue-builder" "$set_/bin" "$seat/bin" "$seat/credentials" "$seat/logins" \
    "$seat/queue-bridge" "$seat/work/src" "$b/tools" "$hub/golive"
for home in "$builder" "$seat" "$hub"; do
    mkdir -p "$home/golive"
    cp golive/macbridge.sh golive/account.sh "$home/golive/"
done
ln -s "$root" "$set_/src"
ln -s "$(rustc --print sysroot)" "$builder/toolchain"
echo "$HGL_AI_BUILD_COMMIT" >"$set_/COMMIT"
for unit in cap tree checks install bridge cli roles builder tester forge seat-agy seat-codex seat-claude; do
    echo "$unit $HGL_AI_BUILD_COMMIT" >>"$set_/VERSIONS"
done

# Shared inputs of mac.sh. Save cap before building cli (both are called hgl-ai).
# Take the tester from this set and build the builder and forge clients.
for unit in cap tree checks install tester; do
    cargo build --locked -j "${JOBS:-4}" --manifest-path "units/$unit/Cargo.toml" --bins \
        --config 'profile.dev.package.sha2.opt-level=3'
    case $unit in cap) exe=hgl-ai ;; tree) exe=tree ;; *) exe=hgl-ai-$unit ;; esac
    cp "$CARGO_TARGET_DIR/debug/$exe" "$set_/bin/$unit"
done
(cd "$set_" && shasum -a 256 COMMIT VERSIONS bin/* >SHA256SUMS)
# A private disposable credential, never displayed or sent to a server.
cat >"$b/key.rs" <<'RS'
fn main() {
    let key = hgl_ai_kit::hub::cred::Credential::generate("bridge.host-1").unwrap();
    std::fs::write(std::env::args().nth(1).unwrap(), key.render()).unwrap();
}
RS
deps=$CARGO_TARGET_DIR/debug
lib=$(find "$deps" -name 'libhgl_ai_kit-*.rlib' | head -1)
set -- -L "dependency=$deps/deps"
for dir in "$deps"/build/*/*/out; do set -- "$@" -L "dependency=$dir"; done
rustc --edition=2024 "$@" --extern "hgl_ai_kit=$lib" "$b/key.rs" -o "$b/key"
"$b/key" "$b/key.cred"

# Play launchd, its process table and Git transport.
cat >"$b/launch-bridge" <<EOF
#!/bin/sh
service_path=$b/tools:/usr/bin:/bin:/usr/sbin:/sbin
[ "\$1" = start ] && touch "\$HOME/queue-bridge/ready"
EOF
cat >"$b/tools/git" <<'EOF'
#!/bin/sh
case $1 in ls-remote) exit 0 ;; config) exec /usr/bin/git "$@" ;; *) exit 1 ;; esac
EOF
cat >"$b/tools/launchctl" <<'EOF'
#!/bin/sh
case "$2" in
    system/org.hgl-ai.v3.bridge-a|system/org.hgl-ai.v3.bridge-b)
        slot=${2##*-}
        [ -f "$HOME/slot-$slot" ] || exit 113
        echo "$2 = {"
        echo "    program = ${HOME%/*}/units/bridge/bin/bridge"
        echo "    username = $(id -un)"
        echo "    state = running"
        echo "    pid = $(cat "$HOME/slot-$slot")"
        echo "}"
        exit 0 ;;
    system/org.hgl-ai.v3.bridge) [ ! -d "${HOME%/*}/units/bridge" ] || exit 113 ;;
    *) exit 1 ;;
esac
if [ -e "$HOME/spawn-scheduled" ]; then echo 'state = spawn scheduled'
elif [ -e "$HOME/queue-bridge/ready" ]; then echo 'state = running'
else echo 'state = not running'; fi
EOF
cat >"$b/tools/ps" <<'EOF'
#!/bin/sh
[ ! -e "$HOME/queue-bridge/ready" ] || echo "123 $(id -u) $HOME/services/bin/bridge"
[ ! -e "$HOME/turn" ] || echo "124 $(id -u) $HOME/bin/seat-codex run --account example"
EOF
chmod 700 "$b/launch-bridge" "$b/tools/"*
cat >"$kit/mac.values" <<EOF
HOST=host-1
ENDPOINT=nats://127.0.0.1:1
CLONE_URL=https://forge.invalid/o/{repo}.git
PARENT=$b
export TMPDIR='$b'
sleep() { :; }
EOF
cp "$kit/mac.values" "$builder/golive/"
# Cache real Cargo builds between bench runs, outside the disposable set.
cat >>"$builder/golive/mac.values" <<EOF
export CARGO_PROFILE_RELEASE_OPT_LEVEL=0 CARGO_PROFILE_RELEASE_STRIP=none
cargo() { CARGO_HOME='$CARGO_HOME' CARGO_TARGET_DIR='$CARGO_TARGET_DIR/bench' command cargo "\$@"; }
EOF
build() { HOME=$builder sh "$builder/golive/macbridge.sh" "$@"; }
mac() { HOME=$seat sh "$kit/macbridge.sh" "$@"; }
account() { HOME=$seat sh "$kit/account.sh" "$@"; }
# RUNTIME LOGIN: what account.sh says of the registration.
registered() { account "$1" "$2" check >"$b/said" && grep -qx "$2 registered" "$b/said"; }
unregistered() { account "$1" "$2" check >"$b/said" && grep -qx "$2 unregistered" "$b/said"; }
refuses() { if "$@" >"$b/refused" 2>&1; then echo "unexpected success $1 $2" >&2; exit 1; fi; }
build build "$set_" >"$b/built"
cat "$b/built"
grep -qx 'took tester of the set' "$b/built"
grep -qx "built builder at $HGL_AI_BUILD_COMMIT" "$b/built"
grep -qx "built forge at $HGL_AI_BUILD_COMMIT" "$b/built"
cmp "$set_/bin/tester" "$set_/seat/bin/tester"
build pack "$set_" >"$b/set.tar"
mac put set first <"$b/set.tar"
first=$kit/sets/first
# Seat commands without a Mac pair configured: macbridge check/add refuse,
# while an unrelated login still works and env vars cross the Darwin restart.
refuses mac check "$first"
grep -qx 'STOP: set MAC_AGY_LOGIN' "$b/refused"
refuses mac add "$first" agy
grep -qx 'STOP: set MAC_AGY_LOGIN' "$b/refused"
account claude claude-other check "$first" >"$b/said"
grep -qx 'claude-other unregistered' "$b/said"
mac put cred <"$b/key.cred"
printf '[http "https://forge.invalid/"]\nextraHeader = X-Bench: fixture\n' | mac put forge
mac put agy <units/seat-agy/tests/stand-in/agy
( MAC_AGY_LOGIN=agy-host-1 mac add "$first" agy ) >"$b/add-agy"
grep -q 'install login agy-host-1 --runtime agy .* --pasted$' "$b/add-agy"
cat >>"$kit/mac.values" <<'EOF'
MAC_AGY_LOGIN=agy-host-1
MAC_CODEX_LOGIN=codex-host-1
EOF
( MAC_AGY_LOGIN=agy-override mac check "$first" ) >"$b/said"
grep -qx 'agy-override unregistered' "$b/said"
cp "$first/manifests/seat-codex/unit.toml" "$b/manifest"
echo changed >>"$first/manifests/seat-codex/unit.toml"
refuses mac check "$first"
cp "$b/manifest" "$first/manifests/seat-codex/unit.toml"
cp "$first/SHA256SUMS" "$b/seat-sums"
for unit in builder tester forge; do
    mv "$first/bin/$unit" "$b/client"
    awk -v p="bin/$unit" '$2!=p' "$b/seat-sums" >"$first/SHA256SUMS"
    refuses mac check "$first"
    grep -qxF "STOP: missing $unit" "$b/refused"
    mv "$b/client" "$first/bin/$unit"
done
cp "$b/seat-sums" "$first/SHA256SUMS"
# The clients alone, with no service or credential of theirs.
clients() {
    for group in build test; do
        front() { env -i HOME="$seat" PATH=/usr/bin:/bin "$seat/.local/bin/v3/bin/hgl-ai" "$group" "$@"; }
        front help >"$b/help"
        grep -q 'log ID' "$b/help"
        refuses front list
        grep -q 'Only status and log' "$b/refused"
    done
    group=issues
    refuses front find fixture
    grep -q "in a seat's turn only" "$b/refused"
    refuses front show demo#12
    grep -q "in a seat's turn only" "$b/refused"
    for unit in builder tester forge; do
        [ ! -e "$seat/services/$unit.toml" ]
        [ ! -e "$seat/services/bin/$unit" ]
        [ ! -e "$seat/bin/$unit" ]
        grep -qxF "[program.\"$unit\"]" "$kit/table.toml"
        if grep -qF "[program.$unit.settings]" "$kit/table.toml"; then exit 1; fi
    done
    [ "$(ls "$seat/credentials")" = bridge.host-1.cred ]
}
clients
echo "PASS build, test and issues clients on the seat, each missing client refused by name"
# A disposable turn relay. Run the installed front end and check the two
# requests as well as the answers it prints. No forge or hub key is needed.
cat >"$b/relay.rs" <<'RS'
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::process::Command;

fn main() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let relay = std::thread::spawn(move || {
        for value in [
            r#"{"issues":[{"repo":"demo","issue":12,"state":"open","title":"fixture"}]}"#,
            r#"{"issue":{"repo":"demo","issue":12,"state":"open","title":"fixture","texts":[{"text":"issue body"}]}}"#,
        ] {
            let (mut stream, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(&stream).read_line(&mut line).unwrap();
            print!("{line}");
            writeln!(stream, r#"{{"ok":{{"id":"bench","state":"done","value":{value}}}}}"#).unwrap();
        }
    });
    for args in [["find", "fixture"], ["show", "demo#12"]] {
        let status = Command::new(std::env::args_os().nth(1).unwrap())
            .env("HGL_AI_RELAY", &address)
            .env("HGL_AI_NOTE_TOKEN", "bench")
            .arg("issues").args(args).stdout(std::io::stderr()).status().unwrap();
        assert!(status.success());
    }
    relay.join().unwrap();
}
RS
rustc --edition=2024 "$b/relay.rs" -o "$b/relay"
env -i HOME="$seat" PATH=/usr/bin:/bin "$b/relay" "$seat/.local/bin/v3/bin/hgl-ai" >"$b/requests" 2>"$b/answers"
jq -es 'length == 2 and all(.[]; .token=="bench" and .send.kind=="req.forge.find")
    and .[0].send.body.words=="fixture" and .[1].send.body.issue=={repo:"demo",number:12}' "$b/requests" >/dev/null
[ "$(grep -c 'demo#12  open  fixture' "$b/answers")" = 2 ]
grep -qx '    issue body' "$b/answers"
echo "PASS issues find and show through the turn relay"
sign() {
    env -i HOME="$seat" TMPDIR="$b" PATH="$seat/.local/bin:/usr/bin:/bin" \
        "$first/bin/install" install login "$1" --runtime "$2" --user "$(id -un)" ${3:+"$3"} 2>"$b/login.log"
}
printf '%s\n' pasted-code-0f3a | sign agy-host-1 agy --pasted
cp -R "$seat/.gemini" "$b/agy-before"
cp "$seat/.local/bin/agy" "$b/agy-cli"
# The binding is the local receipt sink. The double has no hub access.
cat >"$b/work" <<'EOF'
case "$prompt" in
    review)
        grep -qx original input || exit 2
        echo '{"role":"review","verdict":"clean","evidence":"checked input"}' >"$CODEX_HOME/receipt" ;;
    second)
        echo changed >output
        grep -qx changed output || exit 2
        echo '{"role":"impl","verdict":"done","evidence":"checked output"}' >"$CODEX_HOME/receipt" ;;
    *) exit 2 ;;
esac
EOF
sed "/^prompt=/r $b/work" units/seat-codex/tests/stand-in/codex >"$b/codex"
refuses mac put codex <units/seat-agy/tests/stand-in/agy
account codex codex-host-1 put <"$b/codex"
mac check "$first"
# Root's handover removes the bootstrap job and its request.
pair=$b/units/bridge/bin
mkdir -p "$pair"
cp "$seat/services/bin/bridge" "$pair/bridge"
rm "$seat/queue-bridge/ready"
refuses mac stop
grep -q '^STOP: no running bridge slot' "$b/refused"
echo 201 >"$seat/slot-a"
mac check >"$b/check"
grep -q '^launch job bridge-a running, process 201,' "$b/check"
refuses mac stop
grep -q '^STOP: bridge-a running. Deploy rolls' "$b/refused"
echo 202 >"$seat/slot-b"
mac check >"$b/check"
grep -q '^launch job bridge-a bridge-b running, process 201 202,' "$b/check"
rm "$seat/slot-a"
mac check >"$b/check"
grep -q '^launch job bridge-b running, process 202,' "$b/check"
refuses mac stop
grep -q '^STOP: bridge-b running. Deploy rolls' "$b/refused"
cp "$kit/table.toml" "$b/table"
cp "$seat/host.toml" "$b/host"
cp "$kit/set" "$b/staged"
cp "$first/bin/bridge" "$b/bridge"
cp "$first/bin/tester" "$first/bin/bridge"
(cd "$first" && find COMMIT VERSIONS bin manifests -type f | LC_ALL=C sort | xargs shasum -a 256 >SHA256SUMS)
refuses account codex codex-host-1 add "$first"
grep -q '^STOP: bridge-b running. Deploy rolls the bridge program' "$b/refused"
cmp "$kit/table.toml" "$b/table"
cmp "$seat/host.toml" "$b/host"
cmp "$kit/set" "$b/staged"
[ ! -e "$seat/.local/bin/codex" ]
[ ! -e "$kit/placed-codex" ]
[ ! -e "$seat/queue-bridge/ready" ]
mv "$b/bridge" "$first/bin/bridge"
cp "$b/seat-sums" "$first/SHA256SUMS"
account codex codex-host-1 add "$first" >"$b/add-codex"
grep -q "install login codex-host-1 --runtime codex --user $(id -un)$" "$b/add-codex"
grep -q 'bridge unchanged (bridge-b, 202)' "$b/add-codex"
[ ! -e "$seat/queue-bridge/ready" ]
cmp "$pair/bridge" "$first/bin/bridge"
echo "PASS both bridge slots, handover, adaptor add and refusal before a bridge change"
rm -r "$b/units"
rm "$seat/slot-b"
touch "$seat/queue-bridge/ready"
sign codex-host-1 codex
account codex codex-another add "$first" >"$b/add-another"
grep -q "install login codex-another --runtime codex --user $(id -un)$" "$b/add-another"
sign codex-another codex
jq -c . >"$seat/logins/codex-host-1/limits.json" <<'EOF'
{"rateLimits":{"primary":{"usedPercent":12,"windowDurationMins":300},
               "secondary":{"usedPercent":34,"windowDurationMins":10080}}}
EOF
env -i HOME="$seat" TMPDIR="$b" PATH="$seat/.local/bin:/usr/bin:/bin" HGL_AI_HOST_FILE="$seat/host.toml" \
    "$seat/bin/seat-codex" usage --account codex-host-1 --json >"$b/usage"
jq -e '[.buckets[] | select(.scope=="all") | .window] | sort == ["5h","week"]' "$b/usage" >/dev/null
account codex codex-host-1 reading >"$b/reading"
jq -e --arg u "$(id -un)" --slurpfile r "$b/usage" '
    . == ($r[0] | {host,login,runtime,account,user:$u})' "$b/reading" >/dev/null
echo "PASS seat-codex usage, all 5h and week, seat reading"
# Roll to a different build of the adaptor at the same commit.
cp "$seat/host.toml" "$b/host-before"
cp "$seat/.host-generation" "$b/gen-before"
cp "$seat/bin/seat-codex" "$b/codex-before"
cargo build --locked -j "${JOBS:-4}" --manifest-path units/seat-codex/Cargo.toml --bins
cp "$CARGO_TARGET_DIR/debug/seat-codex" "$set_/seat/bin/"
(cd "$set_/seat" && find COMMIT VERSIONS bin manifests -type f | LC_ALL=C sort | xargs shasum -a 256 >SHA256SUMS)
build pack "$set_" >"$b/next.tar"
mac put set next <"$b/next.tar"
echo "STEP roll seat-codex to next"
account codex codex-host-1 add "$kit/sets/next" >"$b/roll"
cmp "$seat/bin/seat-codex" "$CARGO_TARGET_DIR/debug/seat-codex"
cmp "$seat/.local/bin/v3/bin/seat-codex" "$CARGO_TARGET_DIR/debug/seat-codex"
grep -q 'already registered' "$b/roll"
! cmp -s "$b/host-before" "$seat/host.toml"
! cmp -s "$b/gen-before" "$seat/.host-generation"
cmp "$seat/host.toml" "$seat/.host-recorded"
host_file() { env -i HOME="$seat" PATH=/usr/bin:/bin "$kit/sets/next/bin/install" install host-file "$@"; }
# A way back that restores host.toml alone leaves drift; host-file shows and restores it.
echo "STEP way back with host.toml alone (expect drift and host-file --restore)"
install -m 600 "$b/host-before" "$seat/host.toml"
refuses account codex codex-host-1 add "$kit/sets/next"
grep -q 'unexplained host file drift' "$b/refused"
host_file >"$b/host-file"
grep -qx 'host file drift: use --accept REASON or --restore REASON' "$b/host-file"
host_file --restore 'restore recorded stage' >"$b/repaired"
grep -q '^restored host file ' "$b/repaired"
host_file >"$b/host-file"
grep -qx 'host file matches its generation' "$b/host-file"
echo "STEP re-stage after host-file --restore"
account codex codex-host-1 add "$kit/sets/next" >"$b/after-restore"
cmp "$seat/host.toml" "$seat/.host-recorded"
# A way back that restores the host file, its generation and every pinned copy stages again.
echo "STEP way back with host.toml, .host-generation and both seat-codex copies"
install -m 700 "$b/codex-before" "$seat/bin/seat-codex"
install -m 700 "$b/codex-before" "$seat/.local/bin/v3/bin/seat-codex"
install -m 600 "$b/host-before" "$seat/host.toml"
install -m 600 "$b/gen-before" "$seat/.host-generation"
host_file >"$b/host-file"
grep -qx 'host file matches its generation' "$b/host-file"
echo "STEP re-stage after full way back"
account codex codex-host-1 add "$kit/sets/next" >"$b/after-back"
cmp "$seat/bin/seat-codex" "$CARGO_TARGET_DIR/debug/seat-codex"
cmp "$seat/.local/bin/v3/bin/seat-codex" "$CARGO_TARGET_DIR/debug/seat-codex"
cmp "$seat/host.toml" "$seat/.host-recorded"
echo "PASS way back with host file and generation restored together, drift restore and re-stage"
clients
for name in agy-host-1 codex-host-1 codex-another; do
    [ -f "$seat/bridge/logins/$name.toml" ]
    registered "${name%%-*}" "$name"
done
diff -qr "$b/agy-before" "$seat/.gemini"
cmp "$seat/.local/bin/agy" "$b/agy-cli"
touch "$seat/turn"
refuses mac stop
[ -f "$seat/queue-bridge/ready" ]
rm "$seat/turn"
touch "$seat/spawn-scheduled"
( STOP_SECONDS=0 mac stop ) >"$b/stopped"
[ ! -e "$seat/queue-bridge/ready" ]
grep -qx 'bridge stopped (launch job spawn scheduled)' "$b/stopped"
rm "$seat/spawn-scheduled"
mac start >"$b/started"
grep -qx 'bridge running (123)' "$b/started"
echo "PASS Mac build, pack, put, check, stage, Agy and two Codex sign-ins, roll and stop"

# cap cannot apply a second Seatbelt profile inside an existing seat. Only
# accept inherited confinement when explicitly requested and proven by cap.
turn() (
    role=$1 profile=$2 prompt=$3
    export HOME=$seat HGL_AI_HOST_FILE=$seat/host.toml
    export PATH="$seat/.local/bin/v3/bin:/usr/bin:/bin:$seat/.local/bin"
    export HGL_AI_SEAT="$role-demo#12" HGL_AI_ROLE="$profile" HGL_AI_TASK_DIR="$seat/work"
    binding=$b/$role.json cwd=$seat/work/src
    account=codex-host-1
    jq -n --arg role "$role" '{seat:{kind:"worker",role:$role,repo:"demo",issue:12},number:1}' >"$binding"
    jq --arg l "$account" '{account:$l,binding:.}' "$binding" >"$b/request"
    dir=$(seat-codex where --request "$b/request" --json | jq -er .dir)
    set -- seat-codex --host-file "$seat/host.toml" run --account "$account" --serves "$HGL_AI_SEAT" --binding "$binding" --cwd "$cwd" --model bench-gpt
    cap=$first/bin/cap
    if "$cap" cap health --profile "$profile" --json >"$b/health"; then
        set -- --writable "$dir" -- "$@"
        if [ "$role" = impl ]; then set -- --writable "$cwd" "$@"; fi
        set -- --profile "$profile" "$@"
        mode=$profile
    else
        [ "${BENCH_INHERITED:-0}" = 1 ] &&
            jq -e 'any(.checks[]; .name=="profile" and (.detail|contains("already confined")))' "$b/health" >/dev/null ||
            { echo "cannot apply $profile" >&2; exit 1; }
        set -- -- "$@"
        mode='inherited Seatbelt only'
    fi
    receipt=$b/$role.jsonl
    printf '%s\n' "$prompt" | "$cap" cap "${TURN_MEMORY:-16G}" --time "${TURN_TIME:-5m}" "$@" >"$receipt" ||
        { tail -1 "$receipt" >&2; exit 1; }
    jq -es 'map(select(.line=="result")) | length==1 and .[0].result_ok and .[0].ended.status==0
        and (.[0].session_id | length>0)' "$receipt" >/dev/null
    jq -e --arg r "$role" '.role==$r and .verdict==(if $r=="review" then "clean" else "done" end)' \
        "$dir/receipt" >/dev/null
    printf 'PASS %s (%s) ' "$role" "$mode"
    tail -1 "$receipt" | jq -ce 'select(.line=="result") | {result_ok,status:.ended.status,session_id}'
)
echo original >"$seat/work/src/input"
turn review reviewer review
[ ! -e "$seat/work/src/output" ]
turn impl implementor second
grep -qx changed "$seat/work/src/output"

# The Linux side is exercised locally with the kit's operator interface.
cat >"$hub/uname" <<'EOF'
#!/bin/sh
echo Linux
EOF
chmod 700 "$hub/uname"
cat >"$hub/golive/lib.sh" <<'EOF'
v3=$HOME
RELEASE=$HOME
HOST=linux
operator() {
    case "$1 $2" in
    'rules show') jq --argjson rev "$(cat "$HOME/rev")" '{revision:$rev,document:.}' "$HOME/doc" ;;
    'rules set')
        [ "$7" = --if-revision ] && [ "$8" = "$(cat "$HOME/rev")" ] || return 3
        jq --arg key "$3" --argjson value "$4" '($key / ".") as $p |
            if $value == null then delpaths([$p]) else setpath($p;$value) end' "$HOME/doc" >"$HOME/new" &&
            mv "$HOME/new" "$HOME/doc" || return 1
        echo "$(($8 + 1))" >"$HOME/rev"
        jq '{revision:.}' "$HOME/rev" ;;
    'usage show') cat "$HOME/usage" ;;
    'status --json') cat "$HOME/status" ;;
    'hold list') cat "$HOME/holds" ;;
    'hold set')
        [ "$3" = --covers ] && [ "$5" = --reason ] || return 1
        jq -e --argjson scope "$4" --arg w "$6" 'select($scope.kind=="host" and $scope.host) |
            . + [{id:1,covers:$scope,reason:$w}]' "$HOME/holds" >"$HOME/next" && mv "$HOME/next" "$HOME/holds"
        if [ -e "$HOME/race" ]; then mv "$HOME/race" "$HOME/doc"; fi ;;
    'hold clear')
        jq --argjson id "$3" 'map(select(.id!=$id))' "$HOME/holds" >"$HOME/next" && mv "$HOME/next" "$HOME/holds" ;;
    'state get') return 0 ;;
    *) return 1 ;;
    esac
}
sleep() { :; }
EOF
cp "$set_/COMMIT" "$hub/"
echo 1 >"$hub/rev"
echo '[]' >"$hub/holds"
echo '{"tasks":[],"seats":[]}' >"$hub/status"
cat >"$hub/usage" <<'EOF'
[{"login":"agy-host-1","user":"worker","host":"host-1","runtime":"agy","account":"111111111111",
  "buckets":[{"scope":"gemini","window":"week"},{"scope":"gemini","window":"5h"}]},
 {"login":"codex-host-1","user":"worker","host":"host-1","runtime":"codex","account":"222222222222",
  "buckets":[{"scope":"all","window":"week"}]}]
EOF
cat >"$hub/doc" <<'EOF'
{"models":{"a":{"family":"gemini"},"b":{"family":"gpt"},"c":{"family":"gpt"}},
 "accounts":{"agy-peer":{"runtime":"agy"},"codex-peer":{"runtime":"codex","host":"linux","user":"sibling"}},
 "usage_dispatch":{"guards":{}},"review":{"keep":true},
 "mix":[{"role":"review","class":"complex","models":[{"model":"a","accounts":["agy-peer"]},
    {"model":"b","effort":"high","accounts":["codex-peer"]}]},
    {"role":"impl","class":"standard","models":[{"model":"c","accounts":["codex-peer"]}]}]}
EOF
linux() { HOME=$hub WAIT_SECONDS=0 PATH="$hub:/usr/bin:/bin" sh "$hub/golive/macbridge.sh" "$@"; }
remote() { HOME=$hub ACCOUNT_HOST=host-1 WAIT_SECONDS=0 PATH="$hub:/usr/bin:/bin" sh "$hub/golive/account.sh" "$@"; }
# Required settings before configuring a Mac pair: macbridge refuses missing
# host, logins or prints, while an unrelated account command still succeeds.
refuses linux check
grep -qx 'STOP: set MAC_HOST' "$b/refused"
( MAC_HOST=host-1 refuses linux check )
grep -qx 'STOP: set MAC_AGY_LOGIN' "$b/refused"
( MAC_HOST=host-1 MAC_AGY_LOGIN=same MAC_CODEX_LOGIN=same refuses linux check )
grep -qx 'STOP: choose distinct logins' "$b/refused"
( MAC_HOST=host-1 MAC_AGY_LOGIN=agy-host-1 refuses linux rules agy )
grep -qx 'STOP: set MAC_AGY_PRINT' "$b/refused"
( MAC_HOST=host-1 MAC_CODEX_LOGIN=codex-host-1 refuses linux rules codex )
grep -qx 'STOP: set MAC_CODEX_PRINT' "$b/refused"
( HOME=$hub WAIT_SECONDS=0 PATH="$hub:/usr/bin:/bin" sh "$hub/golive/account.sh" claude claude-other check ) >/dev/null
cp "$hub/golive/lib.sh" "$b/lib-base.sh"
cat >>"$hub/golive/lib.sh" <<'EOF'
MAC_HOST=host-1
MAC_AGY_LOGIN=agy-host-1
MAC_CODEX_LOGIN=codex-host-1
AGY_LOGIN=agy-peer
CODEX_LOGIN=codex-peer
MAC_AGY_PRINT=111111111111
MAC_CODEX_PRINT=222222222222
EOF
jq -S . "$hub/doc" >"$b/before"
echo '{"tasks":[],"seats":[{"host":"host-1","seat":"controller","turn":true}]}' >"$hub/status"
linux check >"$b/check"
grep -qx 'turns on host-1 controller' "$b/check"
echo '{"tasks":[],"seats":[]}' >"$hub/status"
echo '[{"id":2,"host":"host-1","reason":"AI workers on the Mac (hgl-ai#5285), for maintenance"}]' >"$hub/holds"
linux hold
jq -e 'length==2 and .[1].covers=={kind:"host",host:"host-1"}' "$hub/holds" >/dev/null
linux release
jq -e 'length==1 and .[0].id==2' "$hub/holds" >/dev/null
echo '[]' >"$hub/holds"
( MAC_CODEX_PRINT=000000000000 refuses linux rules codex )
( MAC_CODEX_5H=90 refuses linux rules codex )
refuses remote codex Uppercase check
cp "$hub/usage" "$b/mac-report"
jq '.[1].buckets[0].window="biweek"' "$b/mac-report" >"$hub/usage"
refuses linux rules codex
# Map the disposable sign-in to the fixture print and OS user. Only the
# Linux sibling is visible at the hub, even before the first preview.
jq '.account="222222222222" | .user="worker"' "$b/reading" >"$b/proof"
jq '.[1] += {host:"linux",login:"codex-peer",user:"sibling"}' "$b/mac-report" >"$hub/usage"
refuses linux rules codex
refuses remote codex codex-host-1 rules --reading <"$b/reading"
remote codex codex-host-1 rules --reading <"$b/proof" >/dev/null
plan=$hub/golive/roll/macbridge/host-1/codex-host-1/rules.json
jq -e '.["accounts.codex-host-1"].user=="worker"' "$plan" >/dev/null
cp "$hub/usage" "$b/linux-report"
cp "$b/mac-report" "$hub/usage"
( ACCOUNT_PEER='' remote codex codex-host-1 rules ) >/dev/null
jq -e 'has("mix")|not' "$plan" >/dev/null
( ACCOUNT_ROLE=impl refuses remote agy agy-host-1 rules )
linux rules codex >"$b/diff"
grep -q '^+.*codex-host-1' "$b/diff"
linux rules agy >/dev/null
jq -S . "$hub/doc" | cmp - "$b/before"
linux set agy
refuses linux set codex
linux rules codex >/dev/null
# A Linux poll between preview and set must not change the Mac user.
cp "$b/linux-report" "$hub/usage"
linux set codex
linux set codex
jq -e '
    .accounts["codex-host-1"] == {host:"host-1",runtime:"codex",workers:2,user:"worker"} and
    .mix[0].models[0].accounts == ["agy-peer","agy-host-1"] and
    .mix[0].models[1].effort == "high" and
    ([.mix[].models[]|select(.accounts|index("codex-host-1"))|.model] == ["b","c"]) and
    ([.usage_dispatch.guards[]|select(.profile=="codex-host-1" and .account=="222222222222"
      and .limits==[{scope:"all",window:"week",stop_at_pct:98}])|.model]|sort == ["b","c"])' "$hub/doc" >/dev/null
refuses linux away codex
# The new offer sorts first. Repeat the waived offer in a second role.
cp "$hub/doc" "$b/previous"
jq '.models.aa={family:"gpt"} |
    .mix[0].models += [{model:"aa",accounts:["codex-peer"]}] |
    .mix[1].models += [.mix[0].models[1]] |
    .usage_dispatch.guards["codex-host-1"].waivers=[{owner_comment:1}]' "$b/previous" >"$hub/doc"
remote codex codex-host-1 rules >/dev/null
remote codex codex-host-1 set
jq -e '.usage_dispatch.guards as $g |
    ([$g[]|select(.model=="b")]|length)==1 and
    $g["codex-host-1"].model=="b" and $g["codex-host-1"].waivers[0].owner_comment==1 and
    any($g[]; .model=="aa" and .waivers==null)' "$hub/doc" >/dev/null
mv "$b/previous" "$hub/doc"
cp "$b/mac-report" "$hub/usage"
echo "PASS typed host hold, shared account before preview, during set and on a later model change"
cp "$seat/.host-generation" "$b/generation"
echo drift >"$seat/.host-generation"
refuses mac away codex
grep -q 'host file drift' "$b/refused"
registered codex codex-host-1
mv "$b/generation" "$seat/.host-generation"
# The seats from before hgl-ai#5693 have their logins in the host file.
mv "$seat/bridge/logins/codex-another.toml" "$b/another"
for section in bridge install; do
    printf '\n[%s.logins.codex-another]\n' "$section" >>"$seat/host.toml"
    sed 1d "$b/another" >>"$seat/host.toml"
done
shasum -a 256 "$seat/host.toml" | cut -d' ' -f1 >"$seat/.host-generation"
registered codex codex-another
refuses account agy codex-another away
grep -qx 'STOP: codex-another is not of agy' "$b/refused"
for gone in codex agy; do
    if [ "$gone" = codex ]; then login=codex-host-1 other=agy-host-1
    else login=agy-host-1 other=codex-host-1; fi
    linux back "$gone"
    linux away "$gone"
    jq -e --arg o "$other" '.accounts[$o] and .usage_dispatch.guards[$o] and
        any(.mix[].models[]; .accounts|index($o))' "$hub/doc" >/dev/null
    mac away "$gone"
    unregistered "$gone" "$login"
    registered "${other%%-*}" "$other"
    registered codex codex-another
    [ -f "$seat/queue-bridge/ready" ]
    if [ "$gone" = codex ]; then
        mac add "$first" codex >/dev/null
        sign codex-host-1 codex
        linux rules codex >/dev/null
        linux set codex
    fi
done
account codex codex-another away
unregistered codex codex-another
grep -qx 'removed = true' "$seat/bridge/logins/codex-another.toml"
refuses account codex codex-another away
grep -qx 'STOP: no registered codex-another' "$b/refused"
mac add "$first" codex >/dev/null
unregistered codex codex-another
linux back codex
linux away codex
jq -S . "$hub/doc" | cmp - "$b/before"
echo "PASS rules, stale set refusal, independent back/away, both forms of a registration and re-stage"

# Linux commands in another private home. A stand-in supplies the missing
# seat-kimi unit and synthetic native sign-in, never an account key.
# Restore base lib.sh (no Mac pair) to verify unrelated Linux logins need none.
cp "$b/lib-base.sh" "$hub/golive/lib.sh"
cat >>"$hub/golive/lib.sh" <<'EOF'
MACHINE=played
ACCOUNT=$(id -un)
ENDPOINT=nats://127.0.0.1:1
v3=$HOME/service
EOF
mkdir -p "$hub/service/bridge/logins" "$hub/service/services/bin" "$hub/bin" "$hub/.local/bin"
echo role >"$hub/bin/roles"
cp "$hub/bin/roles" "$hub/service/services/bin/"
cat >"$hub/bin/install" <<'EOF'
#!/bin/sh
case "$1 $2 ${4:-}" in
'install stage ') cat >"$HOME/staged" ;;
'install --help ')
    echo 'install login ACCOUNT --runtime RUNTIME --user USER'
    [ -e "$HOME/old-install" ] || echo 'install login ACCOUNT --remove' ;;
'install login --remove')
    # As the real one: a file over a table of the host file, else no file.
    at=$HOME/service/bridge/logins/$3.toml
    if grep -qxF "[install.logins.$3]" "$HOME/service/bridge/host.toml"; then
        printf '[login]\nremoved = true\n' >"$at"
    else rm "$at"; fi ;;
*) exit 1 ;;
esac
EOF
chmod 700 "$hub/bin/install"
login_cli() { HOME=$hub WAIT_SECONDS=0 PATH="$hub:/usr/bin:/bin" sh "$hub/golive/account.sh" "$@"; }
echo >"$hub/service/bridge/host.toml"
for runtime in kimi claude codex agy; do
    name=$runtime-other
    mkdir -p "$hub/manifests/seat-$runtime"
    echo "name='seat-$runtime'" >"$hub/manifests/seat-$runtime/unit.toml"
    printf '#!/bin/sh\necho "%s-cli 1.2.3"\n' "$runtime" >"$hub/.local/bin/$runtime"
    if [ "$runtime" = kimi ]; then printf '#!/bin/sh\necho "kimi, version 1.2.3"\n' >"$hub/.local/bin/kimi"; fi
    cp "$hub/.local/bin/$runtime" "$hub/bin/seat-$runtime"
    chmod 700 "$hub/bin/seat-$runtime" "$hub/.local/bin/$runtime"
    (cd "$hub" && shasum -a 256 COMMIT bin/* manifests/*/* >SHA256SUMS)
    if [ "$runtime" = codex ]; then
        cp "$hub/SHA256SUMS" "$b/sealed"
        for part in bin/seat-codex manifests/seat-codex/unit.toml bin/install bin/roles COMMIT; do
            awk -v p="$part" '$2!=p' "$b/sealed" >"$hub/SHA256SUMS"
            refuses login_cli "$runtime" "$name" add
            grep -qxF "STOP: unsealed $part" "$b/refused"
            case $part in *seat-codex*) refuses login_cli "$runtime" "$name" table "$hub" ;; esac
            jq -e 'length==0' "$hub/holds" >/dev/null
        done
        mv "$b/sealed" "$hub/SHA256SUMS"
    fi
    login_cli "$runtime" "$name" check >/dev/null
    login_cli "$runtime" "$name" add >"$b/owner"
    jq -e 'length==1 and .[0].covers=={kind:"host",host:"linux"}' "$hub/holds" >/dev/null
    grep -qxF "[program.\"seat-$runtime\"]" "$hub/staged"
    login_cli "$runtime" "$name" table "$hub" >"$b/roll-table"
    grep -qxF "[program.\"seat-$runtime\"]" "$b/roll-table"
    if grep -q 'settings' "$b/roll-table"; then exit 1; fi
    case $runtime in
        kimi) grep -q 'key file' "$b/owner" ;;
        agy) grep -q "account = '$name'" "$hub/staged"
             grep -q 'login agy-other --runtime agy .* --pasted$' "$b/owner" ;;
        claude) grep -q 'login claude-other --runtime claude .* --pasted$' "$b/owner" ;;
        codex) grep -q "login codex-other --runtime codex --user $(id -un)$" "$b/owner" ;;
    esac
    # Codex as on a seat from before hgl-ai#5693, the others with a file each.
    if [ "$runtime" = codex ]; then
        for section in bridge install; do
            printf '[%s.logins.%s]\nruntime = "%s"\n' "$section" "$name" "$runtime" >>"$hub/service/bridge/host.toml"
        done
    else
        printf '[login]\nuser = "worker"\nruntime = "%s"\nlogin_dir = true\n' "$runtime" \
            >"$hub/service/bridge/logins/$name.toml"
    fi
    login_cli "$runtime" "$name" check >"$b/said"
    grep -qx registered "$b/said"
    family=$runtime
    [ "$runtime" != codex ] || family=gpt
    [ "$runtime" != agy ] || family=gemini
    jq -n --arg k "$runtime" --arg f "$family" '
        {models:{future:{family:$f}},accounts:{peer:{runtime:$k}},usage_dispatch:{guards:{}},
         mix:[{role:"review",class:"standard",models:[{model:"future",accounts:["peer"]}]}]}' >"$hub/doc"
    jq -n --arg l "$name" --arg k "$runtime" '
        [{login:$l,user:"worker",host:"linux",runtime:$k,account:"000000000001",
          buckets:(if $k=="agy" then [{scope:"gemini",window:"week"},{scope:"gemini",window:"5h"}]
                   else [{scope:"all",window:"week"}] end)}]' >"$hub/usage"
    peer=peer
    if [ "$runtime" = kimi ]; then
        # First login of this kind. Only the model definition exists so far.
        peer=
        jq '.accounts.peer.runtime="claude" | .models.other={family:"claude"} |
            .mix[0].models[0].model="other"' "$hub/doc" >"$hub/new"
        mv "$hub/new" "$hub/doc"
    fi
    if [ "$runtime" = agy ]; then
        ( AGY_LOGIN=$name refuses login_cli "$runtime" "$name" rules )
        grep -qx 'STOP: specify ACCOUNT_PRINT' "$b/refused"
        ( AGY_LOGIN=$name AGY_PRINT=000000000001 login_cli "$runtime" "$name" rules ) >/dev/null
        jq -e --arg l "$name" '.["usage_dispatch.guards."+$l].limits | any(.[]; .window=="5h" and .stop_at_pct==90)' \
            "$hub/golive/roll/macbridge/linux/$name/rules.json" >/dev/null
    fi
    ( ACCOUNT_PEER=$peer ACCOUNT_PRINT=000000000001 ACCOUNT_WORKERS=3 login_cli "$runtime" "$name" rules ) >/dev/null
    login_cli "$runtime" "$name" set
    jq -e --arg l "$name" --arg p "$peer" '.accounts[$l].workers==3 and .usage_dispatch.guards[$l].model=="future"
        and .mix[0].models[0].accounts==(if $p=="" then ["peer"] else ["peer",$l] end)' "$hub/doc" >/dev/null
    login_cli "$runtime" "$name" back
    if [ "$runtime" = codex ]; then
        cp "$hub/doc" "$b/unreferenced"
        # An installer without --remove: refused before the hold and the rules.
        cp "$hub/rev" "$b/rev"
        touch "$hub/old-install"
        refuses login_cli "$runtime" "$name" away
        grep -q '^STOP: .*roll first$' "$b/refused"
        if grep -q drained "$b/refused"; then exit 1; fi
        cmp "$hub/doc" "$b/unreferenced"
        cmp "$hub/rev" "$b/rev"
        jq -e 'length==0' "$hub/holds" >/dev/null
        rm "$hub/old-install"
        for ref in '.seat=[{account:$l}]' '.deputy.models={first:{accounts:[$l]}}'; do
            jq --arg l "$name" "$ref" "$b/unreferenced" >"$hub/doc"
            cp "$hub/doc" "$b/referenced"
            refuses login_cli "$runtime" "$name" away
            cmp "$hub/doc" "$b/referenced"
            jq -e 'length==0' "$hub/holds" >/dev/null
        done
        mv "$hub/doc" "$hub/race"
        cp "$b/unreferenced" "$hub/doc"
        refuses login_cli "$runtime" "$name" away
        cmp "$hub/doc" "$b/referenced"
        jq -e 'length==0' "$hub/holds" >/dev/null
        mv "$b/unreferenced" "$hub/doc"
        echo "PASS Linux checksum coverage, old installer, seat and deputy refusal before and during hold"
    fi
    login_cli "$runtime" "$name" away
    login_cli "$runtime" "$name" check >"$b/said"
    grep -qx unregistered "$b/said"
    jq -e 'length==0' "$hub/holds" >/dev/null
done
echo "PASS Linux simulation for all four kinds, including first Kimi without a peer and roll tables"
