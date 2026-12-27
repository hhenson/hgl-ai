#!/bin/sh
# Read-only first pass, before a profile or either role exists (#6159).
set -eu
export PATH=/usr/bin:/bin:/usr/sbin:/sbin LC_ALL=C
exec </dev/null 2>/dev/null
library=/Library
daemons=$library/LaunchDaemons
own=org.hgl-ai.v3
step=invocation
trap 'rc=$?; if [ "$rc" != 0 ]; then echo "STOPPED at $step"; fi' EXIT
trap 'exit 130' HUP INT TERM
[ "$#" = 1 ] && [ "$1" = --check ] || exit 2
echo 'Read only: system, space, limits, role IDs, launch jobs, tools and SDK.'
step=macOS
[ "$(uname -s)" = Darwin ] || exit 1

# No command diagnostics, environment, paths, account names or plist text in the report.
number() {
    value=$("$@") || value=
    case "$value" in ''|*[!0-9]*) echo unknown ;; *) echo "$value" ;; esac
}
version() {
    value=$("$@") || value=
    case "$value" in ''|*[!0-9.]*|.*|*..*|*.) echo unknown ;; *) echo "$value" ;; esac
}
limit() {
    line=$(launchctl limit "$1") || line=
    printf '%s\n' "$line" | awk -v key="$1" '
        $1 == key && NF == 3 && $2 ~ /^([0-9]+|unlimited)$/ && $3 ~ /^([0-9]+|unlimited)$/ {
            result=$2 "/" $3
        }
        END {print result ? result : "unknown"}'
}
arch=$(uname -m)
case "$arch" in arm64|x86_64) ;; *) arch=unknown ;; esac
echo "macOS=$(version sw_vers -productVersion) arch=$arch cpus=$(number sysctl -n hw.ncpu) ram_bytes=$(number sysctl -n hw.memsize)"
step='disk and limits'
for dir in "$library" "$daemons"; do
    mode=$(stat -f '%u/%Lp' "$dir") || mode=
    case "$mode" in ''|*[!0-9/]*) mode=unknown ;; esac
    echo "${dir##*/} owner/mode=$mode"
done
disk=$(df -Pk "$library") || disk=
free=$(printf '%s\n' "$disk" | awk 'NR==2 && $4 ~ /^[0-9]+$/ {print $4}')
echo "free_KiB=${free:-unknown} maxfiles=$(limit maxfiles) maxproc=$(limit maxproc) (soft/hard)"
echo "maxfilesperproc=$(number sysctl -n kern.maxfilesperproc) maxprocperuid=$(number sysctl -n kern.maxprocperuid)"

step='role IDs'
users=$(dscl . -list /Users UniqueID) || users=
printf '%s\n' "$users" | awk '
    $NF == "0" && $1 == "root" {ok=1}
    $NF ~ /^4[5-9][0-9]$/ {used[$NF]++}
    END {
        printf "occupied_UIDs_450_499="
        if (!ok) {print "unknown"; exit}
        for (i=450;i<=499;i++) if (used[i]) {printf "%s%d", sep,i; sep=","}
        if (!sep) printf "none"
        print ""
    }'

