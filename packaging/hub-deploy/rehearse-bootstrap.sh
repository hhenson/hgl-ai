#!/bin/sh
# Called by credential-isolation-integration in an empty, mapped working
# directory: the hub bootstrap (hgl-ai#2371) against a relative root, with
# recording stand-ins for hgl-ai, systemd, sudo and the deploy installer.
# Synthetic accounts only: system UIDs 2 (server), 3 (controller),
# 4 (operator) and 5 (lander).
set -eu
src=$(dirname "$0")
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
"config check "*) ! grep -q INVALID "$3" ;;
"config path data-dir") echo /srvdata ;;
"server user apply")
    if [ -e ./srvdata/pending ]; then echo applied >> ./srvdata/nats.conf; rm ./srvdata/pending; fi ;;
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
is-active) echo inactive; exit 3 ;;
esac
EOF
cat > fake/visudo <<'EOF'
#!/bin/sh
[ "$1" = -cf ] && grep -q ' ALL=' "$2"
EOF
cat > fake/sudo <<'EOF'
#!/bin/sh
[ "$1 $2" = "-l -U" ] || exit 9
cat ./etc/sudoers.d/* | grep "^$3 " || true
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
sed -e 's|^root=/$|root=.|' \
    -e 's|^hgl=.*|hgl=./fake/hgl-ai|' \
    -e 's|^systemctl=.*|systemctl=./fake/systemctl|' \
    -e 's|^visudo=.*|visudo=./fake/visudo|' \
    -e 's|^sudo=.*|sudo=./fake/sudo|' \
    -e 's|^deploy_installer=.*|deploy_installer=./fake/install.sh|' \
    -e 's|/usr/bin/ssh-keygen|./fake/ssh-keygen|g' \
    "$src/bootstrap.sh" > ./bootstrap
chmod 0755 ./bootstrap

# The host before the bootstrap.
printf '[github]\nrepos = ["demo"]\n' > etc/hgl-ai/landing.toml
chown "root:$(id -gn "$lander")" etc/hgl-ai/landing.toml
chmod 0640 etc/hgl-ai/landing.toml
cp etc/hgl-ai/landing.toml before.toml
echo 'hand-made helper' > usr/local/sbin/hgl-ai-deploy
echo 'landing helper' > usr/local/libexec/hgl-approve-and-merge
chmod 0755 usr/local/libexec/hgl-approve-and-merge
echo 'mirror.test ssh-ed25519 fixture-host-key' > root/.ssh/known_hosts
echo '# fixture nats.conf' > srvdata/nats.conf
: > srvdata/pending
chown "$server" srvdata/nats.conf srvdata/pending
cat > tables.toml <<'EOF'
[forge_install]
product = "forgejo"
EOF
cat > profile <<EOF
deploy_user $(id -nu 1)
operator $operator
home /deploy-home
stage /deploy-stage
server $server /srv/config.toml
service $controller /controller/config.toml
file /usr/local/bin/hgl-ai
controller $controller
lander_tables $PWD/tables.toml
lander_token ${lander_home#.}/.config/forge.token
mirror_host mirror.test
admin_credential /srv/admin.cred
EOF

fail() { echo "rehearsal: $*" >&2; exit 1; }

# 0. Tables without a final newline would join the end marker; refused.
printf '[forge_install]\nproduct = "forgejo"' > tables-no-newline.toml
sed "s|^lander_tables .*|lander_tables $PWD/tables-no-newline.toml|" profile > profile-no-newline
if ./bootstrap plan "$PWD/profile-no-newline" > out 2>&1; then cat out; fail 'tables without a newline passed'; fi
grep -qF 'must be non-empty and end with a newline' out || { cat out; fail 'newline refusal'; }

# 1. plan changes nothing and lists every step.
./bootstrap plan "$PWD/profile" > out 2>&1 || { cat out; fail 'plan failed'; }
cat out
for line in "would change: install ./etc/hgl-ai/bootstrap.conf" \
    "would change: write ./etc/sudoers.d/hgl-ai-review-recipe" \
    "would change: add the forge_install tables" \
    "would change: lander Forge token" \
    "would change: ./etc/systemd/system/hgl-ai-lander.service, disabled" \
    "would run: server user apply" \
    "would change: deploy installation" \
    "nothing changed"; do
    grep -qF "$line" out || fail "plan lacks: $line"
done
[ ! -e etc/hgl-ai/bootstrap.conf ] && [ ! -e var/lib/hgl-ai-bootstrap ] || fail 'plan wrote state'
[ -z "$(find etc/sudoers.d etc/systemd/system -type f)" ] || fail 'plan wrote units or sudoers'
cmp etc/hgl-ai/landing.toml before.toml || fail 'plan changed landing.toml'
! grep -q 'server user apply\|deploy install\|daemon-reload' log || fail 'plan ran a change'

# 2. Without the token and with no terminal, the lander step stops the run.
if setsid -w ./bootstrap apply "$PWD/profile" > out 2>&1; then cat out; fail 'apply without a token passed'; fi
cat out
grep -qF 'FAILED at step: lander' out || fail 'the failed step is not named'
! grep -q 'server user apply\|deploy install' log || fail 'steps after the failure ran'
[ -f etc/sudoers.d/hgl-ai-review-recipe ] || fail 'the steps before the failure are not done'

# 3. With the token in place, apply completes.
[ -d "$lander_home/.config" ] || fail "the token directory was not made before the prompt"
echo fixture-token > "$lander_home/.config/forge.token"
chown -R "$lander" "$lander_home/.config"
chmod 0600 "$lander_home/.config/forge.token"
: > log
./bootstrap apply > out 2>&1 || { cat out; fail 'apply failed'; }
cat out
grep -qx "$controller ALL=($lander) NOPASSWD: NOSETENV: /usr/local/libexec/hgl-approve-and-merge --review-recipe \*" \
    etc/sudoers.d/hgl-ai-review-recipe || fail 'review-recipe rule'
grep -qx "$operator ALL=(root) NOPASSWD: NOSETENV: /usr/bin/systemctl start hgl-ai-lander.service" \
    etc/sudoers.d/hgl-ai-units || fail 'unit control rule'
[ "$(stat -c %a etc/sudoers.d/hgl-ai-units)" = 440 ] || fail 'sudoers mode'
head -n 2 etc/hgl-ai/landing.toml | cmp - before.toml || fail 'landing.toml lost its tables'
grep -qx 'product = "forgejo"' etc/hgl-ai/landing.toml || fail 'forge_install tables'
[ "$(stat -c %U:%G:%a etc/hgl-ai/landing.toml)" = "root:$(id -gn "$lander"):640" ] || fail 'landing.toml owner'
cmp var/lib/hgl-ai-bootstrap/landing.toml.before before.toml || fail 'landing.toml way back'
grep -qx "User=$lander" etc/systemd/system/hgl-ai-lander.service || fail 'lander unit'
grep -qx 'systemctl daemon-reload' log || fail 'daemon-reload'
[ -f "$lander_home/.ssh/id_ed25519" ] && [ "$(stat -c %U:%a "$lander_home/.ssh")" = "$lander:700" ] ||
    fail 'lander mirror key'
grep -qF 'mirror.test ssh-ed25519 fixture-host-key' "$lander_home/.ssh/known_hosts" || fail 'known_hosts'
grep -qx 'applied' srvdata/nats.conf && grep -qF 'changed: hub grants reloaded' out || fail 'grants'
grep -qx 'hgl-ai init' log || fail 'init'
grep -qx 'hand-made helper' var/lib/hgl-ai-bootstrap/saved/._usr_local_sbin_hgl-ai-deploy ||
    fail 'the hand-made helper is not kept'
[ "$(grep -c '^deploy ' log)" = 3 ] && grep -qx "operator $operator" etc/hgl-ai/deploy.conf ||
    fail 'deploy install, configure and verify'
grep -qF 'pass: lander preflight for hgl-ai' out && grep -qF 'lander_serves = true' out || fail 'checks and the switch'
cp etc/hgl-ai/landing.toml after.toml

# 4. A second run changes nothing and says so, and reads only the root copies.
rm tables.toml
: > log
./bootstrap apply > out 2>&1 || { cat out; fail 'second apply failed'; }
cat out
grep -qx 'nothing changed' out || fail 'the second run changed something'
! grep -q '^  changed:' out || fail 'a second-run step changed'
cmp etc/hgl-ai/landing.toml after.toml || fail 'landing.toml changed again'
[ "$(grep '^deploy ' log)" = 'deploy verify' ] || fail 'deploy reinstalled'
! grep -q daemon-reload log || fail 'units reloaded again'

# 5. The checks alone; a different profile is refused.
./bootstrap verify > out 2>&1 || { cat out; fail 'verify failed'; }
echo 'controller other' >> profile
if ./bootstrap apply "$PWD/profile" > out 2>&1; then fail 'a different profile was accepted'; fi
grep -qF 'FAILED at step: profile' out || fail 'profile refusal'
echo 'PASSED hub bootstrap rehearsal'
