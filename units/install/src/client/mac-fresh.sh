#!/bin/sh
# Fresh install only. Run the reviewed copy in the protected input directory.
set -efu
umask 077
export LC_ALL=C PATH=/usr/bin:/bin:/usr/sbin:/sbin
exec </dev/null 2>/dev/null
step=invocation
trap 'rc=$?; if [ "$rc" != 0 ]; then echo "STOPPED at $step"; fi' EXIT
trap 'exit 130' INT TERM HUP
[ "$#" = 1 ] || exit 1
mode=$1
case "$mode" in --dry-run|--check|--apply|--back) ;; *) exit 1 ;; esac
library=/Library
parent=@PARENT@
units=$parent/units
daemons=$library/LaunchDaemons
rules=/private/etc/sudoers.d
grant=$rules/hgl-v3-mac-units
services='@SERVICES@'
own=org.hgl-ai.v3
v2=@V2@
config=@CONFIG@
kit=$(pwd -P)
@RETIRE@
# The pair script runs in its own shell scope under our installation lock.
pairs() (
@PAIRS@
)
explain() {
    echo "Target @MACHINE@. Check root, protected input files, installation lock and plan digest."
    echo "Check role IDs, current and boot jobs, overrides, grants and previous journals."
    echo "Require @MINIMUM@ KiB free, @MIN_FILES@ open files and @MIN_PROCESSES@ processes, native SDK and clang."
    echo "Verify installer, helpers, private stages, archives, plists, grant syntax and fixed shares."
    echo "@PLAN@"
    if [ -n "$lane" ]; then
        echo "Operator prerequisite on hub: hgl-ai builder retire $lane, settle its work and supply retired.json."
        echo "Check retired.json for $lane and the PID of $v2 ($olduser UID $olduid). Require a fresh idle heartbeat after retirement."
    fi
    echo "Create or verify $parent and pin this plan."
    if [ -n "$lane" ]; then
        echo "Record original enabled job, disable system/$v2, bootout and verify absent. Leave v2 files in place."
    fi
    echo "Place the reviewed installer and helpers under $parent."
    echo "Create or verify hidden @BUILD@ (@BUILD_UID@), extract build.tar as that user and stage build.toml."
    echo "Create or verify hidden @DEPLOY@ (@DEPLOY_UID@), extract deploy.tar as that user and stage deploy.toml."
    echo "Verify private toolchain, commands, SDK and prompt-free forge read."
    case " $services " in *' bridge '*) echo "Check all three Codex programs as @DEPLOY@." ;; esac
    echo "Lock both stages and check for pending rolls."
    for unit in $services deploy; do
        echo "Prepare $units/$unit and verify its helper, program, private stage and journal."
        if [ "$unit" != deploy ]; then
            echo "Prepare $own.$unit-a and $own.$unit-b with handover and one boot definition."
        fi
    done
    echo "Install reboot helper, release stage locks and grant only the reviewed helper verbs to @DEPLOY@."
    for unit in $services; do echo "Start or verify the selected $unit slot, keep its peer unloaded, verify ready to roll."; done
    echo "Start and verify $own.deploy-agent. Leave hub routing unchanged."
    echo "After drain, undo locally as root with /usr/bin/env -i /bin/sh ./mac.sh --back"
    echo "Stop guard, revoke grant, unload pairs, retain work."
    if [ -n "$lane" ]; then echo "Restore v2 from its pinned plist. After verification on hub: hgl-ai builder resume $lane"; fi
}
explain
if [ "$mode" = --dry-run ]; then
    echo 'DONE: plan only. No checks or changes on the target.'
    exit 0
fi

