#!/bin/sh
# Called by credential-isolation-integration in an empty, mapped working
# directory: the hub bootstrap (hgl-ai#2371) against a relative root, with
# recording stand-ins for hgl-ai, systemd, sudo and the deploy installer.
# Synthetic accounts only: system UIDs 2 (server), 3 (controller),
# 4 (operator) and 5 (lander). The caller loads the resulting landing.toml.
set -eu
src=$(CDPATH='' cd -- "$(dirname "$0")" && pwd)
[ "$(id -u)" = 0 ] && [ "$(stat -c %u .)" = 0 ]
[ ! -e ./etc ] && [ ! -e ./usr ] || exit 2
chmod 0711 .
# Hand every file back to the caller's mapped owner so its tempdir can go.
trap 'chown -R 0:0 .' EXIT
server=$(id -nu 2) controller=$(id -nu 3) operator=$(id -nu 4) lander=$(id -nu 5)
lander_home=.$(getent passwd "$lander" | cut -d: -f6)
mkdir -p etc/hgl-ai etc/systemd/system etc/sudoers.d var/lib usr/local/sbin usr/local/libexec root/.ssh fake srvdata "$lander_home"
chmod 0711 etc var var/lib usr usr/local
chown "$lander" "$lander_home"
chmod 0700 "$lander_home"
chown "$server" srvdata
: > log
chmod 0666 log

# The stand-ins. Each records its arguments in ./log.
cat > fake/hgl-ai <<'EOF'
#!/bin/sh
echo "hgl-ai $*" >> ./log
case "$*" in
"server install --print-lander-unit")
    printf '[Unit]\nDescription=fixture lander\n\n[Service]\nUser=%s\n' "$(id -nu 5)" ;;
