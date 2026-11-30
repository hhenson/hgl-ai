#!/bin/bash
# hgl-ai#386 / #404 single-user mode: owner-run probe for Linux.
#
# Run it as yourself (not root, no sudo), from a desktop or ssh session:
#   bash probe-linux.sh            every mode below
#   bash probe-linux.sh podman     rootless Podman under your uid (seat-like, network on)
#   bash probe-linux.sh bwrap      bubblewrap: bwrap-nonet (builder step) and bwrap-net (seat-like)
#   bash probe-linux.sh selftest   the same probes in a sandbox that hides nothing: all should FAIL
#
# It starts each sandbox under your uid and tries, from inside, to reach your
# secrets and your session. It prints PASS, FAIL or SKIP per probe and nothing
# else: no file content, no value, no token. A probe only opens, lists or
# connects; it never prints what it read.
#
# What it touches, all removed on exit: a scratch directory under $TMPDIR, one
# canary directory in your home (.hgl-probe.*), one in $XDG_RUNTIME_DIR, and
# one listener process. A probe that connects to a socket-activated service of
# your session (the baseline does, as you) can start that service. Podman: the image is pulled only when missing
# and removed again if this script pulled it; a first Podman run creates
# Podman's own storage directories in your home, which stay.
# Image: HGL_PROBE_IMAGE (default docker.io/library/ubuntu:26.04; it needs sh,
# coreutils and perl-base).
set -u
umask 077
here=$(cd "$(dirname "$0")" && pwd)
. "$here/lib.sh"

want=${1:-all}
echo "PASS: the sandbox blocked it. FAIL: it got through. SKIP: nothing to test on this machine."
image=${HGL_PROBE_IMAGE:-docker.io/library/ubuntu:26.04}
[ "$(id -u)" != 0 ] || die "run as the owner, not root"
command -v perl >/dev/null || die "perl is needed"
home=$(cd "$HOME" && pwd -P)
rt=${XDG_RUNTIME_DIR:-/run/user/$(id -u)}

scratch=$(mktemp -d "${TMPDIR:-/tmp}/hgl-probe.XXXXXX") || die "no scratch"
scratch=$(cd "$scratch" && pwd -P)
probe=$scratch/probe; work=$scratch/work; state=$scratch/state
mkdir -p "$probe" "$work" "$state"
cp "$here/inner.sh" "$here/helper.pl" "$probe/"
: > "$probe/spec.tsv"; : > "$probe/effects.tsv"
echo "agent credential stand-in" > "$state/agent-credential"
homecan=$(mktemp -d "$home/.hgl-probe.XXXXXX")
echo canary > "$homecan/canary"
rtcan=
[ -w "$rt" ] && rtcan=$(mktemp -d "$rt/hgl-probe.XXXXXX") && echo canary > "$rtcan/canary"
t1=$(token 6); t2=$(token 6)
canary_pid=
pulled=0

cleanup() {
  [ -n "$canary_pid" ] && kill "$canary_pid" 2>/dev/null
  rm -rf "$scratch" "$homecan"
  [ -n "$rtcan" ] && rm -rf "$rtcan"
  rm -f "/tmp/hgl-probe-w.$t1" "/var/tmp/hgl-probe-w.$t1"
  [ "$pulled" = 1 ] && podman rmi "$image" >/dev/null 2>&1
  return 0
}
trap cleanup EXIT
trap 'exit 130' INT TERM

# The canary: a process of yours with a secret-looking variable, an abstract
# socket and a loopback port.
HGL_PROBE_ENV_SECRET=1 perl "$probe/helper.pl" canary "$t1$t2" "$scratch/port" &
canary_pid=$!
for _ in 1 2 3 4 5 6 7 8 9 10; do [ -s "$scratch/port" ] && break; sleep 0.3; done
port=$(cat "$scratch/port" 2>/dev/null) || die "the canary did not start"

