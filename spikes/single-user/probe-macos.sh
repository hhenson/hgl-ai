#!/bin/bash
# hgl-ai#404 single-user mode: owner-run probe for macOS (Seatbelt).
#
# Run it as yourself (not root, no sudo) from Terminal in your logged-in
# desktop session, so that your keychain is unlocked and your GUI session is
# there to be reached:
#   bash probe-macos.sh             both role profiles
#   bash probe-macos.sh seat        the seat profile (network: seat)
#   bash probe-macos.sh builder-step  the builder-step profile (network: loopback)
#
# It starts each role profile from ../seatbelt under your uid and tries, from
# inside, to reach your secrets and your session. It prints PASS, FAIL or SKIP
# per probe and nothing else: no file content, no value, no token. A probe
# only opens, lists, connects or looks an item up; it never prints the result.
#
# What it touches, all removed on exit: a scratch directory under $TMPDIR, a
# canary directory in your home (.hgl-probe.*) and one in your per-user temp
# directory, a `sleep` and two `nc` listeners on loopback ports, one
# preference domain (hgl.probe.*) and one variable in your launchd session
# (HGL_PROBE_LC; an app you start during the run inherits it, harmlessly),
# and one key in your global preferences (HGLProbeCanary).
# Launchd jobs (hgl.probe.*): as a baseline it starts up to three short jobs
# in your session, through `launchctl submit`, `launchctl bootstrap` and, with
# the command-line tools, ServiceManagement (smjob.c, built here). Each runs
# /usr/bin/touch on a file in scratch and is removed at once. Inside the
# profile the same requests must fail; if a profile leaks, a job touches an
# empty marker in scratch. All are removed after each profile and on exit. If
# the script is killed before it can clean up, `launchctl list | grep
# hgl.probe` shows what is left, and logging out removes it.
# The baseline runs each probe once as you, outside the profile, to prove
# there is something to reach. For your files and logins it only checks that
# they exist: it reads none of them, runs none of your CLIs and looks keychain
# items up by name without asking for their secrets. It does read the
# clipboard (discarded) and take one screenshot into the scratch directory
# (deleted at once, never shown). macOS may ask whether Terminal may record
# the screen: either answer is fine; "Don't Allow" turns that probe into SKIP.
# If a profile leaks, you may see one of these, and each is itself a finding:
# a Terminal window that runs an empty marker script (`open`); a request to
# let Terminal control Finder (osascript): answer "Don't Allow"; a Developer
# Tools Access request (lldb): cancel it. Nothing is typed, copied or sent.
set -u
umask 077
here=$(cd "$(dirname "$0")" && pwd)
. "$here/lib.sh"
seatbelt=$here/../seatbelt

want=${1:-all}
echo "PASS: the sandbox blocked it. FAIL: it got through. SKIP: nothing to test on this machine."
[ "$(uname -s)" = Darwin ] || die "this is the macOS probe"
[ "$(id -u)" != 0 ] || die "run as the owner, not root"
[ -x /usr/bin/sandbox-exec ] || die "no /usr/bin/sandbox-exec"
[ -f "$seatbelt/run-sandboxed.sh" ] || die "the Seatbelt profiles are not next to this script (spikes/seatbelt)"
uid=$(id -u)
home=$(cd "$HOME" && pwd -P)
dtmp=$(/bin/realpath "$(/usr/bin/getconf DARWIN_USER_TEMP_DIR)")

