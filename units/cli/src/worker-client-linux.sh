set -eu
program=$1 unit=$2 pair=$3
shift 3

worker_image() {
    shown=$(/usr/bin/systemctl --user show --property=ActiveState,MainPID "$1") || return
    pid=$(printf '%s\n' "$shown" | /usr/bin/awk -F= '
        $1 == "ActiveState" { active = $2 == "active" }
        $1 == "MainPID" { pid = $2 }
        END { if (active) print pid }
    ')
    case $pid in ""|0|*[!0-9]*) return 1 ;; esac
    path="/proc/$pid/exe"
    image=$(/usr/bin/readlink "$path") || return
    case $image in
        "$pair/$unit"|"$pair/$unit (deleted)") printf '%s\n' "$path" ;;
        *) return 1 ;;
    esac
}

if [ -x "$pair/$unit" ]; then
    a="hgl-v3-$unit-a.service"
    b="hgl-v3-$unit-b.service"
    if /usr/bin/systemctl --user is-enabled --quiet "$b" 2>/dev/null; then
        first=$b second=$a
    else
        first=$a second=$b
    fi
    if serving=$(worker_image "$first" 2>/dev/null) ||
        serving=$(worker_image "$second" 2>/dev/null); then
        program=$serving
    elif ! /usr/bin/systemctl --user is-active --quiet "hgl-v3-$unit.service" 2>/dev/null; then
        program="$pair/$unit"
        echo "hgl-ai: cannot find a serving $unit slot, using the last installed program" >&2
    fi
fi
exec "$program" "$@"
