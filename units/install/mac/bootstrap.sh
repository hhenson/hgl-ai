#!/usr/bin/env -S -i /bin/sh
# Run by absolute path from the protected staging directory. See README.md.
set -efu
export PATH=/usr/bin:/bin:/usr/sbin:/sbin LC_ALL=C
umask 077
cd /
library=/Library
daemons=$library/LaunchDaemons
stage=${0%/*}
profile=$stage/profile
jobs='bridge builder tester deploy'
mode=${1:-}
step=invocation
tmp=

finish() {
    rc=$?
    if [ -n "$tmp" ]; then rm -rf "$tmp" 2>/dev/null || :; fi
    if [ "$rc" != 0 ]; then echo "failed $step" >&3; fi
    exit "$rc"
}
exec 3>&2
trap finish EXIT
trap 'exit 130' INT TERM HUP

# No child diagnostics or profile values in the installation transcript.
exec </dev/null 2>/dev/null
case "$#:$mode" in
    1:plan|1:apply|1:verify) ;;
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
[ "$0" = "$stage/bootstrap.sh" ] || exit 1
protected_dir "$stage"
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
field seat_gid; seat_gid=$value
field seat_home; seat_home=$value
field build; build=$value
field build_uid; build_uid=$value
field build_gid; build_gid=$value
field build_home; build_home=$value
field git_dir; git_dir=$value
field min_free_kib; minimum=$value
field endpoint; endpoint=$value
if IFS= read -r line <&4 || [ -n "$line" ]; then exit 1; fi
exec 4<&-
printf '%s\n' "$endpoint" | awk -F: '
    NF == 3 && $1 ~ /^(nats|tls)$/ && $2 ~ /^\/\/[a-zA-Z0-9][a-zA-Z0-9.-]*$/ &&
    $3 ~ /^[1-9][0-9]*$/ && $3 <= 65535 { ok=1 }
    END { exit !ok }'
step='expected host'
[ "$(scutil --get LocalHostName)" = "$host" ] || exit 1
step='Git directory path'
absolute "$git_dir"
step='trusted home parent'
absolute "$seat_home"
parent=${seat_home%/*}
[ "${parent%/*}" = "$library" ] || exit 1
case "${parent##*/}" in *v3*) ;; *) exit 1 ;; esac
protected_dir "$parent"
[ "$(stat -f %Lp "$parent")" = 755 ] || exit 1
step='available space'
case "$minimum" in ''|0*|*[!0-9]*) exit 1 ;; esac
space=$(df -Pk "$parent")
free=$(printf '%s\n' "$space" | awk 'NR==2 && $4 ~ /^[0-9]+$/ { print $4 }')
[ "$free" -ge "$minimum" ] || exit 1
echo 'unchanged target, authority, profile and space'

step='distinct role accounts'
[ "$seat" != "$build" ] && [ "$seat_uid" != "$build_uid" ] &&
    [ "$seat_home" != "$build_home" ] || exit 1
users=$(dscl . -list /Users UniqueID)
console=$(stat -f %u /dev/console)
check_account() (
    name=$1 uid=$2 home=$3 gid=$4
    case "$name" in _*v3*) ;; *) exit 1 ;; esac
    case "$uid" in 4[5-9][0-9]) ;; *) exit 1 ;; esac
    case "$gid" in 0*|*[!0-9]*) exit 1 ;; esac
    absolute "$home"
    [ "${home%/*}" = "$parent" ] && [ "$uid" != "$console" ] || exit 1
    printf '%s\n' "$users" | awk -v uid="$uid" -v name="$name" '
        $2 == uid || $1 == name { count++; if ($1 == name && $2 == uid) hit=1 }
        END { exit !(count == 1 && hit) }'
    [ "$(id -u "$name")" = "$uid" ] && [ "$(id -un "$uid")" = "$name" ] || exit 1
    [ "$(id -g "$name")" = "$gid" ] || exit 1
    groups=$(id -Gn "$name")
    [ -n "$groups" ] || exit 1
    case " $groups " in *" admin "*|*" wheel "*) exit 1 ;; esac
    record=/Users/$name
    # Preserve trailing newlines, then strip at most one line terminator.
    hidden=$(dscl . -read "$record" IsHidden && printf .) || exit 1
    hidden=${hidden%.}
    newline='
