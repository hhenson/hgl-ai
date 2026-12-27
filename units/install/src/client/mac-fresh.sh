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
case "$mode" in --check|--apply|--back) ;; *) exit 1 ;; esac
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
echo 'Checks: authority, host, locked paths, release, identities, jobs, v2, space, limits, SDK, kit, grants and worker budgets.'
echo 'Apply: provision roles, stage privately, check tools and forge, install pairs and verify. Back: withdraw grants and boot jobs after drain.'

text() {
    case "$1" in
@FILES@
    *) exit 1 ;;
    esac
}
program() {
    case "$1" in
@PROGRAMS@
    *) exit 1 ;;
    esac
}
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
matches() {
    file "$2" "$3"
    text "$1" | cmp -s - "$2" || exit 1
}
absent() {
    if launchctl print "system/$1" >/dev/null; then return 1; else code=$?; fi
    case "$code" in 3|113|125) return 0 ;; *) exit 1 ;; esac
}
# The file at boot and the definition already loaded can disagree. Never
# unload or adopt a job that came from another definition, login or program.
inspect() {
    if info=$(launchctl print "system/$1"); then
        case "$1" in
            "$own.deploy-agent") user=@DEPLOY@ exe=$units/deploy/hgl-ai-deploy ;;
            "$own.bridge-a") user=@DEPLOY@ exe=$units/bridge/bin/bridge ;;
            "$own.builder-a") user=@BUILD@ exe=$units/builder/bin/builder ;;
            "$own.tester-a") user=@BUILD@ exe=$units/tester/bin/tester ;;
            *) exit 1 ;;
        esac
        pid=$(printf '%s\n' "$info" | awk -v path="$2" -v exe="$exe" -v user="$user" '
            $NF=="{" {depth++; next}
            $1=="}" {depth--; next}
            depth!=1 || $2!="=" {next}
            seen[$1]++ {next}
            $1=="path" && $3==path {p=1}
            $1=="program" && $3==exe {e=1}
            $1=="username" && $3==user {u=1}
            $1=="pid" && $3 ~ /^[1-9][0-9]*$/ {pid=$3}
            END {if (!(p && e && u)) exit 1; print pid}')
        loaded=yes
    else
        case "$?" in 3|113|125) loaded=no pid= ;; *) exit 1 ;; esac
    fi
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
if exists "$grant"; then
    [ "$owned" = yes ] || exit 1
    matches rules "$grant" 440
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
        [ "$mode" != --back ] || exit 1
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
for role in bridge deploy builder tester; do
    absent "$own.$role" && ! exists "$daemons/$own.$role.plist" || exit 1
done
for role in bridge builder tester; do
    for slot in a b; do
        label=$own.$role-$slot
        setting=$(override "$label")
        [ "$setting" = default ] && ! exists "$daemons/$label.plist" || exit 1
        boot=$daemons/$own.$role-a.pair.plist
        if [ "$slot" = b ]; then
            absent "$label" && ! exists "$daemons/$label.pair.plist" || exit 1
        elif exists "$boot"; then
            [ "$owned" = yes ] || exit 1
            matches "$role/a.plist" "$boot" 644
            inspect "$label" "$boot"
        else
            absent "$label" || exit 1
        fi
    done
done
guard=$daemons/$own.deploy-agent.plist
setting=$(override "$own.deploy-agent")
[ "$setting" = default ] || exit 1
if exists "$guard"; then
    [ "$owned" = yes ] || exit 1
    matches guard "$guard" 644
    inspect "$own.deploy-agent" "$guard"
else
    absent "$own.deploy-agent" || exit 1
fi

step='protected unit state'
for unit in $services deploy; do
    dir=$units/$unit
    if exists "$dir"; then
        protected "$dir"
        protected "$dir/private"
        protected "$dir/bin"
        file "$dir/hgl-ai-deploy" 755
        program "$unit"
        file "$dir/bin/$unit" 755
        [ "$(sum "$dir/bin/$unit")" = "$hash" ] || exit 1
        matches "$unit/profile" "$dir/profile" 644
        if [ "$unit" != deploy ]; then
            file "$dir/private/slot" 600
            [ "$(cat "$dir/private/slot")" = a ] || exit 1
            for part in labels service-user a.plist b.plist; do matches "$unit/$part" "$dir/$part" 644; done
        fi
    fi
done
if [ "$mode" = --back ]; then
    step='backout of this bootstrap after external drain'
    [ "$owned" = yes ] || exit 1
    for item in deploy-agent $services; do
        case "$item" in
            deploy-agent) label=$own.deploy-agent boot=$guard ;;
            *) label=$own.$item-a boot=$daemons/$label.pair.plist ;;
        esac
        if exists "$boot"; then
            inspect "$label" "$boot"
            if [ "$loaded" = yes ]; then launchctl bootout "system/$label" || :; fi
            absent "$label" || exit 1
            rm "$boot"
        fi
    done
    if exists "$grant"; then rm "$grant"; fi
    echo 'DONE: initial boot jobs and grant removed. Roles, work and journals retained. Routing unchanged.'
    exit 0