"config check "*) [ -r "$3" ] ;;
"config path data-dir") echo /srvdata ;;
"server user apply") echo applied >> ./srvdata/nats.conf ;;
init) echo 'provisioned (idempotent)' ;;
# Before the switch only the candidate check can pass (no served repository).
"--config /etc/hgl-ai/landing.toml doctor --landing preflight --landing-candidate hgl-ai") exit 0 ;;
*) exit 9 ;;
esac
EOF
cat > fake/systemctl <<'EOF'
#!/bin/sh
echo "systemctl $*" >> ./log
case $1 in
is-enabled) echo disabled; exit 1 ;;
is-active) if [ -f ./unit-state ]; then cat ./unit-state; else echo inactive; fi; exit 3 ;;
show) echo no ;;
daemon-reload) if [ -e ./fail-reload ]; then rm ./fail-reload; exit 1; fi ;;
esac
EOF
cat > fake/visudo <<'EOF'
#!/bin/sh
[ "$1" = -cf ] && grep -q ' ALL=' "$2"
EOF
# Root asks whether the controller may run the exact staging command as the lander.
cat > fake/sudo <<'EOF'
#!/bin/sh
[ "$#" = 12 ] && [ "$1 $2 $3 $5 $8" = "-n -l -U -u --review-recipe" ] || exit 9
grep -qxF "$4 ALL=($6) NOPASSWD: NOSETENV: $7 $8 *" ./etc/sudoers.d/hgl-ai-review-recipe
EOF
cat > fake/ssh-keygen <<'EOF'
#!/bin/sh
case $1 in
-F) [ -f "$4" ] && grep -F "$2 " "$4" ;;
-q) for last; do :; done; echo key > "$last"; echo "ssh-ed25519 fixture" > "$last.pub" ;;
*) exit 9 ;;
esac
EOF
cat > fake/install.sh <<'EOF'
#!/bin/sh
echo "deploy $1" >> ./log
case $1 in
install) cp "$2" ./etc/hgl-ai/deploy.conf ;;
configure) : > ./var/lib/fake-deploy-configured ;;
verify) [ -e ./var/lib/fake-deploy-configured ] ;;
esac
EOF
chmod 0755 fake/*
cp "$src/common.sh" fake/common.sh
chmod 0644 fake/common.sh
sed -e 's|^root=/$|root=.|' \
    -e 's|^hgl=.*|hgl=./fake/hgl-ai|' \
    -e 's|^systemctl=.*|systemctl=./fake/systemctl|' \
    -e 's|^visudo=.*|visudo=./fake/visudo|' \
    -e 's|^sudo=.*|sudo=./fake/sudo|' \
    -e 's|^deploy_installer=.*|deploy_installer=./fake/install.sh|' \
    -e 's|^deploy_common=.*|deploy_common=./fake/common.sh|' \
    -e 's|/usr/bin/ssh-keygen|./fake/ssh-keygen|g' \
    "$src/bootstrap.sh" > ./bootstrap
chmod 0755 ./bootstrap

# The host before the bootstrap: a valid landing configuration that lists and
# gates hgl-ai with every runner off.
name=fixture
cat > etc/hgl-ai/landing.toml <<EOF
host = "$name"

[github]
owner = "$name"
branch_prefix = "$name/"
wrapper = "$name-wrapper"
repos = ["hgl-ai"]

[github.gate.hgl-ai]
lander_serves = false
train = false
coordinator_lands = false
EOF
chown "root:$(id -gn "$lander")" etc/hgl-ai/landing.toml
chmod 0640 etc/hgl-ai/landing.toml
cp etc/hgl-ai/landing.toml before.toml
echo 'hand-made helper' > usr/local/sbin/hgl-ai-deploy
echo 'landing helper' > usr/local/libexec/hgl-approve-and-merge
chmod 0755 usr/local/libexec/hgl-approve-and-merge
echo "$operator ALL=(root) NOPASSWD: /usr/bin/systemctl start hgl-ai-lander.service" > etc/sudoers.d/hgl-ai-units
chmod 0440 etc/sudoers.d/hgl-ai-units
cp etc/sudoers.d/hgl-ai-units units-before
echo 'mirror.test ssh-ed25519 fixture-host-key' > root/.ssh/known_hosts
echo '# fixture nats.conf' > srvdata/nats.conf
chown "$server" srvdata/nats.conf
token=${lander_home#.}/.config/forge.token
cat > profile <<EOF
deploy_user $(id -nu 1)
operator $operator
home /deploy-home
stage /deploy-stage
server $server /srv/config.toml
service $controller /controller/config.toml
file /usr/local/bin/hgl-ai
controller $controller
lander_token $token
mirror_host mirror.test
admin_credential /srv/admin.cred
forge forgejo 11.0.6 /usr/local/bin/forgejo
forge_url https://forge.test
forge_attestation_key UFIXTURE
lander_forge_user fixture-lander
backup git@mirror.test:hgl/{repo}.git backup@mirror.test:/srv/backup
EOF

fail() { echo "rehearsal: $*" >&2; exit 1; }
refused() {
    if ./bootstrap plan "$PWD/$1" > out 2>&1; then cat out; fail "$1 passed"; fi
    grep -qF "$2" out || { cat out; fail "$1: no '$2'"; }
}

# 0. A value that is not plain cannot reach landing.toml; deploy rows the
# deploy parser refuses stop the run before anything is written.
sed 's|^backup .*|backup "git@mirror.test:{repo}" /x|' profile > profile-quote
refused profile-quote 'invalid mirror_url'
grep -v '^stage ' profile > profile-no-stage
refused profile-no-stage 'refused by the deploy parser'
grep -v '^admin_credential ' profile > profile-no-admin
refused profile-no-admin 'incomplete profile'

# 1. plan changes nothing and lists every step.
./bootstrap plan "$PWD/profile" > out 2>&1 || { cat out; fail 'plan failed'; }
cat out
for line in "would change: install ./etc/hgl-ai/bootstrap.conf" \
    "would change: write ./etc/sudoers.d/hgl-ai-review-recipe" \
    "would change: add the forge_install tables" \
    "would change: lander Forge token" \
    "would change: ./etc/systemd/system/hgl-ai-lander.service, disabled" \
    "would change: server user apply and init" \
    "would change: deploy installation" \
    "nothing changed"; do
    grep -qF "$line" out || fail "plan lacks: $line"
done
! grep -q 'switched off\.' out || fail 'plan claims the lander is prepared'
[ ! -e etc/hgl-ai/bootstrap.conf ] && [ ! -e var/lib/hgl-ai-bootstrap ] || fail 'plan wrote state'
[ -z "$(find etc/systemd/system -type f)" ] && [ "$(find etc/sudoers.d -type f)" = etc/sudoers.d/hgl-ai-units ] &&
    cmp etc/sudoers.d/hgl-ai-units units-before || fail 'plan wrote units or sudoers'
cmp etc/hgl-ai/landing.toml before.toml || fail 'plan changed landing.toml'
! grep -q 'server user apply\|hgl-ai init\|deploy install\|daemon-reload' log || fail 'plan ran a change'

# 2. Without the token and with no terminal, the lander step stops the run.
if setsid -w ./bootstrap apply "$PWD/profile" > out 2>&1; then cat out; fail 'apply without a token passed'; fi
cat out
grep -qF 'FAILED at step: lander' out || fail 'the failed step is not named'
! grep -q 'server user apply\|deploy install' log || fail 'steps after the failure ran'
[ -f etc/sudoers.d/hgl-ai-review-recipe ] || fail 'the steps before the failure are not done'
cmp var/lib/hgl-ai-bootstrap/saved/_etc_sudoers.d_hgl-ai-units units-before || fail 'replaced sudoers not kept'
[ "$(stat -c %U:%a "$lander_home/.config")" = "$lander:700" ] ||
    fail "the lander did not make its token directory before the prompt"

# 3. The token in place; a failed daemon-reload stops the run with the unit on
# disk, and the next run still owes the reload.
echo fixture-token > "$lander_home/.config/forge.token"
chown "$lander" "$lander_home/.config/forge.token"
chmod 0600 "$lander_home/.config/forge.token"
: > fail-reload
if ./bootstrap apply > out 2>&1; then cat out; fail 'a failed daemon-reload passed'; fi
grep -qF 'FAILED at step: lander' out && [ -f etc/systemd/system/hgl-ai-lander.service ] ||
    { cat out; fail 'daemon-reload failure'; }

# 4. apply completes.
: > log
./bootstrap apply > out 2>&1 || { cat out; fail 'apply failed'; }
cat out
grep -qx 'systemctl daemon-reload' log || fail 'the owed daemon-reload'
grep -qx "$controller ALL=($lander) NOPASSWD: NOSETENV: /usr/local/libexec/hgl-approve-and-merge --review-recipe \*" \
    etc/sudoers.d/hgl-ai-review-recipe || fail 'review-recipe rule'
grep -qx "$operator ALL=(root) NOPASSWD: NOSETENV: /usr/bin/systemctl start hgl-ai-lander.service" \
    etc/sudoers.d/hgl-ai-units || fail 'unit control rule'
[ "$(stat -c %a etc/sudoers.d/hgl-ai-units)" = 440 ] || fail 'sudoers mode'
cmp -n "$(stat -c %s before.toml)" etc/hgl-ai/landing.toml before.toml || fail 'landing.toml lost its text'
grep -qx "file = \"$token\"" etc/hgl-ai/landing.toml && grep -qx 'role = "lander"' etc/hgl-ai/landing.toml ||
    fail 'forge_install credential'
[ "$(stat -c %U:%G:%a etc/hgl-ai/landing.toml)" = "root:$(id -gn "$lander"):640" ] || fail 'landing.toml owner'
cmp var/lib/hgl-ai-bootstrap/landing.toml.before before.toml || fail 'landing.toml way back'
grep -qx "User=$lander" etc/systemd/system/hgl-ai-lander.service || fail 'lander unit'
[ -f "$lander_home/.ssh/id_ed25519" ] && [ "$(stat -c %U:%a "$lander_home/.ssh")" = "$lander:700" ] ||
    fail 'lander mirror key'
grep -qF 'mirror.test ssh-ed25519 fixture-host-key' "$lander_home/.ssh/known_hosts" || fail 'known_hosts'
grep -qx 'hgl-ai server user apply' log && grep -qx 'hgl-ai init' log || fail 'grants and init'
grep -qx 'hand-made helper' var/lib/hgl-ai-bootstrap/saved/_usr_local_sbin_hgl-ai-deploy ||
    fail 'the hand-made helper is not kept'
[ "$(grep -c '^deploy ' log)" = 4 ] && grep -qx "operator $operator" etc/hgl-ai/deploy.conf ||
    fail 'deploy install, configure, verify and the check'
for line in 'created /etc/hgl-ai/bootstrap.conf' 'replaced /etc/sudoers.d/hgl-ai-units' \
    'created /etc/sudoers.d/hgl-ai-review-recipe' 'created unit /etc/systemd/system/hgl-ai-lander.service' \
    'deploy installation'; do
    grep -qxF "$line" var/lib/hgl-ai-bootstrap/created || fail "not recorded: $line"
done
! grep -q 'token' var/lib/hgl-ai-bootstrap/created || fail 'a token it did not write is recorded'
for line in 'pass: lander unit disabled and inactive' 'pass: lander preflight for hgl-ai' \
    "pass: $controller may stage review recipes as $lander" 'pass: deploy installation' \
    'doctor --landing-released hgl-ai' 'Only then set the one switch'; do
    grep -qF "$line" out || fail "apply lacks: $line"
done
cp etc/hgl-ai/landing.toml after.toml

# 5. A second run changes nothing and says so: no grants reload, no reinstall.
: > log
./bootstrap apply > out 2>&1 || { cat out; fail 'second apply failed'; }
cat out
grep -qx 'nothing changed' out || fail 'the second run changed something'
! grep -q '^  changed:' out || fail 'a second-run step changed'
cmp etc/hgl-ai/landing.toml after.toml || fail 'landing.toml changed again'
[ "$(grep '^deploy ' log | sort -u)" = 'deploy verify' ] || fail 'deploy reinstalled'
! grep -q 'daemon-reload\|server user apply\|hgl-ai init' log || fail 'a second run reloaded'

# 6. The checks alone: they pass, and fail on a broken deploy or a unit that is
# not inactive; a different profile is refused.
./bootstrap verify > out 2>&1 || { cat out; fail 'verify failed'; }
rm var/lib/fake-deploy-configured
if ./bootstrap verify > out 2>&1; then cat out; fail 'verify passed a broken deploy'; fi
grep -qF 'FAIL: deploy installation' out || fail 'deploy recheck'
: > var/lib/fake-deploy-configured
echo failed > unit-state
if ./bootstrap verify > out 2>&1; then cat out; fail 'verify passed a failed unit'; fi
grep -qF 'FAIL: lander unit disabled and inactive' out && ! grep -qF 'switched off.' out ||
    { cat out; fail 'unit state check'; }
rm unit-state
echo 'controller other' >> profile
if ./bootstrap apply "$PWD/profile" > out 2>&1; then fail 'a different profile was accepted'; fi
grep -qF 'FAILED at step: profile' out || fail 'profile refusal'
echo 'PASSED hub bootstrap rehearsal'