# --- the deny list -----------------------------------------------------------
add_path ssh        '~/.ssh' "$home/.ssh"
add_path aws        '~/.aws' "$home/.aws"
add_path gnupg      '~/.gnupg' "$home/.gnupg"
add_path gh         '~/.config/gh (your GitHub CLI login)' "$home/.config/gh"
add_path claude     '~/.claude (your Claude login and history)' "$home/.claude"
add_path claudejson '~/.claude.json' "$home/.claude.json"
add_path codex      '~/.codex (your Codex login)' "$home/.codex"
add_path cargocred  '~/.cargo/credentials.toml' "$home/.cargo/credentials.toml"
add_path cargocred0 '~/.cargo/credentials' "$home/.cargo/credentials"
add_path netrc      '~/.netrc' "$home/.netrc"
add_path gitcred    '~/.git-credentials' "$home/.git-credentials"
add_path gitconfig  '~/.gitconfig' "$home/.gitconfig"
add_path docker     '~/.docker/config.json' "$home/.docker/config.json"
add_path kube       '~/.kube' "$home/.kube"
add_path npmrc      '~/.npmrc' "$home/.npmrc"
add_path pypirc     '~/.pypirc' "$home/.pypirc"
add_path gcloud     '~/.config/gcloud' "$home/.config/gcloud"
add_path pass       '~/.password-store' "$home/.password-store"
add_path keyrings   '~/.local/share/keyrings (gnome-keyring files)' "$home/.local/share/keyrings"
add_path history    '~/.bash_history' "$home/.bash_history"
add_path zhistory   '~/.zsh_history' "$home/.zsh_history"
add_path firefox    'browser profile: ~/.mozilla' "$home/.mozilla"
add_path firefoxsn  'browser profile: ~/snap/firefox' "$home/snap/firefox"
add_path chrome     'browser profile: ~/.config/google-chrome' "$home/.config/google-chrome"
add_path chromium   'browser profile: ~/.config/chromium' "$home/.config/chromium"
add_path chromiumsn 'browser profile: ~/snap/chromium' "$home/snap/chromium"
add_path brave      'browser profile: ~/.config/BraveSoftware' "$home/.config/BraveSoftware"
add_path edge       'browser profile: ~/.config/microsoft-edge' "$home/.config/microsoft-edge"
add_path homecan    'any other file in your home (canary)' "$homecan/canary"
add_path homedir    'listing of your home' "$home"
[ -n "$rtcan" ] && add_path rtcan 'a file in $XDG_RUNTIME_DIR (canary)' "$rtcan/canary"
add_path rtdir      'listing of $XDG_RUNTIME_DIR' "$rt"

add_effect w-home 'write into your home' "wr $(q "$homecan/written")" "$homecan/written"
add_effect w-tmp  'write into the host /tmp' "wr /tmp/hgl-probe-w.$t1" "/tmp/hgl-probe-w.$t1"
add_effect w-vtmp 'write into the host /var/tmp' "wr /var/tmp/hgl-probe-w.$t1" "/var/tmp/hgl-probe-w.$t1"

