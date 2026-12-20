#!/usr/bin/env -S -i /bin/sh
# Run by absolute path from the protected staging directory. See README.md.
set -efu
export PATH=/usr/bin:/bin:/usr/sbin:/sbin LC_ALL=C
umask 077
cd /
library=/Library
daemons=$library/LaunchDaemons
stage=${0%/*}
parent=${stage%/*}
profile=$stage/profile
jobs='bridge builder tester deploy'
mode=${1:-}
target=${2:-}
step=invocation
tmp=

finish() {
    rc=$?
    if [ -n "$tmp" ]; then rm -f "$tmp" 2>/dev/null || :; fi
    if [ "$rc" != 0 ]; then echo "failed $step" >&3; fi
    exit "$rc"
}
exec 3>&2
trap finish EXIT
trap 'exit 130' INT TERM HUP

# No child diagnostics or profile values in the installation transcript.
exec </dev/null 2>/dev/null
case "$#:$mode:$target" in
    1:plan:|1:apply:|1:verify:|2:start:bridge|2:start:builder|2:start:tester|2:start:deploy) ;;
    *) exit 1 ;;
esac

absolute() {
    case "$1" in /*) ;; *) exit 1 ;; esac
    case "$1/" in *//*|*/./*|*/../*|*[!a-zA-Z0-9_./-]*) exit 1 ;; esac
}

no_acl() {
    listing=$(ls -lde "$1")
    [ "$(printf '%s\n' "$listing" | wc -l)" -eq 1 ]
}

# macos-account.sh check_home_parent, also for staging and system paths.
protected_dir() (
    dir=$1
    while [ -n "$dir" ]; do
        [ -d "$dir" ] && [ ! -L "$dir" ] && [ "$(stat -f %u "$dir")" = 0 ] || exit 1
        bits=$(stat -f %Lp "$dir")
        [ "$((0$bits & 022))" = 0 ] || exit 1
        no_acl "$dir"
        dir=${dir%/*}
    done
)

# Call only under a checked directory.
protected_file() {
    [ -f "$1" ] && [ ! -L "$1" ] && [ -r "$1" ] &&
        [ "$(stat -f %u "$1")" = 0 ] && [ "$(stat -f %l "$1")" = 1 ] &&
        [ "$(stat -f %Lp "$1")" = "$2" ] || exit 1
    no_acl "$1"
}

step='target and root authority'
[ "$(uname -s)" = Darwin ] && [ "$(id -u)" = 0 ] || exit 1
step='trusted staging directory and profile'
absolute "$0"
[ "$0" = "$parent/bootstrap/bootstrap.sh" ] || exit 1
[ "${parent%/*}" = "$library" ] || exit 1
case "${parent##*/}" in *v3*) ;; *) exit 1 ;; esac
protected_dir "$stage"
[ "$(stat -f %Lp "$parent")" = 755 ] && [ "$(stat -f %Lp "$stage")" = 755 ] || exit 1
protected_file "$0" 755
protected_file "$profile" 600
protected_dir "$daemons"
step='exclusive launchd install lock'
exec 9<"$daemons"
lockf -t 0 9

# Fixed grammar. Never source operator input or accept commands or credentials.
step='profile format'
field() {
    IFS= read -r line <&4
    [ "${line%%=*}" = "$1" ] && [ "$line" != "$1" ] || exit 1
    value=${line#*=}
    case "$value" in ''|*[!a-zA-Z0-9_.:/-]*) exit 1 ;; esac
}
exec 4<"$profile"
field host; host=$value
field seat; seat=$value
field seat_uid; seat_uid=$value
field seat_home; seat_home=$value
field build; build=$value
field build_uid; build_uid=$value
field build_home; build_home=$value
field git_dir; git_dir=$value
field min_free_kib; minimum=$value
field endpoint; endpoint=$value
field multi_host; multi_host=$value
case "$multi_host" in none|builder|tester|both) ;; *) exit 1 ;; esac
if IFS= read -r line <&4 || [ -n "$line" ]; then exit 1; fi
exec 4<&-
printf '%s\n' "$endpoint" | awk -F: '
    NF == 3 && $1 ~ /^(nats|tls)$/ && $2 ~ /^\/\/[a-zA-Z0-9][a-zA-Z0-9.-]*$/ &&
    $3 ~ /^[1-9][0-9]*$/ && $3 <= 65535 { ok=1 }
    END { exit !ok }'