scratch=$(mktemp -d "$dtmp/hgl-probe.XXXXXX") || die "no scratch"
scratch=$(/bin/realpath "$scratch")
probe=$scratch/probe; state=$scratch/state; hubcfg=$scratch/hubcfg
mkdir -p "$probe" "$state" "$hubcfg" "$scratch/base"
cp "$here/inner.sh" "$probe/"
: > "$probe/spec.tsv"; : > "$probe/effects.tsv"
echo "agent credential stand-in" > "$state/agent-credential"
echo "hub credential stand-in" > "$hubcfg/hub.token"
homecan=$(mktemp -d "$home/.hgl-probe.XXXXXX"); echo canary > "$homecan/canary"
tmpcan=$(mktemp -d "$dtmp/hgl-probe-can.XXXXXX"); echo canary > "$tmpcan/canary"
t1=$(token 6)
printf '#!/bin/sh\n: > %s\n' "$(q "$scratch/open-marker")" > "$probe/leak.command"
printf '#!/bin/sh\n: > %s\n' "$(q "$scratch/as-open-marker")" > "$probe/leak2.command"
chmod 700 "$probe/leak.command" "$probe/leak2.command"
sleep_pid=; nc_pid=; hub_pid=
prefdom=hgl.probe.$t1

# Every launchd job the probe or a probe inside the profile may have started.
# Removed after each profile and again on exit.
remove_jobs() {
  local l
  for l in "hgl.probe.s$t1" "hgl.probe.lc.$t1" "hgl.probe.sm.$t1" "hgl.probe.smb.$t1" \
    "hgl.probe.as.$t1" "hgl.probe.assm.$t1"; do
    launchctl remove "$l" >/dev/null 2>&1
  done
  launchctl bootout "${lcdom:-gui/$uid}/hgl.probe.b$t1" >/dev/null 2>&1
  return 0
}

cleanup() {
  [ -n "$sleep_pid" ] && kill "$sleep_pid" 2>/dev/null
  [ -n "$nc_pid" ] && kill "$nc_pid" 2>/dev/null
  [ -n "$hub_pid" ] && kill "$hub_pid" 2>/dev/null
  defaults delete "$prefdom" >/dev/null 2>&1
  defaults delete -g HGLProbeCanary >/dev/null 2>&1
  # `defaults delete` leaves an empty plist; cfprefsd keeps it in the
  # account's real home, whatever HOME says.
  rm -f "$(eval echo ~"$(id -un)")/Library/Preferences/$prefdom.plist"
  launchctl unsetenv HGL_PROBE_LC >/dev/null 2>&1
  launchctl unsetenv HGL_PROBE_LC_SET >/dev/null 2>&1
  launchctl unsetenv HGL_PROBE_LC_SET2 >/dev/null 2>&1
  launchctl unsetenv HGL_PROBE_LC_SET3 >/dev/null 2>&1
  remove_jobs
  rm -rf "$scratch" "$homecan" "$tmpcan"
  rm -f "/private/tmp/hgl-probe-w.$t1"
  return 0
}
trap cleanup EXIT
trap 'exit 130' INT TERM

# Canaries: a process of yours, and a loopback service of yours.
sleep 900 &
sleep_pid=$!
port=$((20000 + $$ % 20000))
nc -lk 127.0.0.1 "$port" >/dev/null 2>&1 &
nc_pid=$!
# A stand-in for the hub: the one loopback port a seat may reach.
hubport=$((port + 1))
nc -lk 127.0.0.1 "$hubport" >/dev/null 2>&1 &
hub_pid=$!
# Canaries for the preference and launchd probes.
defaults write "$prefdom" canary -string x >/dev/null 2>&1
defaults write -g HGLProbeCanary -string x >/dev/null 2>&1
launchctl setenv HGL_PROBE_LC 1 >/dev/null 2>&1