'
    case "${hidden%"$newline"}" in
        'IsHidden: 1'|'dsAttrTypeNative:IsHidden: 1') ;;
        *) exit 1 ;;
    esac
    [ "$(dscl . -read "$record" UniqueID)" = "UniqueID: $uid" ] &&
        [ "$(dscl . -read "$record" PrimaryGroupID)" = "PrimaryGroupID: $gid" ] &&
        [ "$(dscl . -read "$record" UserShell)" = 'UserShell: /usr/bin/false' ] &&
        [ "$(dscl . -read "$record" NFSHomeDirectory)" = "NFSHomeDirectory: $home" ] || exit 1
    [ -d "$home" ] && [ ! -L "$home" ] && [ "$(stat -f %u "$home")" = "$uid" ] &&
        [ "$(stat -f %Lp "$home")" = 700 ] || exit 1
    no_acl "$home"
)
step='seat account and home'
check_account "$seat" "$seat_uid" "$seat_home" "$seat_gid"
echo "unchanged $step"
step='build account and home'
check_account "$build" "$build_uid" "$build_home" "$build_gid"
echo "unchanged $step"

# Check link parents before following the next link. A final realpath alone
# loses intermediate directories where one role could redirect the other.
check_git_path() {
    step="$1 Git path"
    sudo -n -H -u "#$2" /usr/bin/env -i PATH="$PATH" LC_ALL=C /bin/sh -efu -c '
        [ "$(id -u)" = "$1" ] || exit 1
        root=/
        base=${root%/}
        rest=${3#"$root"}/git
        links=0
        while [ -n "$rest" ]; do
            part=${rest%%/*}
            case "$rest" in */*) rest=${rest#*/} ;; *) rest= ;; esac
            case "$part" in
                ""|.) continue ;;
                ..)
                    [ "$base" != "${root%/}" ] || exit 1
                    base=${base%/*}
                    continue ;;
            esac
            entry=$base/$part
            owner=$(stat -f %u "$entry") || exit 1
            case "$owner" in ""|*[!0-9]*|0?*|"$1"|"$2") exit 1 ;; esac
            if [ -L "$entry" ]; then
                links=$((links + 1))
                [ "$links" -le 32 ] || exit 1
                # Preserve trailing newlines so the path grammar rejects them.
                target=$(readlink -n "$entry" && printf .) || exit 1
                target=${target%.}
                case "$target" in ""|*[!a-zA-Z0-9_./@+-]*) exit 1 ;; esac
                case "$target" in
                    "$root"*) base=${root%/}; target=${target#"$root"} ;;
                    /*) exit 1 ;;
                esac
                rest=$target${rest:+/$rest}
                continue
            fi
            /bin/test ! -w "$entry"
            /bin/test -x "$entry"
            if [ -n "$rest" ]; then [ -d "$entry" ] || exit 1; fi
            base=$entry
        done
        [ -f "$base" ] && [ -r "$base" ] && [ "$base" -ef "$3/git" ] || exit 1
    ' sh "$2" "$3" "$git_dir"
}

# Never create or repair anything in a role-writable tree as root. Drop
# privileges even to inspect children. Only direct children are created.
directories() {
    step="$1 private directories and tools"
    sudo -n -H -u "#$2" /usr/bin/env -i PATH="$PATH" LC_ALL=C /bin/sh -efu -c '
        umask 077
        [ "$(id -u)" = "$2" ] || exit 1
        cd -P "$3"
        [ "$(pwd -P)" = "$3" ] || exit 1
        if [ "$4" = check ]; then
            HOME="$3" GIT_TERMINAL_PROMPT=0 "$5/git" --version >/dev/null 2>&1 || exit 1
        fi
        dirs="work logs cache credentials bin"
        if [ "$1" = seat ]; then
            dirs="$dirs logins queue-bridge queue-deploy"
        else
            dirs="$dirs cargo queue-builder queue-tester"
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
            case "$dir" in
                queue-*)
                    contents=$(ls -A "$dir")
                    if [ -n "$contents" ]; then
                        [ "$contents" = ready ] && [ -f "$dir/ready" ] && [ ! -L "$dir/ready" ] || exit 1
                        case " $6 " in *" ${dir#queue-} "*) ;; *) exit 1 ;; esac
                    elif [ "$4" != check ]; then
                        echo "pending ${dir#queue-} activation"
                    fi ;;
            esac
            if [ "$4" != check ]; then echo "$result $1 $dir"; fi
        done
    ' sh "$1" "$2" "$3" "$4" "$git_dir" "$registered"
}

# The role queues the request. launchd invokes the same protected launcher
# as UserName. Neither path accepts program names or commands from the caller.
launcher() {
    printf '%s\n' '#!/bin/sh -p' 'set -efu' 'umask 077' \
        "export PATH=$PATH LC_ALL=C" "uid=$uid" "home=$home" "job=$job" \
        "service_path=$path" '
[ "$(id -u)" = "$uid" ] || exit 1
cd -P "$home"
[ "$(pwd -P)" = "$home" ] || exit 1
queue=queue-$job
for dir in "$queue" bin; do
    [ -d "$dir" ] && [ ! -L "$dir" ] && [ "$(stat -f %u "$dir")" = "$uid" ] &&
        [ "$(stat -f %Lp "$dir")" = 700 ] || exit 1
done
exe=bin/$job
[ -f "$exe" ] && [ -s "$exe" ] && [ ! -L "$exe" ] && [ -x "$exe" ] &&
    [ "$(stat -f %u "$exe")" = "$uid" ] && [ "$(stat -f %Lp "$exe")" = 700 ] &&
    [ "$(stat -f %l "$exe")" = 1 ] || { echo "failed $job program" >&2; exit 1; }
[ "$#" = 1 ] || exit 1
marker=$queue/ready
[ ! -L "$marker" ] || exit 1
case "$1:$job" in
    run:*)
        [ -f "$marker" ] || exit 1
        export PATH="$service_path" HOME="$home"
        exec "$home/$exe" ;;
    start:bridge|start:deploy|start-multi-host:builder|start-multi-host:tester)
        if [ -f "$marker" ]; then
            echo "unchanged $job requested"
        else
            [ ! -e "$marker" ] || exit 1
            (set -C; : > "$marker")
            echo "changed $job requested"
        fi ;;
    *) exit 1 ;;
esac'
}

# All substitutions have passed the restricted profile grammar.
render() {
    printf '%s\n' "<?xml version=\"1.0\" encoding=\"UTF-8\"?>
<plist version=\"1.0\"><dict>
  <key>Label</key><string>$label</string>
  <key>UserName</key><string>$role</string>
  <key>Umask</key><integer>63</integer>
  $session
  <key>ProgramArguments</key><array><string>$program</string><string>run</string></array>
  <key>EnvironmentVariables</key><dict>
    <key>HOME</key><string>$home</string>
    <key>PATH</key><string>$PATH</string>
    <key>HGL_V3_ENDPOINT</key><string>$endpoint</string>
    $cargo
  </dict>
  <key>QueueDirectories</key><array><string>$home/queue-$job</string></array>
</dict></plist>"
}

# From macos-launchd.sh. A failed inspection is not evidence of absence.
loaded() {
    if info=$(launchctl print "system/$label"); then
        [ -f "$plist" ] || exit 1
        state=$(printf '%s\n' "$info" | awk -v path="$plist" -v exe="$program" -v user="$role" '
            $1=="path" && $3==path { p=1 }
            $1=="program" && $3==exe { e=1 }
            $1=="username" && $3==user { u=1 }
            $1=="state" && !seen { seen=1; stopped=($3=="not" && $4=="running") }
            $1=="pid" && $3+0>0 { pid=1 }
            END {
                if (!(p && e && u && seen)) exit 1
                print ((stopped && !pid) ? "dormant" : "active")
            }') || exit 1
        # Removing a request does not stop a running process. Inspect the
        # role-owned queue as its user, including on a post-bootstrap read.
        if [ "$state" = active ]; then
            step="$job active without a valid request"
            sudo -n -H -u "#$uid" /usr/bin/env -i PATH="$PATH" LC_ALL=C /bin/sh -efu -c '
                [ "$(id -u)" = "$1" ] && [ ! -L "$2" ] &&
                    [ -f "$2/ready" ] && [ ! -L "$2/ready" ]
            ' sh "$uid" "$home/queue-$job" || exit 1
        fi
        return 0
    else
        status=$?
    fi
    case "$status" in 3|113|125) return 1 ;; *) exit 1 ;; esac
}

# A loaded service can still be disabled for the next boot.
boot_override() {
    step="$job launchd boot override"
    overrides=$(launchctl print-disabled system)
    disabled=$(printf '%s\n' "$overrides" | awk -v label="$label" '
        $1=="disabled" && $2=="services" && $3=="=" && $4=="{" { header=1 }
        $1=="}" { end=1 }
        $1=="\"" label "\"" {
            if (seen++ || $2!="=>") exit 1
            if ($3=="disabled" || $3=="true") off=1
            else if ($3!="enabled" && $3!="false") exit 1
        }
        END {
            if (!(header && end)) exit 1
            print (off ? "yes" : "no")
        }')
}

job_state() {
    step="$job program"
    label=org.hgl-ai.v3.$job
    program=$parent/launch-$job
    plist=$daemons/$label.plist
    role=$seat uid=$seat_uid home=$seat_home path=$git_dir:$PATH cargo= session=
    case "$job" in
        bridge) session='<key>SessionCreate</key><true/>' ;;
        builder|tester)
            role=$build uid=$build_uid home=$build_home
            path=$home/toolchain/bin:$path
            cargo="<key>CARGO_HOME</key><string>$home/cargo</string>" ;;
    esac
    available=no
    if [ -e "$program" ] || [ -L "$program" ]; then
        protected_file "$program" 755
        launcher | cmp -s - "$program"
        available=yes
    fi
    step="$job launchd definition or label conflict"
    installed=no
    if [ -e "$plist" ] || [ -L "$plist" ]; then
        protected_file "$plist" 600
        [ "$available" = yes ] || exit 1
        render | cmp -s - "$plist"
        installed=yes
    fi
    active=no
    if loaded; then
        [ "$available" = yes ] || exit 1
        active=yes
    fi
    boot_override
    if [ "$mode" = verify ]; then
        [ "$disabled" = no ] || exit 1
        step="$job registration"
        [ "$available" = yes ] && [ "$installed" = yes ] && [ "$active" = yes ] || exit 1
    fi
}

install_job() {
    if [ "$available" = yes ]; then
        echo "unchanged $job launcher"
    elif [ "$mode" = apply ]; then
        step="$job launcher"
        tmp=$(mktemp "$parent/.v3.XXXXXXXX")
        launcher >"$tmp"
        /bin/sh -n "$tmp"
        chmod 755 "$tmp"
        mv "$tmp" "$program"
        tmp=
        echo "changed $job launcher"
    else
        echo "pending $job launcher"
    fi
    if [ "$installed" = yes ]; then
        echo "unchanged $job definition"
    elif [ "$mode" = apply ]; then
        step="$job publish"
        tmp=$(mktemp "$daemons/.v3.XXXXXXXX")
        render >"$tmp"
        plutil -lint "$tmp" >/dev/null
        mv "$tmp" "$plist"
        tmp=
        echo "changed $job definition"
    else
        echo "pending $job definition"
    fi
    if [ "$mode" = apply ] && { [ "$disabled" = yes ] || [ "$active" = no ]; }; then
        step="$job enable"
        launchctl enable "system/$label"
        boot_override
        [ "$disabled" = no ] || exit 1
        echo "changed $job enabled"
    elif [ "$disabled" = yes ]; then
        echo "pending $job enable"
    fi
    if [ "$active" = yes ]; then
        echo "unchanged $job registered"
    elif [ "$mode" = apply ]; then
        step="$job register"
        # A lost bootstrap reply can still leave the intended daemon loaded.
        launchctl bootstrap system "$plist" || :
        loaded || exit 1
        echo "changed $job registered"
    else
        echo "pending $job registration"
    fi
}

check_shares() {
    step='cap shares directory'
    shares_present=no
    if [ -e "$shares" ] || [ -L "$shares" ]; then
        [ -d "$shares" ] && [ ! -L "$shares" ] &&
            [ "$(stat -f %u "$shares")" = 0 ] &&
            [ "$(stat -f %g "$shares")" = "$shares_gid" ] &&
            [ "$(stat -f %Lp "$shares")" = "$shares_mode" ] || exit 1
        no_acl "$shares"
        shares_present=yes
    elif [ "$mode" = verify ]; then
        exit 1
    fi
}

install_shares() {
    if [ "$shares_present" = yes ]; then
        echo 'unchanged cap shares'
    elif [ "$mode" = apply ]; then
        step='cap shares directory'
        tmp=$(mktemp -d "$parent/.v3-shares.XXXXXXXX")
        chown "0:$shares_gid" "$tmp"
        chmod "$shares_mode" "$tmp"
        mv "$tmp" "$shares"
        tmp=
        check_shares
        [ "$shares_present" = yes ] || exit 1
        echo 'changed cap shares'
    else
        echo 'pending cap shares'
    fi
}

# Only jobs already registered here may have a previous activation request.
shares=$parent/cap-shares
if [ "$seat_gid" = "$build_gid" ]; then
    shares_gid=$seat_gid shares_mode=1770
else
    shares_gid=0 shares_mode=1777
fi
registered=
for job in $jobs; do
    job_state
    if [ "$active" = yes ]; then registered="$registered $job"; fi
done
check_shares
check_git_path seat "$seat_uid" "$build_uid"
check_git_path build "$build_uid" "$seat_uid"
directories seat "$seat_uid" "$seat_home" check
directories build "$build_uid" "$build_home" check
directories seat "$seat_uid" "$seat_home" "$mode"
directories build "$build_uid" "$build_home" "$mode"
install_shares
for job in $jobs; do
    job_state
    install_job
done
echo 'pending automatic rolls require a native deploy helper'