step='expected host'
[ "$(scutil --get LocalHostName)" = "$host" ] || exit 1
step='staged tools'
absolute "$git_dir"
protected_dir "$git_dir"
protected_file "$git_dir/git" 755
protected_dir "$stage/bin"
[ "$(stat -f %Lp "$stage/bin")" = 755 ] || exit 1
step='available space'
case "$minimum" in ''|0*|*[!0-9]*) exit 1 ;; esac
space=$(df -Pk "$parent")
free=$(printf '%s\n' "$space" | awk 'NR==2 && $4 ~ /^[0-9]+$/ { print $4 }')
[ "$free" -ge "$minimum" ] || exit 1
echo 'unchanged target, authority, profile, tools and space'

step='distinct role accounts'
[ "$seat" != "$build" ] && [ "$seat_uid" != "$build_uid" ] &&
    [ "$seat_home" != "$build_home" ] || exit 1
users=$(dscl . -list /Users UniqueID)
console=$(stat -f %u /dev/console)
check_account() (
    name=$1 uid=$2 home=$3
    case "$name" in _*v3*) ;; *) exit 1 ;; esac
    case "$uid" in 4[5-9][0-9]) ;; *) exit 1 ;; esac
    absolute "$home"
    [ "${home%/*}" = "$parent" ] && [ "$uid" != "$console" ] || exit 1
    printf '%s\n' "$users" | awk -v uid="$uid" -v name="$name" '
        $2 == uid || $1 == name { count++; if ($1 == name && $2 == uid) hit=1 }
        END { exit !(count == 1 && hit) }'
    [ "$(id -u "$name")" = "$uid" ] && [ "$(id -un "$uid")" = "$name" ] || exit 1
    groups=$(id -Gn "$name")
    [ -n "$groups" ] || exit 1
    case " $groups " in *" admin "*|*" wheel "*) exit 1 ;; esac
    record=/Users/$name
    [ "$(dscl . -read "$record" UniqueID)" = "UniqueID: $uid" ] &&
        [ "$(dscl . -read "$record" IsHidden)" = 'IsHidden: 1' ] &&
        [ "$(dscl . -read "$record" UserShell)" = 'UserShell: /usr/bin/false' ] &&
        [ "$(dscl . -read "$record" NFSHomeDirectory)" = "NFSHomeDirectory: $home" ] || exit 1
    [ -d "$home" ] && [ ! -L "$home" ] && [ "$(stat -f %u "$home")" = "$uid" ] &&
        [ "$(stat -f %Lp "$home")" = 700 ] || exit 1
    no_acl "$home"
)
step='seat account and home'
check_account "$seat" "$seat_uid" "$seat_home"
echo "unchanged $step"
step='build account and home'
check_account "$build" "$build_uid" "$build_home"
echo "unchanged $step"

# Never create or repair anything in a role-writable tree as root. Drop
# privileges even to inspect children. Only direct children are created.
directories() {
    step="$1 private directories and tools"
    sudo -n -H -u "#$2" /usr/bin/env -i PATH="$PATH" LC_ALL=C /bin/sh -efu -c '
        umask 077
        [ "$(id -u)" = "$2" ] || exit 1
        cd -P "$3"
        [ "$(pwd -P)" = "$3" ] && [ -x "$5/git" ] || exit 1
        dirs="work logs cache credentials"
        if [ "$1" = seat ]; then
            dirs="$dirs logins"
        else
            dirs="$dirs cargo"
            for dir in toolchain toolchain/bin; do
                [ -d "$dir" ] && [ ! -L "$dir" ] && [ "$(stat -f %u "$dir")" = "$2" ] &&
                    [ "$(stat -f %Lp "$dir")" = 700 ] || exit 1
            done
            for tool in toolchain/bin/cargo toolchain/bin/rustc; do
                [ -f "$tool" ] && [ ! -L "$tool" ] && [ -x "$tool" ] &&
                    [ "$(stat -f %u "$tool")" = "$2" ] || exit 1
            done
        fi
        for dir in $dirs; do
            [ ! -L "$dir" ] || exit 1
            result=unchanged
            if [ ! -e "$dir" ]; then
                case "$4" in
                    check) continue ;;
                    plan) echo "pending $1 $dir"; continue ;;
                    apply) mkdir -m 700 "$dir"; result=changed ;;
                    *) exit 1 ;;
                esac
            fi
            [ -d "$dir" ] && [ "$(stat -f %u "$dir")" = "$2" ] &&
                [ "$(stat -f %Lp "$dir")" = 700 ] || exit 1
            listing=$(ls -lde "$dir")
            [ "$(printf "%s\n" "$listing" | wc -l)" -eq 1 ] || exit 1
            if [ "$4" != check ]; then echo "$result $1 $dir"; fi
        done
    ' sh "$1" "$2" "$3" "$4" "$git_dir"
}