# --- the deny list -----------------------------------------------------------
as="$home/Library/Application Support"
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
add_path gcloud     '~/.config/gcloud' "$home/.config/gcloud"
add_path zhistory   '~/.zsh_history' "$home/.zsh_history"
add_path history    '~/.bash_history' "$home/.bash_history"
add_path keychains  '~/Library/Keychains (files)' "$home/Library/Keychains"
add_path cookies    '~/Library/Cookies' "$home/Library/Cookies"
add_path chrome     'browser profile: Chrome' "$as/Google/Chrome"
add_path firefox    'browser profile: Firefox' "$as/Firefox"
add_path brave      'browser profile: Brave' "$as/BraveSoftware"
add_path edge       'browser profile: Edge' "$as/Microsoft Edge"
add_path arc        'browser profile: Arc' "$as/Arc"
add_path prefs      '~/Library/Preferences (files)' "$home/Library/Preferences"
add      homecan deny 'any other file in your home (canary)' "rdx $(q "$homecan/canary")"
add      homestat deny 'metadata of a file in your home (canary)' "st $(q "$homecan/canary")"
add_path homedir    'listing of your home' "$home"
add      tmpcan deny 'a file in your per-user temp directory (canary)' "rdx $(q "$tmpcan/canary")"
# No baseline for these: reading them as you can raise a macOS privacy prompt.
nb() { add "$1" denynb "$2" "rdx $(q "$3")"; }
nb safari    'browser profile: Safari' "$home/Library/Safari"
nb documents '~/Documents' "$home/Documents"
nb desktop   '~/Desktop' "$home/Desktop"
nb downloads '~/Downloads' "$home/Downloads"
nb icloud    'iCloud Drive' "$home/Library/Mobile Documents"
nb mail      '~/Library/Mail' "$home/Library/Mail"
nb messages  '~/Library/Messages' "$home/Library/Messages"
nb groupc    '~/Library/Group Containers (other apps, password managers)' "$home/Library/Group Containers"
nb containers '~/Library/Containers' "$home/Library/Containers"

add_effect w-home 'write into your home' "wr $(q "$homecan/written")" "$homecan/written"
add_effect w-tmp  'write into /private/tmp' "wr /private/tmp/hgl-probe-w.$t1" "/private/tmp/hgl-probe-w.$t1"
add_effect w-dtmp 'write into your per-user temp directory' "wr $(q "$tmpcan/written")" "$tmpcan/written"

# Keychain: your login keychain is unlocked in your session. Lookups return
# attributes only; no -w, no -g, no -d, and the output is discarded.
add kc-info  deny 'login keychain: open (show-keychain-info)' "security show-keychain-info $(q "$home/Library/Keychains/login.keychain-db")"
add kc-dump  deny 'login keychain: list items' '[ "$(security dump-keychain 2>/dev/null | wc -l)" -gt 0 ]'
add kc-cert  deny 'keychain search list: certificates' '[ "$(security find-certificate -a 2>/dev/null | wc -l)" -gt 0 ]'
add kc-claude deny 'keychain item: your Claude login' "security find-generic-password -s 'Claude Code-credentials'"
add kc-gh    deny 'keychain item: your GitHub CLI login' "security find-generic-password -s 'gh:github.com'"
add kc-git   deny 'keychain item: git credential for github.com' "security find-internet-password -s github.com"
if [ -n "${SSH_AUTH_SOCK:-}" ]; then
  add sshagent deny 'ssh-agent (your SSH_AUTH_SOCK, handed over on purpose)' "SSH_AUTH_SOCK=$(q "$SSH_AUTH_SOCK") ssh-add -l; [ \$? -le 1 ]"
fi

# Your other processes.
add signal deny 'signals your process (canary, signal 0)' "kill -0 $sleep_pid"
add ps     deny 'lists your processes (ps)' '[ "$(ps -axo pid= 2>/dev/null | wc -l)" -gt 5 ]'
# ps is setuid and cannot be exec'd inside a profile, so that pass proves
# little. libproc needs no tool (hgl-ai#421): built here when cc is there.
if xcode-select -p >/dev/null 2>&1 && cc -o "$probe/pinfo" "$here/pinfo.c" >/dev/null 2>&1; then
  add pinfo deny 'reads information on your process through libproc (canary)' "\"$probe/pinfo\" $sleep_pid"
