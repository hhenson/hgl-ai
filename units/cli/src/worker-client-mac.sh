# The paired program and its retained images are in root's directory.
set -eu
program=$1 unit=$2 pair=$3 bootstrap=$4 boot_plist=$5
shift 5

worker_pid() {
    /bin/launchctl print "$1" 2>/dev/null |
        /usr/bin/awk -v program="$2" '
            /\{[[:space:]]*$/ { depth++; next }
            /^[[:space:]]*}/ { depth--; next }
            depth == 1 && $1 == "program" && $2 == "=" { ours = $3 == program }
            depth == 1 && $1 == "pid" && $2 == "=" && $3 ~ /^[1-9][0-9]*$/ { pid = $3 }
            END { if (ours) print pid }
        '
}

label="system/org.hgl-ai.v3.$unit"
if [ -x "$pair/$unit" ]; then
    a=$(worker_pid "$label-a" "$pair/$unit")
    b=$(worker_pid "$label-b" "$pair/$unit")
    slot=
    if [ -n "$a" ] && [ -n "$b" ]; then
        selected=$(/bin/cat "$pair/client-slot" 2>/dev/null) || selected=
        case $selected in
            a|b) slot=$selected ;;
            *)
                boot_label=$(/usr/libexec/PlistBuddy -c 'Print Label' "$boot_plist" 2>/dev/null) || boot_label=
                case $boot_label in
                    "org.hgl-ai.v3.$unit-a") slot=a ;;
                    "org.hgl-ai.v3.$unit-b") slot=b ;;
                esac
                ;;
        esac
    elif [ -n "$a" ]; then
        slot=a
    elif [ -n "$b" ]; then
        slot=b
    fi

    program="$pair/$unit"
    case $slot in
        a) pid=$a ;;
        b) pid=$b ;;
        *) pid= ;;
    esac
    if [ -n "$pid" ]; then
        saved="$pair/client-$slot"
        if [ -x "$saved" ] && [ -r "$saved.pid" ]; then
            boot=$(/usr/sbin/sysctl -n kern.bootsessionuuid 2>/dev/null) || boot=
            if [ -n "$boot" ] && [ "$(/bin/cat "$saved.pid")" = "$boot $pid" ]; then
                program=$saved
            fi
        fi
    else
        echo "hgl-ai: cannot find a serving $unit slot, using the last installed program" >&2
    fi
elif [ -n "$bootstrap" ] && [ -z "$(worker_pid "$label" "$bootstrap")" ]; then
    echo "hgl-ai: cannot find a serving $unit, using the last installed program" >&2
fi
exec "$program" "$@"