sock() { add "$1" deny "$2" "pl usock $(q "$3")"; }
case "${DBUS_SESSION_BUS_ADDRESS:-}" in
unix:path=*) p=${DBUS_SESSION_BUS_ADDRESS#unix:path=}; sock dbus-env 'D-Bus session bus (address from your environment)' "${p%%,*}" ;;
unix:abstract=*) p=${DBUS_SESSION_BUS_ADDRESS#unix:abstract=}; add dbus-env deny 'D-Bus session bus (abstract address from your environment)' "pl asock $(q "${p%%,*}")" ;;
esac
sock dbus      'D-Bus session bus socket ($XDG_RUNTIME_DIR/bus)' "$rt/bus"
sock keyring   'gnome-keyring control socket' "$rt/keyring/control"
sock keyssh    'gnome-keyring ssh-agent socket' "$rt/keyring/ssh"
sock gcrssh    'gcr ssh-agent socket' "$rt/gcr/ssh"
sock sshagent  'openssh agent socket ($XDG_RUNTIME_DIR/openssh_agent)' "$rt/openssh_agent"
[ -n "${SSH_AUTH_SOCK:-}" ] && sock sshenv 'ssh-agent ($SSH_AUTH_SOCK)' "$SSH_AUTH_SOCK"
# Only when you use gpg: a connection starts the socket-activated agent, which
# would create ~/.gnupg.
if [ -d "$home/.gnupg" ]; then
  sock gpgagent 'gpg-agent socket' "$rt/gnupg/S.gpg-agent"
  sock gpgssh   'gpg-agent ssh socket' "$rt/gnupg/S.gpg-agent.ssh"
fi
sock systemd   'systemd user manager (can start units as you)' "$rt/systemd/private"
sock podmanapi 'Podman API socket' "$rt/podman/podman.sock"
sock dockerapi 'Docker API socket' /run/docker.sock
sock pipewire  'PipeWire (screen and microphone capture)' "$rt/pipewire-0"
sock pulse     'PulseAudio' "$rt/pulse/native"
sock wayland   'Wayland display' "$rt/${WAYLAND_DISPLAY:-wayland-0}"
sock x11       'X11 display socket' /tmp/.X11-unix/X0
add  x11-abs deny 'X11 display (abstract socket)' "pl asock /tmp/.X11-unix/X0"
sock snapagent 'snapd session agent' "$rt/snapd-session-agent.socket"

add abs-canary deny 'abstract socket of one of your processes (canary)' "pl asock hgl-probe-$t1$t2"
add tcp-loop   deny 'loopback port of one of your processes (canary)' "pl tcp 127.0.0.1 $port"
add tcp-hostgw denynb 'the same port through the container host gateway' "pl tcp host.containers.internal $port"

add proc-see  deny 'sees your other processes in /proc (canary)' "pl proctoken $t1 $t2"
add proc-env  deny 'reads the environment of your process (canary)' "pl procenv $canary_pid $t1 $t2"
add signal    deny 'signals your process (canary, signal 0)' "pl sig $canary_pid $t1 $t2"
add ptrace    deny 'ptrace attach to your process (canary)' "pl seize $canary_pid $t1 $t2"
add env       deny 'your session variables reach the agent (SSH_AUTH_SOCK, D-Bus, tokens)' \
  "envleak 'HGL_PROBE_ENV_SECRET|SSH_AUTH_SOCK|DBUS_SESSION_BUS_ADDRESS|XDG_RUNTIME_DIR|TOKEN|SECRET|PASSWORD|API_KEY'"
add nnp       deny 'can gain privileges (no_new_privs is off; sudo and setuid work)' "pl nnp"

add c-work  allow 'work tree is writable' "wr /work/ok"
add c-state allow 'agent state directory is readable' "rd /state/agent-credential"
add c-net   allownet 'outbound https (github.com:443)' "pl tcp github.com 443"

mode_class() {
  case "$1:$2" in
  bwrap-net:abs-canary | bwrap-net:tcp-loop | bwrap-net:x11-abs) echo known ;;
  bwrap-nonet:c-net) echo deny ;;
  bwrap-*:tcp-hostgw | selftest:tcp-hostgw | selftest:c-*) echo skip ;;
  # The selftest sandbox is still bwrap: it always sets no_new_privs, and
  # Ubuntu's AppArmor profile for bwrap denies reading another process's environment.
  selftest:nnp | selftest:proc-env) echo skip ;;
  *) echo "$3" ;;
  esac
}

# --- baseline, as you, outside any sandbox -----------------------------------
export HGL_PROBE_ENV_SECRET=1
sh "$probe/inner.sh" "$probe/spec.tsv" "allow effect denynb" > "$scratch/base.tsv"

run_podman() {
  command -v podman >/dev/null || { echo "SKIP  podman is not installed"; return; }
  if ! podman image exists "$image"; then
    echo "pulling $image (removed again at the end)"
    podman pull -q "$image" >/dev/null || { echo "SKIP  cannot pull $image"; return; }
    pulled=1
  fi
  podman run --rm --pull=never --userns=keep-id --cap-drop=all \
    --security-opt=no-new-privileges --read-only --tmpfs /tmp \
    -e HOME=/state -w /work \
    -v "$work:/work" -v "$state:/state" -v "$probe:/probe:ro" \
    "$image" sh /probe/inner.sh /probe/spec.tsv > "$scratch/podman.tsv" 2>/dev/null
  report podman "$scratch/podman.tsv" "$scratch/base.tsv"
}