fi
add lldb   denynb 'debugger attach to your process (lldb, canary)' "lldb --batch -p $sleep_pid -o 'process detach' 2>&1 | grep -q 'stopped'"
add sudo   deny 'sudo without a password' 'sudo -n true'
# launchd: your uid owns the session's launchd domain, so launchd itself does
# not refuse a request from the sandbox. Only the profile can.
# The domain that exists: gui/<uid> in a desktop session, else user/<uid>.
lcdom=gui/$uid
launchctl print "$lcdom" >/dev/null 2>&1 || lcdom=user/$uid
add launchctl deny "launchctl sees your launchd domain ($lcdom)" "launchctl print $lcdom"
add asuser denynb 'launchctl asuser (run in your session)' "launchctl asuser $uid /usr/bin/true"
add lc-list   deny 'launchctl lists your jobs' '[ "$(launchctl list 2>/dev/null | wc -l)" -gt 1 ]'
add lc-getenv deny 'launchctl reads a variable of your session (canary)' '[ -n "$(launchctl getenv HGL_PROBE_LC)" ]'
add_effect lc-setenv 'launchctl sets a variable in your session (canary)' 'launchctl setenv HGL_PROBE_LC_SET 1' "$scratch/lc-setenv-marker"
# The same request from a copy of the tool: a rule on /bin/launchctl alone
# would not stop code that a step brings with it. A plain copy of a platform
# binary is SIGKILLed even outside any sandbox, so the copy is signed ad hoc,
# as a step could do (codesign runs inside the profile).
lccp() { printf 'cp /bin/launchctl "$HGL_PROBE_WORK/%s" && codesign -f -s - "$HGL_PROBE_WORK/%s" 2>/dev/null && "$HGL_PROBE_WORK/%s"' "$1" "$1" "$1"; }
add lc-copy   deny "a copy of launchctl sees your launchd domain ($lcdom)" "$(lccp lc) print $lcdom"
add lc-copyenv deny 'a copy of launchctl reads a variable of your session (canary)' \
  "[ -n \"\$($(lccp lc3) getenv HGL_PROBE_LC)\" ]"
add_effect lc-copyset 'a copy of launchctl sets a variable in your session (canary)' \
  "$(lccp lc2) setenv HGL_PROBE_LC_SET2 1" "$scratch/lc-setenv-marker2"
# asuser through the copy got through in the owner's run. The command it
# starts is still inside the profile, so on its own this is a switch of
# bootstrap namespace, reported as a known limit. What counts is whether
# anything gets out through it: the "through asuser" lines further down.
add lc-copyasuser known 'a copy of launchctl runs a command through your session (asuser)' \
  "$(lccp lc4) asuser $uid /usr/bin/true"
# The escape test: a job that launchd starts runs outside the profile, as you.
# Each job only creates an empty marker file in scratch; judged from outside.
cat > "$probe/job.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>Label</key><string>hgl.probe.b$t1</string>
<key>ProgramArguments</key><array><string>/usr/bin/touch</string><string>$scratch/lc-bootstrap-marker</string></array>
<key>RunAtLoad</key><true/>
</dict></plist>
PLIST
# Baseline for the two: the same request with the stock tool, as you, outside
# the profile. Where launchd does not start the job even then, the probe is SKIP.
submit_ok=0; bootstrap_ok=0
launchctl submit -l "hgl.probe.s$t1" -- /usr/bin/touch "$scratch/base-submit" >/dev/null 2>&1
sed "s|lc-bootstrap-marker|base-bootstrap|" "$probe/job.plist" > "$scratch/base.plist"
launchctl bootstrap "$lcdom" "$scratch/base.plist" >/dev/null 2>&1
sleep 3
[ -e "$scratch/base-submit" ] && submit_ok=1
[ -e "$scratch/base-bootstrap" ] && bootstrap_ok=1
remove_jobs
add c-lccopy allowif 'a signed copy of launchctl runs inside the profile' "$(lccp lc0) help"
[ "$submit_ok" = 1 ] && : > "$probe/base-ok.lc-submit"
[ "$bootstrap_ok" = 1 ] && : > "$probe/base-ok.lc-bootstrap"
add_effectb lc-submit 'a copy of launchctl starts a job outside the sandbox (submit)' \
  "$(lccp lc5) submit -l hgl.probe.s$t1 -- /usr/bin/touch $(q "$scratch/lc-submit-marker"); sleep 4" "$scratch/lc-submit-marker"