exists() { [ -e "$1" ] || [ -L "$1" ]; }
no_acl() {
    listing=$(ls -lde "$1")
    [ "$(printf '%s\n' "$listing" | wc -l)" -eq 1 ] || exit 1
}
protected() (
    path=$1
    while [ -n "$path" ]; do
        [ ! -L "$path" ] && [ -d "$path" ] && [ "$(stat -f %u "$path")" = 0 ] || exit 1
        bits=$(stat -f %Lp "$path")
        [ "$((0$bits & 022))" -eq 0 ] || exit 1
        no_acl "$path"
        path=${path%/*}
    done
)
file() {
    [ ! -L "$1" ] && [ -f "$1" ] && [ "$(stat -f '%u %Lp %l' "$1")" = "0 $2 1" ] || exit 1
    no_acl "$1"
}
sum() {
    value=$(shasum -a 256 < "$1")
    printf '%s\n' "${value%% *}"
}
input() {
    case "$1" in install) file "$1" 700 ;; *) file "$1" 600 ;; esac
    [ "$(sum "$1")" = "$2" ] || exit 1
}
absent() {
    if launchctl print "system/$1" >/dev/null; then return 1; else code=$?; fi
    case "$code" in 3|113|125) return 0 ;; *) exit 1 ;; esac
}
override() {
    printf '%s\n' "$overrides" | awk -v label="\"$1\"" '
        $1=="disabled" && $2=="services" && $3=="=" && $4=="{" {start=1}
        $1=="}" {end=1}
        $1==label {
            if (seen++ || $2!="=>") exit 1
            if ($3=="disabled" || $3=="true") v="disabled"
            else if ($3=="enabled" || $3=="false") v="enabled"
            else exit 1
        }
        END {if (!start || !end) exit 1; print v?v:"default"}'
}

step='authority, host and protected paths'
[ "$(id -u)" = 0 ] && [ "$(uname -s)" = Darwin ] && [ "$(uname -m)" = arm64 ] &&
    [ "$(uname -n)" = @MACHINE@ ] && [ "$0" = ./mac.sh ] || exit 1
protected "$kit"
[ "$(stat -f %Lp "$kit")" = 700 ] || exit 1
file mac.sh 700
protected "$daemons"
protected "$rules"
exec 9<"$daemons"
lockf -t 0 9
step='release ownership'
generation=$(sum mac.sh)
owned=no
if exists "$parent"; then
    protected "$parent"
    file "$parent/plan" 600
    [ "$(cat "$parent/plan")" = "$generation" ] || exit 1
    owned=yes
    if exists "$units"; then protected "$units"; fi
    if exists "$parent/install"; then file "$parent/install" 755; fi
fi
step='role identities'
users=$(dscl . -list /Users UniqueID)
printf '%s\n' "$users" | awk '$1=="root" && $2==0 {ok=1} END {exit !ok}'
console=$(stat -f %u /dev/console)
account() (
    user=$1 uid=$2 home=$parent/$3
    [ "$uid" != "$console" ] || exit 1
    found=$(printf '%s\n' "$users" | awk -v name="$user" -v uid="$uid" '
        $1==name || $2==uid {if ($1!=name || $2!=uid || seen++) exit 1}
        END {print seen+0}')
    if [ "$found" = 0 ]; then
        if exists "$home" || id -u "$user" >/dev/null || id -un "$uid" >/dev/null; then exit 1; fi
        exit 0
    fi
    [ "$owned" = yes ] && [ "$(id -u "$user")" = "$uid" ] && [ "$(id -un "$uid")" = "$user" ] &&
        [ "$(id -g "$user")" = 20 ] || exit 1
    groups=$(id -Gn "$user")
    case " $groups " in '  '|*' admin '*|*' wheel '*) exit 1 ;; esac
    record=/Users/$user
    hidden=$(dscl . -read "$record" IsHidden)
    case "$hidden" in 'IsHidden: 1'|'dsAttrTypeNative:IsHidden: 1') ;; *) exit 1 ;; esac
    [ "$(dscl . -read "$record" UserShell)" = 'UserShell: /usr/bin/false' ] &&
        [ "$(dscl . -read "$record" NFSHomeDirectory)" = "NFSHomeDirectory: $home" ] || exit 1
    if exists "$home"; then
        [ ! -L "$home" ] && [ -d "$home" ] && [ "$(stat -f '%u %Lp' "$home")" = "$uid 700" ] || exit 1
        no_acl "$home"
    fi
)
account @BUILD@ @BUILD_UID@ build
account @DEPLOY@ @DEPLOY_UID@ deploy

step='launchd names and overrides'
overrides=$(launchctl print-disabled system)
prepared=no
if exists "$parent/build.staged" && exists "$parent/deploy.staged"; then
    file "$parent/build.staged" 600
    file "$parent/deploy.staged" 600
    prepared=yes
fi
for role in bridge deploy builder tester; do
    absent "$own.$role" && ! exists "$daemons/$own.$role.plist" || exit 1
done
for job in bridge-a bridge-b builder-a builder-b tester-a tester-b deploy-agent; do
    label=$own.$job
    setting=$(override "$label")
    case "$job" in
        deploy-agent) expected=$daemons/$label.plist ;;
        *) expected=$daemons/$label.pair.plist
            if exists "$daemons/$label.plist"; then exit 1; fi ;;
    esac
    case "$job" in *-b) if exists "$expected"; then exit 1; fi ;; esac
    case "$prepared: $services :$job" in
        yes:*' bridge '*:bridge-*|yes:*:builder-*|yes:*:tester-*|yes:*:deploy-agent) ;;
        *) absent "$label" && ! exists "$expected" && [ "$setting" = default ] || exit 1 ;;
    esac
done
if [ "$prepared" = no ]; then
    if exists "$units" || exists "$grant"; then exit 1; fi
fi

step='v2 placement and builder jobs'
set +f
for path in "$daemons"/*.builder.plist "$daemons"/*.builder-next.plist; do
    if exists "$path"; then
        case "${path##*/}" in "$v2.plist"|"$v2-next.plist") ;; *) exit 1 ;; esac
    fi
done
set -f
oldplist=$daemons/$v2.plist
journal=$parent/v2.saved
# Retire only a single known legacy builder. Never infer retirement from
# an absent job, a launchd override, or the state of its bridge.
old_job() {
    oldpid=
    if info=$(launchctl print "system/$v2"); then
        oldpid=$(printf '%s\n' "$info" | awk -v p="$oldplist" -v u="$olduser" -v x="$oldexe" '
            $NF=="{" {depth++; next}
            $1=="}" {depth--; next}
            depth!=1 || $2!="=" {next}
            $1 ~ /^(path|program|username|pid)$/ && seen[$1]++ {exit 1}
            $1=="path" && $3==p {path=1}
            $1=="program" && $3==x {exe=1}
            $1=="username" && $3==u {user=1}
            $1=="pid" && $3 ~ /^[1-9][0-9]*$/ {pid=$3}
            END {if (!(path && exe && user && pid)) exit 1; print pid}')
    else
        case "$?" in 3|113|125) ;; *) exit 1 ;; esac
    fi
}
if [ -n "$lane" ]; then
    [ ! -L "$oldplist" ] && [ -f "$oldplist" ] || exit 1
    bits=$(stat -f %Lp "$oldplist")
    case "$bits" in 600|644) file "$oldplist" "$bits" ;; *) exit 1 ;; esac
    [ "$(sum "$oldplist")" = "$oldsha" ] &&
        [ "$(plutil -extract Label raw -o - "$oldplist")" = "$v2" ] &&
        [ "$(plutil -extract UserName raw -o - "$oldplist")" = "$olduser" ] &&
        [ "$(id -u "$olduser")" = "$olduid" ] &&
        [ "$(id -un "$olduid")" = "$olduser" ] || exit 1
    oldexe=$(plutil -extract ProgramArguments.0 raw -o - "$oldplist")
    case "$oldexe" in /*) ;; *) exit 1 ;; esac
    absent "$v2-next" && ! exists "$daemons/$v2-next.plist" &&
        [ "$(override "$v2-next")" = default ] || exit 1
    old_job
    state=$(override "$v2")
    if exists "$journal"; then
        file "$journal" 600
        [ "$(cat "$journal")" = "$oldsha" ] || exit 1
        case "$state" in
            enabled) [ "$prepared" = no ] || [ "$mode" = --back ] || exit 1 ;;
            disabled) ;;
            *) exit 1 ;;
        esac
    else
        [ "$state" = enabled ] && [ -n "$oldpid" ] || exit 1
    fi
elif [ "$mode" != --back ]; then
    [ -f "$config" ] && [ ! -L "$config" ] || exit 1
fi
if [ "$mode" = --back ]; then
    step='withdraw the fresh pairs after drain'
    if [ "$prepared" = yes ]; then pairs back; fi
    if [ -n "$lane" ] && exists "$journal"; then
        step='restore original builder'
        launchctl enable "system/$v2"
        old_job
        if [ -z "$oldpid" ]; then launchctl bootstrap system "$oldplist" || :; fi
        old_job
        overrides=$(launchctl print-disabled system)
        [ -n "$oldpid" ] && [ "$(override "$v2")" = enabled ] || exit 1
        rm "$journal"
    fi
    echo 'DONE: initial boot jobs and grant removed. Original builder preserved. Routing unchanged.'
    exit 0
fi
step='free space, limits and SDK'
space=$(df -Pk "$library")
free=$(printf '%s\n' "$space" | awk 'NR==2 && $4~/^[0-9]+$/ {print $4}')
[ "$free" -ge @MINIMUM@ ] || exit 1
limit() {
    line=$(launchctl limit "$1")
    soft=$(printf '%s\n' "$line" | awk -v key="$1" '$1==key && NF==3 {print $2}')
    hard=$(printf '%s\n' "$line" | awk -v key="$1" '$1==key && NF==3 {print $3}')
    echo "$1 $soft/$hard, required $2"
    [ "$soft" = unlimited ] || [ "$soft" -ge "$2" ] || exit 1
    [ "$hard" = unlimited ] || [ "$hard" -ge "$2" ] || exit 1
    [ "$(sysctl -n "$3")" -ge "$2" ] || exit 1
}
limit maxfiles @MIN_FILES@ kern.maxfilesperproc
limit maxproc @MIN_PROCESSES@ kern.maxprocperuid
dev=$(xcode-select -p)
[ -x "$dev/usr/bin/clang" ] || exit 1
[ -d "$dev/SDKs/MacOSX.sdk" ] || [ -d "$dev/Platforms/MacOSX.platform/Developer/SDKs/MacOSX.sdk" ] || exit 1
step='reviewed kit and definitions'
@CHECKS@
for program in install helper reboot; do
    if exists "$parent/$program"; then
        file "$parent/$program" 755
        cmp -s "$program" "$parent/$program" || exit 1
    fi
done
pairs definitions
if [ "$prepared" = yes ]; then pairs check; fi
step='fixed shares'
./install install mac-budget build.toml @BUDGET@ < "$config"
if [ -n "$lane" ] && [ -n "$oldpid" ]; then
    step='v2 retirement and settlement'
    file retired.json 600
    ./install install mac-retired "$lane" "$oldpid" < retired.json
fi
if [ "$mode" = --check ]; then
    echo 'DONE: read-only root checks. Role tools, stage and service health require apply.'
    exit 0
fi

step='initialize or resume this plan'
if [ "$owned" = no ]; then
    new=$(mktemp -d "$library/.v3-parent.XXXXXXXX")
    echo "$generation" > "$new/plan"
    chmod 755 "$new"
    mv "$new" "$parent"
    owned=yes
fi
if [ -n "$lane" ]; then
    step='stop retired v2 builder'
    if ! exists "$journal"; then
        new=$(mktemp "$parent/.v2.XXXXXXXX")
        echo "$oldsha" > "$new"
        mv "$new" "$journal"
    fi
    previous=$oldpid
    old_job
    [ "$previous" = "$oldpid" ] || exit 1
    if [ "$state" = enabled ]; then launchctl disable "system/$v2"; fi
    overrides=$(launchctl print-disabled system)
    [ "$(override "$v2")" = disabled ] || exit 1
    if [ -n "$oldpid" ]; then launchctl bootout "system/$v2" || :; fi
    absent "$v2" || exit 1
fi
for program in install helper reboot; do
    if ! exists "$parent/$program"; then
        new=$(mktemp "$parent/.program.XXXXXXXX")
        cp "$program" "$new"
        chmod 755 "$new"
        mv "$new" "$parent/$program"
    fi
done
as_role() (
    uid=$1 home=$parent/$2
    shift 2
    cd /
    sudo -n -H -u "#$uid" /usr/bin/env -i PATH="$PATH" LC_ALL=C HOME="$home" /bin/sh -efu -c '
        umask 077
        cd -P "$HOME"
        [ "$(pwd -P)" = "$HOME" ] || exit 1
        exec "$@"
    ' sh "$@"
)
provision() (
    name=$1 uid=$2 role=$3 home=$parent/$3
    record=/Users/$name
    if ! id -u "$name" >/dev/null; then
        dscl . -create "$record"
        dscl . -create "$record" UserShell /usr/bin/false
        dscl . -create "$record" IsHidden 1
        dscl . -create "$record" NFSHomeDirectory "$home"
        dscl . -create "$record" PrimaryGroupID 20
        dscl . -create "$record" UniqueID "$uid"
    fi
    if ! exists "$home"; then
        new=$(mktemp -d "$parent/.home.XXXXXXXX")
        chown "$uid:20" "$new"
        mv "$new" "$home"
    fi
    users=$(dscl . -list /Users UniqueID)
    account "$name" "$uid" "$role"
    if ! exists "$parent/$role.staged"; then
        as_role "$uid" "$role" /bin/sh -efu -c '
            mkdir -p bin work logs cache credentials
            if [ "$1" = build ]; then
                mkdir -p queue-builder queue-tester cargo toolchain
            else
                mkdir -p queue-deploy queue-bridge logins
            fi
            exec tar -xpf -
        ' sh "$role" < "$role.tar"
        as_role "$uid" "$role" "$parent/install" install stage < "$role.toml" >/dev/null
        : > "$parent/$role.staged"
    fi
    file "$parent/$role.staged" 600
)
step='build role and private stage'
provision @BUILD@ @BUILD_UID@ build
step='deploy role and private stage'
provision @DEPLOY@ @DEPLOY_UID@ deploy
step='native tools and prompt-free forge read'
as_role @BUILD_UID@ build "$parent/install" install mac-build-check >/dev/null
as_role @BUILD_UID@ build /bin/sh -efu -c '
    export PATH="$HOME/.local/bin/v3/bin:$HOME/toolchain/bin:$PATH:$HOME/.local/bin:$HOME/cargo/bin"
    for tool in nats nats-server node git jq cc tar bash sqlite3; do command -v "$tool" >/dev/null; done
    git --version
    git --exec-path
    cc --version
' >/dev/null
case " $services " in
    *' bridge '*)
        step='seat programs'
        as_role @DEPLOY_UID@ deploy /bin/sh -efu -c '
            export PATH="$HOME/.local/bin/v3/bin:$PATH:$HOME/.local/bin:$HOME/.cargo/bin"
            for tool in codex codex-code-mode-host codex-exec-server; do command -v "$tool" >/dev/null; done
        ' ;;
esac
step='install and verify service pairs and deploy guard'
pairs
echo 'DONE: initial pairs and deploy guard installed. Check hub health and effective shares before routing.'