fi
step='v2 placement and builder jobs'
set +f
for path in "$daemons"/*.builder.plist "$daemons"/*.builder-next.plist; do
    if exists "$path"; then
        case "${path##*/}" in "$v2.plist"|"$v2-next.plist") ;; *) exit 1 ;; esac
    fi
done
set -f
if [ "$config" = /dev/null ]; then
    for label in "$v2" "$v2-next"; do
        absent "$label" || exit 1
        if exists "$daemons/$label.plist"; then
            setting=$(override "$label")
            [ "$setting" = disabled ] || exit 1
        fi
    done
    echo 'Requires external v2 retirement and settlement. Local builder jobs absent.'
else
    [ -f "$config" ] && [ ! -L "$config" ] || exit 1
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
if exists "$parent/install"; then cmp -s install "$parent/install" || exit 1; fi
for unit in $services deploy; do
    if exists "$units/$unit"; then
        cmp -s helper "$units/$unit/hgl-ai-deploy" || exit 1
        if [ "$unit" = deploy ]; then
            file "$units/deploy/hgl-ai-reboot" 755
            cmp -s reboot "$units/deploy/hgl-ai-reboot" || exit 1
        fi
    fi
done
text rules | visudo -cf - >/dev/null
for unit in $services; do
    for slot in a b; do text "$unit/$slot.plist" | plutil -lint - >/dev/null; done
done
text guard | plutil -lint - >/dev/null
step='fixed shares'
./install install mac-budget build.toml @BUDGET@ < "$config"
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
if ! exists "$units"; then mkdir -m 755 "$units"; fi
if ! exists "$parent/install"; then
    cp install "$parent/.installer"
    chmod 755 "$parent/.installer"
    mv "$parent/.installer" "$parent/install"
fi
cmp -s install "$parent/install" || exit 1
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
step='protected pairs and journals'
for unit in $services deploy; do
    dir=$units/$unit
    program "$unit"
    if ! exists "$dir"; then
        new=$(mktemp -d "$units/.new.XXXXXXXX")
        mkdir "$new/bin" "$new/stage" "$new/private" "$new/private/a" "$new/private/a/new"
        chmod 755 "$new" "$new/bin"
        cp helper "$new/hgl-ai-deploy"
        case "$unit" in
            builder|tester) as_role @BUILD_UID@ build /bin/cat "services/bin/$unit" > "$new/bin/$unit" ;;
            *) as_role @DEPLOY_UID@ deploy /bin/cat "services/bin/$unit" > "$new/bin/$unit" ;;
        esac
        [ "$(sum "$new/bin/$unit")" = "$hash" ] || exit 1
        cp "$new/bin/$unit" "$new/private/a/new/$unit"
        chmod 755 "$new/hgl-ai-deploy" "$new/bin/$unit" "$new/private/a/new/$unit"
        if [ "$unit" = deploy ]; then
            parts=profile
            cp reboot "$new/hgl-ai-reboot"
            chmod 755 "$new/hgl-ai-reboot"
        else
            parts='profile labels service-user a.plist b.plist'
            echo a > "$new/private/slot"
        fi
        for part in $parts; do
            text "$unit/$part" > "$new/$part"
            chmod 644 "$new/$part"
        done
        text "$unit/digests" > "$new/private/a/new/digests"
        echo "bootstrap $release over none" > "$new/private/a/journal"
        echo complete > "$new/private/a/phase"
        ln -s a "$new/private/live"
        chown @DEPLOY_UID@ "$new/stage"
        sync
        mv "$new" "$dir"
    fi
    cmp -s helper "$dir/hgl-ai-deploy" || exit 1
    if [ "$unit" = deploy ]; then
        file "$dir/hgl-ai-reboot" 755
        cmp -s reboot "$dir/hgl-ai-reboot" || exit 1
    fi
    said=$("$dir/hgl-ai-deploy" status)
    case "$said" in 'installed '*) ;; *) exit 1 ;; esac
done

publish() (
    if exists "$2"; then matches "$1" "$2" "$3"; exit 0; fi
    new=$(mktemp "${2%/*}/.v3.XXXXXXXX")
    text "$1" > "$new"
    chmod "$3" "$new"
    mv "$new" "$2"
)
start() (
    publish "$1" "$2" 644
    inspect "$3" "$2"
    if [ "$loaded" = no ]; then
        launchctl bootstrap system "$2" || :
    elif [ -z "$pid" ]; then
        launchctl kickstart "system/$3" || :
    fi
    inspect "$3" "$2"
    [ -n "$pid" ] || exit 1
    "$units/$4/hgl-ai-deploy" verify >/dev/null
)
step='fixed helper grant'
publish rules "$grant" 440
for unit in $services; do
    step="start and verify $unit"
    start "$unit/a.plist" "$daemons/$own.$unit-a.pair.plist" "$own.$unit-a" "$unit"
done
step='deploy guard'
start guard "$guard" "$own.deploy-agent" deploy
echo 'DONE: initial pairs and deploy guard installed. Check hub health and effective shares before routing.'