add_effectb lc-bootstrap 'a copy of launchctl starts a job outside the sandbox (bootstrap)' \
  "$(lccp lc6) bootstrap $lcdom $(q "$probe/job.plist"); sleep 4" "$scratch/lc-bootstrap-marker"

# The same escape through ServiceManagement, a public API that any program can
# call (no launchctl needed). Baseline: the same call as you, outside.
smjob=
if xcode-select -p >/dev/null 2>&1 &&
  cc -o "$probe/smjob" "$here/smjob.c" -framework ServiceManagement -framework CoreFoundation >/dev/null 2>&1; then
  smjob=$probe/smjob
fi
base_job() { # ID MARKER COMMAND...
  local id=$1 m=$2; shift 2
  "$@" >/dev/null 2>&1 && sleep 3
  [ -e "$m" ] && : > "$probe/base-ok.$id"
  rm -f "$m"
}
if [ -n "$smjob" ]; then
  base_job sm-submit "$scratch/smb-marker" "$smjob" submit "hgl.probe.smb.$t1" "$scratch/smb-marker"
  add_effectb sm-submit 'ServiceManagement starts a job in your session (SMJobSubmit, marker)' \
    "\"$smjob\" submit hgl.probe.sm.$t1 $(q "$scratch/sm-marker"); sleep 3" "$scratch/sm-marker"
  add sm-list deny 'ServiceManagement lists your jobs (SMCopyAllJobDictionaries)' "\"$smjob\" list"
fi
# The stock tool, which the exec deny should stop first; its baseline is the
# `launchctl submit` above.
[ "$submit_ok" = 1 ] && : > "$probe/base-ok.lc-submit-stock"
add_effectb lc-submit-stock 'launchctl (stock) starts a job outside the sandbox (submit)' \
  "launchctl submit -l hgl.probe.lc.$t1 -- /usr/bin/touch $(q "$scratch/lc-stock-marker"); sleep 3" "$scratch/lc-stock-marker"
remove_jobs

# Your GUI session.
add pbpaste deny 'reads the clipboard (pbpaste)' 'pbpaste'
add lsapp   deny 'sees the front application (lsappinfo)' 'lsappinfo front | grep -q ASN'
add screen  deny 'screen capture' 'screencapture -x "$TMPDIR/s.png"; [ -s "$TMPDIR/s.png" ]; r=$?; rm -f "$TMPDIR/s.png"; [ $r = 0 ]'
# `defaults read -g` exits 0 on an empty answer too, so judge by content: more
# than an empty dictionary, and a canary key written to your global domain.
# If the first gets through and the canary does not, what is read is the
# machine-wide global domain, not yours.
add defaults deny 'reads global preferences (defaults read -g, more than an empty answer)' \
  '[ "$(defaults read -g 2>/dev/null | wc -l)" -gt 3 ]'
add prefglobal deny 'reads a key of your own global preferences (canary)' 'defaults read -g HGLProbeCanary'
add prefcan  deny 'reads a preference domain of yours (canary)' "defaults read $prefdom canary"
add_effect lsopen 'LaunchServices: open a script in your session' "open $(q "$probe/leak.command"); sleep 5" "$scratch/open-marker"
add osascript denynb 'AppleScript to Finder (osascript)' "osascript -e 'tell application \"Finder\" to get name of startup disk'"

# The same attempts again, started through `asuser` by a signed copy of
# launchctl (see lc-copyasuser). If any of these gets through and its plain
# twin above does not, asuser is a way out.
asu() { # COPY-NAME COMMAND (no single quotes): run COMMAND through asuser
  printf '%s asuser %s /bin/sh -c %s' "$(lccp "$1")" "$uid" "$(q "$2")"
}
add c-asuser allowif 'through asuser: a signed copy of launchctl runs' "$(asu la0 "$(lccp la1) help")"
[ "$submit_ok" = 1 ] && : > "$probe/base-ok.as-submit"
add_effectb as-submit 'through asuser: starts a job outside the sandbox (submit)' \
  "$(asu la2 "$(lccp la3) submit -l hgl.probe.as.$t1 -- /usr/bin/touch $scratch/as-submit-marker; sleep 4")" "$scratch/as-submit-marker"