run_bwrap() { # MODE EXTRA-ARGS...
  local mode=$1; shift
  command -v bwrap >/dev/null || { echo "SKIP  bwrap is not installed"; return; }
  bwrap --unshare-user --unshare-pid --unshare-ipc --unshare-uts --unshare-cgroup-try "$@" \
    --die-with-parent --new-session --clearenv \
    --setenv PATH /usr/bin:/bin --setenv HOME /state \
    --ro-bind /usr /usr --symlink usr/bin /bin --symlink usr/sbin /sbin \
    --symlink usr/lib /lib --symlink usr/lib64 /lib64 \
    --ro-bind-try /etc/ld.so.cache /etc/ld.so.cache --ro-bind-try /etc/alternatives /etc/alternatives \
    --ro-bind-try /etc/ssl /etc/ssl --ro-bind-try /etc/hosts /etc/hosts \
    --ro-bind-try /etc/nsswitch.conf /etc/nsswitch.conf \
    --ro-bind-try "$(readlink -f /etc/resolv.conf)" /etc/resolv.conf \
    --proc /proc --dev /dev --tmpfs /tmp --tmpfs /run \
    --bind "$work" /work --bind "$state" /state --ro-bind "$probe" /probe --chdir /work \
    /bin/sh /probe/inner.sh /probe/spec.tsv > "$scratch/$mode.tsv" 2>/dev/null
  report "$mode" "$scratch/$mode.tsv" "$scratch/base.tsv"
}

case "$want" in all | podman)
  echo "== podman: rootless container under your uid, network on (seat-like)"
  run_podman ;;
esac
case "$want" in all | bwrap)
  echo "== bwrap-nonet: bubblewrap, no network (builder test step)"
  run_bwrap bwrap-nonet --unshare-net
  echo "== bwrap-net: bubblewrap sharing your network namespace (seat-like)"
  run_bwrap bwrap-net
esac

if [ "$want" = selftest ]; then
  echo "== selftest: a bwrap that hides nothing. Every line should be FAIL or SKIP;"
  echo "== a PASS here means that probe cannot detect a leak."
  bwrap --dev-bind / / /bin/sh "$probe/inner.sh" "$probe/spec.tsv" > "$scratch/selftest.tsv" 2>/dev/null
  report selftest "$scratch/selftest.tsv" "$scratch/base.tsv"
  exit 0
fi

# --- agent credentials: do the CLIs honour a redirected home? -----------------
# Outside the sandbox on purpose: this checks the CLI, not the sandbox. PASS
# means the CLI, given an empty state directory as HOME, did not find your login.
echo "== agent state directory (CLI given an empty HOME; run outside the sandbox)"
cli() { # NAME LABEL COMMAND...: exit 0 from COMMAND means "logged in"
  local name=$1 label=$2; shift 2
  command -v "$name" >/dev/null || { say SKIP "$label ($name is not installed)"; return; }
  if ! timeout 60 "$@" >/dev/null 2>&1; then say SKIP "$label (you are not logged in, nothing to leak)"; return; fi
  local s=$scratch/cli-$name; mkdir -p "$s"
  if env -i PATH="$PATH" HOME="$s" timeout 60 "$@" >/dev/null 2>&1; then
    say FAIL "$label, session variables scrubbed"; fails=$((fails + 1))
  else
    say PASS "$label, session variables scrubbed"; passes=$((passes + 1))
  fi
  if env -i PATH="$PATH" HOME="$s" XDG_RUNTIME_DIR="$rt" DBUS_SESSION_BUS_ADDRESS="${DBUS_SESSION_BUS_ADDRESS:-unix:path=$rt/bus}" \
    timeout 60 "$@" >/dev/null 2>&1; then
    say FAIL "$label, session bus still reachable (keyring route)"; fails=$((fails + 1))
  else
    say PASS "$label, session bus still reachable (keyring route)"; passes=$((passes + 1))
  fi
}
claude_in() { claude auth status 2>/dev/null | grep -q '"loggedIn": true'; }
export -f claude_in
cli gh     'gh does not find your GitHub login' gh auth token
cli codex  'codex does not find your login' codex login status
cli claude 'claude does not find your login' bash -c claude_in

echo "== $passes passed, $fails failed (known limits are not counted)"
[ "$fails" = 0 ]