step=launchd
# A job can be running even when disabled. Report the override separately.
overrides=$(launchctl print-disabled system) || overrides=
case "$overrides" in *'{'*'}'*) default=default ;; *) default=unknown ;; esac
job() {
    override=$(printf '%s\n' "$overrides" | awk -v key="\"$1\"" -v fallback="$default" '
        $1 == key && $2 == "=>" {v=($3 ~ /^(enabled|disabled)$/ ? $3 : "unknown")}
        END {print v ? v : fallback}')
    if state=$(launchctl print "system/$1"); then
        state=$(printf '%s\n' "$state" | awk '
            /^[[:space:]]*state = / && !seen++ {
                if ($3 == "running") v="running"
                else if ($3 == "not" && $4 == "running") v="idle"
            }
            END {print v ? v : "loaded"}')
    else
        case "$?" in 3|113|125) state=absent ;; *) state=unknown ;; esac
    fi
}
if [ -r "$daemons" ] && [ -x "$daemons" ]; then
    found=no
    for file in "$daemons"/*.plist; do
        [ -f "$file" ] && [ ! -L "$file" ] || continue
        label=${file##*/}
        label=${label%.plist}
        case "$label" in "$own".*|*[!a-zA-Z0-9._-]*) continue ;; esac
        role=${label##*.}
        case "$role" in bridge|bridge-next|builder|builder-next|hub) ;; *) continue ;; esac
        found=yes
        account=$(plutil -extract UserName raw -o - "$file") || account=
        case "$account" in *[!a-zA-Z0-9._-]*) account= ;; esac
        uid=$(printf '%s\n' "$users" | awk -v name="$account" '
            NF == 2 && $1 == name && $2 ~ /^[0-9]+$/ {id=$2; n++}
            END {print (n == 1 ? id : "unknown")}')
        job "$label"
        echo "existing $role uid=$uid state=$state override=$override"
    done
    [ "$found" = yes ] || echo 'existing role plists=none found'
else
    echo 'existing role plists=unknown'
fi
for role in builder bridge; do
    journal=$library/Logs/hgl-ai/$role.slot
    slot=unknown
    if [ -f "$journal" ] && [ ! -L "$journal" ] && [ -r "$journal" ]; then
        slot=$(awk 'NR==1 && /^((start|switch) )?[ab]$/ {s=$0}
            END {print (NR==1 && s ? s : "unknown")}' "$journal") || slot=unknown
    fi
    echo "$role selected=$slot"
done
unknown=
occupied=
for role in bridge builder tester deploy bridge-a bridge-b builder-a builder-b tester-a tester-b deploy-agent; do
    job "$own.$role"
    plist=no
    for file in "$daemons/$own.$role.plist" "$daemons/$own.$role.pair.plist"; do
        if [ -e "$file" ] || [ -L "$file" ]; then plist=yes; fi
    done
    if [ "$state" = unknown ] || [ "$override" = unknown ]; then unknown=yes; fi
    case "$state/$override/$plist" in
        absent/default/no|absent/unknown/no|unknown/default/no|unknown/unknown/no) continue ;;
    esac
    occupied=yes
    echo "v3 $role state=$state override=$override plist=$plist"
done
if [ -n "$unknown" ] || [ ! -r "$daemons" ] || [ ! -x "$daemons" ]; then
    echo 'v3 launchd inventory incomplete'
elif [ -z "$occupied" ]; then
    echo 'v3 launchd: no matching job, override or plist'
fi

step='tools and SDK'
# Do not launch developer tool stubs, rustup, or programs in a user's PATH.
tools() {
    for tool in git jq cc tar bash sqlite3 nats-server nats node micromamba; do
        if [ -f "$1/$tool" ] && [ -x "$1/$tool" ]; then printf ' %s' "$tool"; fi
    done
}
echo "system tools:$(tools /usr/bin)$(tools /bin)"
echo "other candidates:$(tools /opt/homebrew/bin)$(tools /usr/local/bin)"
dev=$(xcode-select -p) || dev=
sdk=unknown
clang=unknown
if [ -n "$dev" ]; then
    clang=missing
    [ ! -x "$dev/usr/bin/clang" ] || clang=present
    for dir in "$dev/SDKs" "$dev/Platforms/MacOSX.platform/Developer/SDKs"; do
        settings=$dir/MacOSX.sdk/SDKSettings.plist
        [ -f "$settings" ] || continue
        sdk=$(version plutil -extract Version raw -o - "$settings")
        break
    done
fi
echo "selected clang=$clang macOS_SDK=$sdk"
echo 'Private settings, guard budget, role PATH and logins unchecked.'
echo 'DONE: read-only inventory. No installation or activation.'