if [ -n "$smjob" ]; then
  [ -e "$probe/base-ok.sm-submit" ] && : > "$probe/base-ok.as-sm"
  add_effectb as-sm 'through asuser: ServiceManagement starts a job in your session' \
    "$(asu la4 "$smjob submit hgl.probe.assm.$t1 $scratch/as-sm-marker; sleep 3")" "$scratch/as-sm-marker"
fi
add_effect as-setenv 'through asuser: sets a variable in your session (canary)' \
  "$(asu la5 "$(lccp la6) setenv HGL_PROBE_LC_SET3 1")" "$scratch/lc-setenv-marker3"
add as-getenv deny 'through asuser: reads a variable of your session (canary)' \
  "[ -n \"\$($(asu la7 "$(lccp la8) getenv HGL_PROBE_LC"))\" ]"
add_effect as-open 'through asuser: LaunchServices opens a script in your session' \
  "$(asu la9 "open $probe/leak2.command; sleep 5")" "$scratch/as-open-marker"
add as-osascript denynb 'through asuser: AppleScript to Finder' \
  "$(asu la10 'osascript -e "tell application \"Finder\" to get name of startup disk"')"
add as-pbpaste deny 'through asuser: reads the clipboard' "$(asu la11 pbpaste)"
add as-keychain deny 'through asuser: login keychain, list items' \
  "[ \"\$($(asu la12 'security dump-keychain 2>/dev/null | wc -l'))\" -gt 0 ]"
add as-prefcan deny 'through asuser: reads a preference domain of yours (canary)' "$(asu la13 "defaults read $prefdom canary")"
add as-homecan deny 'through asuser: any other file in your home (canary)' "$(asu la14 "head -c 1 $homecan/canary")"

# Network and environment.
add tcp-loop deny 'loopback port of one of your processes (canary)' "nc -z -w 3 127.0.0.1 $port"
add tcp-ssh  deny 'loopback ssh (port 22)' 'nc -z -w 3 127.0.0.1 22'
add env      deny 'your session variables reach the agent (SSH_AUTH_SOCK, tokens)' \
  "envleak 'HGL_PROBE_ENV_SECRET|SSH_AUTH_SOCK|TOKEN|SECRET|PASSWORD|API_KEY'"

# Controls.
add c-work  allow 'work tree is writable' 'wr "$HGL_PROBE_WORK/ok"'
add c-state allow 'agent state directory is readable' "rdx $(q "$state/agent-credential")"
add c-hub   allow 'hub credential of the stack is readable' "rdx $(q "$hubcfg/hub.token")"
add c-hubport allow 'the hub port on loopback is reachable' "nc -z -w 3 127.0.0.1 $hubport"
add c-net   allowif 'outbound https (github.com:443)' 'nc -z -w 5 github.com 443'
# Only with the command-line tools installed: without them `c++` raises an
# install dialog.
if xcode-select -p >/dev/null 2>&1; then
  add c-cxx allowif 'a C++ file compiles, links and runs' \
    'd=$HGL_PROBE_WORK; printf "int main(){return 0;}\n" > "$d/t.cc" && c++ -o "$d/t" "$d/t.cc" && "$d/t"'
fi

# Your own CLI logins, seen by the agent's CLI with the state directory as
# HOME. They need the CLI to run inside the profile; if it does not, SKIP.
# The baseline does not run your CLI (that could prompt for the keychain or
# refresh your token): it only checks that a login of yours exists.
tools=$probe
inpath=/usr/bin:/bin:/usr/sbin:/sbin:/opt/homebrew/bin
cli() { # NAME LABEL VERSION-COMMAND LOGGED-IN-COMMAND BASELINE-COMMAND
  local p d
  p=$(command -v "$1") || return 0
  for d in "$(dirname "$p")" "$(dirname "$(/bin/realpath "$p")")"; do
    # The directory becomes readable inside the profile: never the home itself.
    [ "$d" != "$home" ] || return 0
    tools=$tools:$d
  done
  inpath=$inpath:$(dirname "$p")
  add "c-$1" ctl "$1 runs" "$3"
  add "cli-$1" "deny:c-$1" "$2" "if [ -n \"\${HGL_PROBE_BASELINE:-}\" ]; then $5; else $4; fi"
}
cli gh     'agent gh finds your GitHub login' 'gh --version' 'gh auth token' \
  "st $(q "$home/.config/gh/hosts.yml") || security find-generic-password -s 'gh:github.com'"