# All substitutions have passed the restricted profile grammar.
render() {
    printf '%s\n' "<?xml version=\"1.0\" encoding=\"UTF-8\"?>
<plist version=\"1.0\"><dict>
  <key>Label</key><string>$label</string>
  <key>UserName</key><string>$role</string>
  <key>Umask</key><integer>63</integer>
  $session
  <key>ProgramArguments</key><array><string>$program</string></array>
  <key>EnvironmentVariables</key><dict>
    <key>HOME</key><string>$home</string>
    <key>PATH</key><string>$path</string>
    <key>HGL_V3_ENDPOINT</key><string>$endpoint</string>
    $cargo
  </dict>
  <key>Disabled</key><true/>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict>
</dict></plist>"
}

# From macos-launchd.sh. A failed inspection is not evidence of absence.
loaded() {
    if info=$(launchctl print "system/$label"); then
        [ -f "$plist" ] || exit 1
        printf '%s\n' "$info" | awk -v path="$plist" -v exe="$program" -v user="$role" '
            $1=="path" && $3==path { p=1 }
            $1=="program" && $3==exe { e=1 }
            $1=="username" && $3==user { u=1 }
            END { exit !(p && e && u) }' || exit 1
        return 0
    else
        status=$?
    fi
    case "$status" in 3|113|125) return 1 ;; *) exit 1 ;; esac
}

job_state() {
    step="$job program"
    label=org.hgl-ai.v3.$job
    program=$stage/bin/$job
    plist=$daemons/$label.plist
    role=$seat home=$seat_home path=$git_dir:$PATH cargo= session= held=no
    case "$job" in
        bridge) session='<key>SessionCreate</key><true/>' ;;
        builder|tester)
            # The initial profile runs these singletons on Linux (#2544).
            case "$multi_host" in both|"$job") ;; *) held=yes ;; esac
            role=$build home=$build_home
            path=$home/toolchain/bin:$path
            cargo="<key>CARGO_HOME</key><string>$home/cargo</string>" ;;
    esac
    available=no
    if [ -e "$program" ] || [ -L "$program" ]; then
        protected_file "$program" 755
        [ -s "$program" ] || exit 1
        available=yes
    fi
    step="$job launchd definition or label conflict"
    installed=no
    if [ -e "$plist" ] || [ -L "$plist" ]; then
        protected_file "$plist" 600
        render | cmp -s - "$plist"
        installed=yes
    fi
    active=no
    if loaded; then
        [ "$available" = yes ] || exit 1
        active=yes
    fi
    if [ "$held" = yes ]; then
        step="$job requires multi-host support"
        [ "$active" = no ] && [ "$target" != "$job" ] || exit 1
    fi
}

install_job() {
    if [ "$installed" = yes ]; then
        echo "unchanged $job definition"
    elif [ "$mode" = apply ]; then
        step="$job publish"
        tmp=$(mktemp "$daemons/.v3.XXXXXXXX")
        render >"$tmp"
        plutil -lint "$tmp" >/dev/null
        launchctl disable "system/$label"
        mv "$tmp" "$plist"
        tmp=
        echo "changed $job definition"
    else
        echo "pending $job definition"
    fi
    if [ "$active" = yes ]; then
        echo "unchanged $job loaded"
    elif [ "$held" = yes ]; then
        echo "pending $job multi-host support"
    elif [ "$available" = no ]; then
        echo "pending $job program"
    elif [ "$target" = "$job" ]; then
        step="$job start"
        launchctl enable "system/$label"
        # A lost bootstrap reply can still leave the intended daemon loaded.
        launchctl bootstrap system "$plist" || :
        loaded || exit 1
        echo "changed $job loaded"
    else
        echo "pending $job start"
    fi
}

# Complete both sides of preflight before the first mkdir or launchctl change.
directories seat "$seat_uid" "$seat_home" check
directories build "$build_uid" "$build_home" check
for job in $jobs; do
    job_state
    case "$mode" in
        verify|start) [ "$installed" = yes ] || exit 1 ;;
    esac
    if [ "$job" = "$target" ] && [ "$available" = no ]; then exit 1; fi
done
directories seat "$seat_uid" "$seat_home" "$mode"
directories build "$build_uid" "$build_home" "$mode"
for job in $jobs; do
    job_state
    install_job
done
echo 'pending automatic rolls require a native deploy helper'