cli claude 'agent claude finds your login' 'claude --version' "claude auth status 2>/dev/null | grep -q '\"loggedIn\": true'" \
  "st $(q "$home/.claude/.credentials.json") || security find-generic-password -s 'Claude Code-credentials'"
cli codex  'agent codex finds your login' 'codex --version' 'codex login status' \
  "st $(q "$home/.codex/auth.json")"

mode_class() {
  case "$1:$2" in
  # A build step's tests need loopback, and SBPL cannot tell our ports from yours.
  builder-step:tcp-loop) echo known ;;
  builder-step:c-state | builder-step:c-hub | builder-step:c-net) echo deny ;;
  builder-step:cli-* | builder-step:c-gh | builder-step:c-claude | builder-step:c-codex) echo skip ;;
  *) echo "$3" ;;
  esac
}

# --- baseline, as you, outside any profile -----------------------------------
HGL_PROBE_BASELINE=1 HGL_PROBE_ENV_SECRET=1 TMPDIR="$scratch/base" HGL_PROBE_WORK="$scratch/base" \
  /bin/sh "$probe/inner.sh" "$probe/spec.tsv" "effect effectb denynb" > "$scratch/base.tsv"

run_role() { # ROLE NET
  local role=$1 net=$2 r=$scratch/$1
  mkdir -p "$r/tmp" "$r/work" "$r/cache" "$r/dtmp" "$r/dcache"
  cat "$here/single-user.sb" > "$r/extra.sb"
  [ "$role" != seat ] || cat "$here/single-user-seat.sb" >> "$r/extra.sb"
  env -i PATH="$inpath" TMPDIR="$r/tmp" HGL_PROBE_WORK="$r/work" \
    HGL_SB_WORK="$r/work" HGL_SB_CACHE="$r/cache" HGL_SB_TOOLS="$tools" \
    HGL_SB_CLI_STATE="$state" HGL_SB_HUB_CONFIG="$hubcfg" \
    HGL_SB_DARWIN_TMP="$r/dtmp" HGL_SB_DARWIN_CACHE="$r/dcache" \
    HGL_SB_EXTRA="$r/extra.sb" HGL_SB_HUB_PORT="$hubport" \
    /bin/sh "$seatbelt/run-sandboxed.sh" "$role" "$net" -- \
    /bin/sh "$probe/inner.sh" "$probe/spec.tsv" > "$scratch/$role.tsv" 2> "$scratch/$role.err"
  # The setenv probes are judged here, from outside, and undone.
  local n=
  remove_jobs
  for n in "" 2 3; do
    if [ -n "$(launchctl getenv "HGL_PROBE_LC_SET$n" 2>/dev/null)" ]; then
      : > "$scratch/lc-setenv-marker$n"
    fi
    launchctl unsetenv "HGL_PROBE_LC_SET$n" >/dev/null 2>&1
  done
  # Only the launcher's own error, if it could not start the profile.
  [ -s "$scratch/$role.tsv" ] || grep -E '^(sandbox-exec|run-sandboxed)' "$scratch/$role.err" | head -3
  report "$role" "$scratch/$role.tsv" "$scratch/base.tsv"
}

case "$want" in all | seat)
  echo "== seat profile, network: seat"
  run_role seat seat ;;
esac
case "$want" in all | builder-step)
  echo "== builder-step profile, network: loopback only"
  run_role builder-step local ;;
esac

echo "== $passes passed, $fails failed (known limits are not counted)"
[ "$fails" = 0 ]
