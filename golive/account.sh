#!/bin/sh
# account.sh KIND LOGIN check | add [SET] | reading | rules [--reading] | set | back | away | put | hold | release | table SET
# macbridge.sh in the Mac build home: build SET | pack SET
# Mac seat home: put set NAME | put cred | put forge | put agy | put codex
#                check [SET] | add SET [agy|codex] | away KIND | doctor | stop | start
# Hub home: check [KIND] | rules KIND | set KIND | back KIND | away KIND | hold | release
# See MACBRIDGE.md for the order. Sign-ins and rule changes select one login.
set -eu
umask 077
export LC_ALL=C
no() { echo "STOP: $*" >&2; exit 1; }
usage() { sed -n '2,7p' "$0" >&2; exit 2; }
here=$(cd -P "$(dirname "$0")" && pwd)
me=${0##*/}
SYSTEM=/usr/bin:/bin:/usr/sbin:/sbin
platform=$(uname -s)
if [ "$platform" = Darwin ] && [ "${HGL_MAC_ENV:-}" != clean ]; then
    exec /usr/bin/env -i HOME="$HOME" HGL_MAC_ENV=clean PATH="$SYSTEM" \
        ${MAC_AGY_LOGIN:+"MAC_AGY_LOGIN=$MAC_AGY_LOGIN"} \
        ${MAC_CODEX_LOGIN:+"MAC_CODEX_LOGIN=$MAC_CODEX_LOGIN"} \
        ${JOBS:+"JOBS=$JOBS"} \
        ${START_SECONDS:+"START_SECONDS=$START_SECONDS"} \
        ${STOP_SECONDS:+"STOP_SECONDS=$STOP_SECONDS"} \
        ${STABLE_SECONDS:+"STABLE_SECONDS=$STABLE_SECONDS"} \
        ${RETRY_SECONDS:+"RETRY_SECONDS=$RETRY_SECONDS"} \
        /bin/sh "$here/$me" "$@"
fi
ACCOUNT_KIND= ACCOUNT_LOGIN= local_seat=false from_seat=false
if [ "${1:-}" = --macbridge ]; then
    [ $# -ge 2 ] || usage
    step=$2
    shift 2
else
    [ $# -ge 3 ] || usage
    ACCOUNT_KIND=$1 ACCOUNT_LOGIN=$2 step=$3
    [ -n "$ACCOUNT_KIND" ] || usage
    shift 3
    case $step in
        check|add|table) [ $# -le 1 ] || usage ;;
        rules) if [ $# -eq 1 ] && [ "$1" = --reading ]; then from_seat=true; elif [ $# -ne 0 ]; then usage; fi ;;
        put|reading|set|back|away|hold|release) [ $# -eq 0 ] || usage ;;
        *) usage ;;
    esac
fi
valid() {
    case $1 in ''|[!a-z0-9]*|*[!a-z0-9_-]*) no "invalid login or host name" ;; esac
    [ ${#1} -le 32 ] || no "name too long"
}
# Source a settings file while keeping non-empty environment overrides (and
# explicit empty values for ACCOUNT_PEER and ACCOUNT_ROLE).
source_under_env() {
    _hgl_file=$1; shift
    _hgl_vars=$*
    for _hgl_v in $_hgl_vars; do
        case $_hgl_v in
        ACCOUNT_PEER|ACCOUNT_ROLE)
            eval "if [ \"\${$_hgl_v+set}\" = set ]; then _hgl_save_$_hgl_v=\$$_hgl_v _hgl_had_$_hgl_v=1; else _hgl_had_$_hgl_v=0; fi" ;;
        *)
            eval "if [ -n \"\${$_hgl_v:-}\" ]; then _hgl_save_$_hgl_v=\$$_hgl_v _hgl_had_$_hgl_v=1; else _hgl_had_$_hgl_v=0; fi" ;;
        esac
    done
    . "$_hgl_file"
    for _hgl_v in $_hgl_vars; do
        eval "if [ \"\$_hgl_had_$_hgl_v\" = 1 ]; then $_hgl_v=\$_hgl_save_$_hgl_v; fi"
    done
}
mac_logins() {
    agy=${MAC_AGY_LOGIN:-}
    codex=${MAC_CODEX_LOGIN:-}
    [ -z "$agy" ] || valid "$agy"
    [ -z "$codex" ] || valid "$codex"
    [ -z "$agy" ] || [ -z "$codex" ] || [ "$agy" != "$codex" ] || no "choose distinct logins"
}
# Program/runtime, family, bucket scope, sign-in, login root, version flag,
# version prefix, weekly and optional five-hour stops, required in a Mac set.
catalog() {
    cat <<'ROWS'
agy     gemini gemini pasted .gemini --version -         95 97   yes
codex   gpt    all    device logins  --version codex-cli 98 null yes
claude  claude all    pasted logins  --version -         98 null no
kimi    kimi   all    file   .kimi   --version -         98 null no
ROWS
}
lookup() {
    row=$(catalog | awk -v k="$1" '$1 == k')
    [ -n "$row" ] || usage
    read -r kind family scope method location flag prefix week short presence <<EOF
$row
EOF
}
select_login() {
    if [ -n "$ACCOUNT_KIND" ]; then
        lookup "$ACCOUNT_KIND"
    else
        [ -n "${1:-}" ] || usage
        if [ -n "$agy" ] && [ "$1" = "$agy" ]; then lookup agy
        elif [ -n "$codex" ] && [ "$1" = "$codex" ]; then lookup codex
        else lookup "$1"
        fi
    fi
    login=$ACCOUNT_LOGIN
    workers= peer= print= model= only_role= marker=$here/placed-$kind
    # Configured defaults apply to the named logins only.
    if [ "$kind" = agy ] && { [ -z "$login" ] || { [ -n "$agy" ] && [ "$login" = "$agy" ]; }; }; then
        [ -n "$agy" ] || no "set MAC_AGY_LOGIN"
        login=$agy peer=${AGY_LOGIN:-} marker=$here/placed
        only_role=review
        workers=${MAC_AGY_WORKERS:-2} print=${MAC_AGY_PRINT:-}
        week=${MAC_AGY_WEEK:-$week} short=${MAC_AGY_5H:-$short} model=${AGY_MODEL:-}
    elif [ "$kind" = agy ] && [ -n "${AGY_LOGIN:-}" ] && [ "$login" = "$AGY_LOGIN" ]; then
        print=${AGY_PRINT:-} workers=${AGY_WORKERS:-} short=${AGY_5H:-90}
    elif [ "$kind" = codex ] && { [ -z "$login" ] || { [ -n "$codex" ] && [ "$login" = "$codex" ]; }; }; then
        [ -n "$codex" ] || no "set MAC_CODEX_LOGIN"
        login=$codex peer=${CODEX_LOGIN:-}
        workers=${MAC_CODEX_WORKERS:-2} print=${MAC_CODEX_PRINT:-${CODEX_PRINT:-}}
        week=${MAC_CODEX_WEEK:-$week} short=${MAC_CODEX_5H:-$short}
    fi
    if [ -n "${ACCOUNT_KIND:-}" ]; then
        login=$ACCOUNT_LOGIN
        peer=${ACCOUNT_PEER-$peer}
        only_role=${ACCOUNT_ROLE-$only_role}
        print=${ACCOUNT_PRINT:-$print}
        workers=${ACCOUNT_WORKERS:-$workers}
        week=${ACCOUNT_WEEK:-$week}
        short=${ACCOUNT_5H:-$short}
    fi
    valid "$login"
    pasted=
    [ "$method" != pasted ] || pasted=' --pasted'
    cli=$HOME/.local/bin/$kind
}
if [ -n "${ACCOUNT_KIND:-}" ]; then
    lookup "$ACCOUNT_KIND"
    valid "$ACCOUNT_LOGIN"
fi
sha() {
    if command -v sha256sum >/dev/null; then sha256sum "$1"; else shasum -a 256 "$1"; fi | cut -d' ' -f1
}
# A successful checksum pass only verifies the listed files. Require each
# input to have a digest line in the format understood by both checkers.
sealed() {
    awk -v part="$2" '
        substr($0,1,64) ~ /^[[:xdigit:]]+$/ && substr($0,65,2) ~ /^ [ *]$/ &&
            (substr($0,67) == part || substr($0,67) == "./" part) { found=1 }
        END { exit !found }
    ' "$1/SHA256SUMS" || no "unsealed $2"
}
owner_line() {
    if signed; then echo "$login already registered"; return; fi
    echo "Owner, from a terminal on the held host"
    if [ "$method" = file ]; then
        echo "Kimi needs its native key file under $location. Live sign-in awaits hgl-ai#2486"
        return
    fi
    echo "    sudo -u $(id -un) -H env PATH=$bin:$SYSTEM $set_/bin/install install login $login --runtime $kind --user $(id -un)$pasted"
}

version() (
    lookup "$2"
    try=$(mktemp -d "$here/.try.XXXXXX")
    trap 'rm -rf "$try"' EXIT
    cd "$try"
    said=$(env -i HOME="$try" PATH="$PATH" CODEX_HOME="$try" TMPDIR="$try" AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1 \
        "$1" "$flag" </dev/null 2>/dev/null) || exit 1
    if [ "$prefix" != - ]; then
        case $said in "$prefix "[0-9]*) ;; *) exit 1 ;; esac
    fi
    printf '%s\n' "$said" | grep -E '^[[:alnum:] ,._+()/-]*[0-9]+\.[0-9]+[[:alnum:] ,._+()/-]*$' | tail -1 | grep .
)
# A login has a file of its own (hgl-ai#5693). It goes before a table that the
# host file has from earlier, also where it says that the login is removed.
registered_runtime() {
    from=$base/bridge/logins/$login.toml at='[login]'
    if [ ! -e "$from" ] && [ ! -L "$from" ]; then from=$host at="[bridge.logins.$login]"; fi
    [ -f "$from" ] || return 0
    awk -v at="$at" '/^\[/ { on=($0==at) } on && /^runtime = "[a-z0-9_-]+"$/ { split($0, part, "\""); print part[2] }' "$from"
}
signed() { [ -n "$(registered_runtime)" ]; }
# Only these public fields cross hosts. A hub usage record can change
# reporters between sign-in and preview, even before the first preview.
seat_reading() {
    signed || no "sign in first"
    report=$(HGL_AI_HOST_FILE="$host" "$base/bin/seat-$kind" usage --account "$login" --json) ||
        no "cannot read $login"
    printf %s "$report" | jq -ec --arg u "$(id -un)" --arg h "$HOST" --arg l "$login" --arg k "$kind" '
        select(.host==$h and .login==$l and .runtime==$k and (.account|test("^[0-9a-f]{12}$")))
        | {host,login,runtime,account,user:$u}'
}
program() {
    printf "\n[program.\"%s\"]\npath = '%s'\nsha256 = '%s'\nmanifest = '%s'\nreplace = true\n" \
        "$1" "$set_/bin/$2" "$(sha "$set_/bin/$2")" "$set_/manifests/$2/unit.toml"
}
# Asked before anything changes: could unregister take this login away?
can_unregister() {
    [ "$(registered_runtime)" = "$kind" ] || no "$login is not of $kind"
    "$RELEASE/bin/install" install --help </dev/null 2>/dev/null | grep -q '^install login .*--remove' ||
        no "the staged installer cannot remove a login (hgl-ai#5693): roll first"
}
# The installer takes the registration away in either form. The staged programs
# and the vendor's sign-in stay.
unregister() (
    signed || no "no registered $login"
    if [ "$base" = "$HOME" ]; then
        idle
        [ -f "$here/set" ] || no "nothing staged"
        RELEASE=$(cat "$here/set")
    fi
    can_unregister
    "$RELEASE/bin/install" install login "$login" --remove || no "the installer did not remove $login, see above"
    ! signed || no "$login is still registered"
    echo "unregistered $login. Programs, service and vendor sign-in retained"
)

if [ "$platform" != Darwin ]; then
    source_under_env "$here/lib.sh" \
        MAC_HOST MAC_AGY_LOGIN MAC_CODEX_LOGIN AGY_LOGIN CODEX_LOGIN \
        MAC_AGY_PRINT MAC_CODEX_PRINT AGY_PRINT CODEX_PRINT \
        MAC_AGY_WORKERS MAC_CODEX_WORKERS AGY_WORKERS \
        MAC_AGY_WEEK MAC_AGY_5H AGY_5H MAC_CODEX_WEEK MAC_CODEX_5H AGY_MODEL \
        ACCOUNT_HOST ACCOUNT_PEER ACCOUNT_ROLE ACCOUNT_PRINT ACCOUNT_WORKERS \
        ACCOUNT_WEEK ACCOUNT_5H ACCOUNT_PROGRAM \
        WAIT_MINUTES SETTLE_SECONDS WAIT_SECONDS RETRY_SECONDS MAX_AGE_SECONDS
    mac_logins
    if [ -n "${ACCOUNT_KIND:-}" ]; then
        select_login "$ACCOUNT_KIND"
        [ "$kind" = "$ACCOUNT_KIND" ] || usage
        target_host=${ACCOUNT_HOST:-$HOST}
        case $step in check|rules|back|away|set) set -- "$kind" ;; esac
    else
        target_host=${MAC_HOST:-}
        [ -n "$target_host" ] || no "set MAC_HOST"
    fi
    valid "$target_host"
    why="AI workers on the Mac (hgl-ai#5285)"
    if [ -n "${ACCOUNT_KIND:-}" ]; then
        why="Account $login on $target_host (hgl-ai#5685)"
        if [ "$target_host" = "$HOST" ]; then
            local_seat=true
            base=$v3 host=$v3/bridge/host.toml bin=$HOME/.local/bin
        fi
    fi
    doc() { operator rules show | jq -ec .document; }
    reading() {
        # The hub keeps one record per runtime and print. Only borrow the
        # buckets of another reporter when we have a verified target user.
        operator usage show --json | jq -ec --arg l "$login" --arg h "$target_host" --arg k "$kind" \
            --arg u "${1:-}" --arg p "${2:-}" '
            [.. | objects | select(.runtime == $k and .buckets and .replaced_by == null)] as $rows
            | [$rows[] | select(.host==$h and .login==$l)]
            | if length == 1 then .[0]
              elif length == 0 and $u != "" then
                [$rows[] | select(.account==$p)] | select(length==1) | .[0] | .user=$u
              else empty end'
    }
    say_reading() {
        jq -r '"account \(.account), user \(.user), " + ([.buckets[] | "\(.scope) \(.window) \(.used_pct)%"] | join(", "))'
    }
    held() {
        h=$(operator hold list --json) || return 1
        printf %s "$h" | jq -r --arg w "$why" --arg h "$target_host" '
            (if type == "array" then . else .holds end)[]
            | select(.covers.kind=="host" and .covers.host==$h and (.reason | startswith($w))) | .id'
    }
    turns() {
        t=$(operator status --json) || return 1
        printf %s "$t" | jq -r --arg h "$target_host" '.seats[] | select(.turn and .host == $h)
            | (.turn.task? // .task) as $t
            | if $t.repo and $t.issue then "\($t.repo)#\($t.issue)" else (.seat // .name // .role // "control") end'
    }
    rule() {
        reply=$(operator rules set "$1" "$2" --reason "$why, $step $login" --if-revision "$rev") ||
            no "rules set $1 refused. Earlier changes stand"
        rev=$(printf %s "$reply" | jq -er .revision) || no "missing rules revision"
    }
    hold() {
        ids=$(held) || no "holds unavailable"
        # A legacy --host hold exempts the controller.
        [ -n "$ids" ] || operator hold set --covers "$(jq -cn --arg h "$target_host" '{kind:"host",host:$h}')" \
            --reason "$why, for maintenance" >/dev/null
        end=$(($(date +%s) + 60 * ${WAIT_MINUTES:-30}))
        # Allow a just-started turn to appear on the next status read.
        while :; do
            busy=$(turns) || no "status unavailable. The hold stands"
            if [ -z "$busy" ]; then
                sleep "${SETTLE_SECONDS:-3}"
                busy=$(turns) || no "status unavailable. The hold stands"
                [ -n "$busy" ] || break
            fi
            [ "$(date +%s)" -lt "$end" ] || no "still running on $target_host: $busy. The hold stands"
            sleep "${RETRY_SECONDS:-5}"
        done
        echo "$target_host drained. Release this hold after maintenance"
    }
    release() {
        ids=$(held) || no "holds unavailable"
        for id in $ids; do operator hold clear "$id" >/dev/null; done
        ids=$(held) && [ -z "$ids" ] || no "hold still present"
        echo "released $target_host"
    }
    linux_table() {
        printf "host = '%s'\nmachine = '%s'\nuser = '%s'\nendpoint = '%s'\n" "$HOST" "$MACHINE" "$ACCOUNT" "$ENDPOINT"
        program "seat-$kind" "seat-$kind"
        # The installer keeps the native selection. A roll names only the program.
        if [ "$step" = add ] && [ "$kind" = agy ]; then
            printf "[program.seat-agy.settings]\naccount = '%s'\n" "$login"
        fi
    }
    case $step in
    hold) hold ;;
    release) release ;;
    reading)
        $local_seat || no "run reading in the seat home"
        PATH="$bin/v3/bin:$SYSTEM:$bin:$HOME/.cargo/bin" seat_reading ;;
    add|table)
        $local_seat || no "for a remote seat, use hold here and add in its seat home"
        set_=$(cd -P "${1:-$RELEASE}" && pwd)
        [ -x "$set_/bin/seat-$kind" ] || no "set lacks seat-$kind"
        [ -f "$set_/manifests/seat-$kind/unit.toml" ] || no "missing manifest for seat-$kind"
        (cd "$set_" && { if command -v sha256sum >/dev/null; then sha256sum -c SHA256SUMS; else shasum -a 256 -c SHA256SUMS; fi; } >/dev/null 2>&1) || no "bad release checksums"
        sealed "$set_" "bin/seat-$kind"
        sealed "$set_" "manifests/seat-$kind/unit.toml"
        if [ "$step" = table ]; then linux_table; exit 0; fi
        for part in COMMIT bin/roles bin/install; do sealed "$set_" "$part"; done
        cmp -s "$set_/COMMIT" "$RELEASE/COMMIT" && cmp -s "$set_/bin/roles" "$v3/services/bin/roles" ||
            no "use the running release"
        path="$bin/v3/bin:$SYSTEM:$bin:$HOME/.cargo/bin"
        found=$(PATH=$path command -v "$kind" || true)
        if [ -z "$found" ]; then
            src=/usr/local/bin/$kind
            if [ -x "$here/$kind-cli" ]; then src=$here/$kind-cli; fi
            src=${ACCOUNT_PROGRAM:-$src}
            case $src in /*) ;; *) no "ACCOUNT_PROGRAM must be absolute" ;; esac
            [ -x "$src" ] && [ ! -e "$cli" ] && [ ! -L "$cli" ] || no "supply ACCOUNT_PROGRAM"
            version "$src" "$kind" >/dev/null || no "cannot verify $kind"
        fi
        hold
        if [ -z "$found" ]; then mkdir -p "$bin"; ln -s "$src" "$cli"; found=$cli; fi
        version "$found" "$kind" || no "cannot verify $kind"
        linux_table | "$set_/bin/install" install stage
        owner_line
        echo "After sign-in run account.sh $kind $login rules. To defer sign-in use release" ;;
    check)
        cred=$v3/nats/credentials/bridge.$target_host.cred
        [ -s "$cred" ] && echo "bridge key present" || echo "MISSING: $cred (check other_hosts)"
        echo "running main $(cat "$RELEASE/COMMIT")"
        operator state get "host.$target_host" >/dev/null 2>&1 && echo "known host $target_host" || echo "unknown host $target_host"
        current=$(doc) || no "rules unavailable"
        [ $# -gt 0 ] || set -- agy codex
        for target do
            select_login "$target"
            echo "$login on $target_host"
            if $local_seat; then
                signed && echo "registered" || echo "unregistered"
                [ -x "$v3/bin/seat-$kind" ] && echo "seat-$kind staged" || echo "missing seat-$kind"
            fi
            if now=$(reading); then printf %s "$now" | say_reading; else echo "no reading yet"; fi
            printf %s "$current" | jq --arg l "$login" '.accounts[$l]'
        done
        printf %s "$current" | jq -c '(.start_labels // {} | keys), .mix[]'
        echo "turns on $target_host $(turns)"
        echo "our holds $(held)" ;;
    rules|set|back|away)
        [ $# -eq 1 ] || usage
        select_login "$1"
        at=$here/roll/macbridge/$target_host/$login
        file=$at/rules.json
        mkdir -p "$at"
        # Never change a namesake on another host or of a different runtime.
        snapshot() {
            current=$(operator rules show) || no "rules unavailable"
            rev=$(printf %s "$current" | jq -er .revision)
            current=$(printf %s "$current" | jq -ec --arg l "$login" --arg h "$target_host" --arg k "$kind" '
                .document |
                select(.accounts[$l] == null or
                  (.accounts[$l].host == $h and .accounts[$l].runtime == $k))') ||
                no "rules unavailable or login belongs elsewhere"
        }
        removable() {
            printf %s "$current" | jq -e --arg l "$login" '
                all(.mix[].models[].accounts[]; . != $l) and
                all(.seat[]?; .account != $l) and
                all(.deputy.models[]?.accounts[]; . != $l)' >/dev/null ||
                no "run back and remove any control seat or deputy references to $login first"
            t=$(operator status --json) || no "status unavailable"
            printf %s "$t" | jq -e --arg l "$login" 'all(.tasks[]; .state.name == "DONE" or all(.workers[]?; .account != $l))' >/dev/null ||
                no "a task still has a worker under $login"
        }
        case $step in
        rules)
            rm -f "$file"
            if $local_seat; then signed || no "sign in first"; release; fi
            if [ -z "$print" ]; then
                if [ -n "${ACCOUNT_KIND:-}" ]; then no "specify ACCOUNT_PRINT"
                elif [ "$kind" = agy ]; then no "set MAC_AGY_PRINT"
                elif [ "$kind" = codex ]; then no "set MAC_CODEX_PRINT"
                else no "specify ACCOUNT_PRINT"
                fi
            fi
            [ "$login" != "$peer" ] || no "specify another account with ACCOUNT_PEER"
            snapshot
            if $from_seat; then
                user=$(jq -esr --arg h "$target_host" --arg l "$login" --arg k "$kind" --arg p "$print" '
                    select(length==1) | .[0] | select(.host==$h and .login==$l and .runtime==$k and .account==$p)
                    | .user | strings | select(length>0)') || no "seat reading does not match $login on $target_host and print $print"
            else
                # A later preview may reuse an already guarded binding.
                user=$(printf %s "$current" | jq -r --arg l "$login" --arg k "$kind" --arg p "$print" '
                    select(any(.usage_dispatch.guards[]?; .profile==$l and .runtime==$k and .account==$p))
                    | .accounts[$l].user // empty')
            fi
            end=$(($(date +%s) + ${WAIT_SECONDS:-180}))
            until now=$(reading "$user" "$print"); do
                [ "$(date +%s)" -lt "$end" ] || no "no reading for $login on $target_host. For a shared account pipe the seat's reading to rules --reading"
                sleep "${RETRY_SECONDS:-3}"
            done
            printf %s "$now" | say_reading
            printf %s "$now" | jq -e --arg p "$print" --arg s "$scope" --argjson short "$short" --arg u "$user" '
                .account == $p and ($p | test("^[0-9a-f]{12}$")) and (.user | strings | length > 0)
                and ($u == "" or .user == $u)
                and ([.buckets[] | select(.scope == $s) | .window] |
                    index("week") != null and ($short == null or index("5h") != null))' >/dev/null ||
                no "expected print $print and guard windows for $scope. Verify the sign-in before retrying"
            printf %s "$current" >"$at/now.json"
            # Guard each distinct matching model once, even across several offers.
            # With no peer, use the family's models before the first offer.
            jq -e --arg l "$login" --arg k "$kind" --arg h "$target_host" --arg p "$peer" \
                --arg f "$family" --arg m "$model" --argjson r "$now" --arg s "$scope" \
                --arg role "$only_role" --argjson n "${workers:-null}" --argjson age "${MAX_AGE_SECONDS:-1800}" \
                --argjson week "$week" --argjson short "$short" '
                . as $d | (.usage_dispatch.guards // {}) as $g
                | def matches_family: $d.models[.].family == $f and ($m == "" or . == $m);
                  def offer: (.accounts | index($p)) != null and (.model | matches_family);
                  def row: $role == "" or .role == $role;
                  def limit($w; $x): {scope:$s, window:$w, stop_at_pct:$x};
                  # A guard may carry task waivers. Never transfer one to a
                  # different model when a new model sorts before the old one.
                  def guard_key($model):
                    [$g | to_entries[] | select(.value.profile == $l and .value.runtime == $k
                        and .value.model == $model) | .key] as $found
                    | if ($found|length) > 1 then error("ambiguous guards for \($model)")
                      elif ($found|length) == 1 then $found[0]
                      else first(range(0; ($g|length) + length + 1) as $i
                        | (if $i == 0 then $l else ("-"+($i|tostring)) as $suffix |
                           $l[:32-($suffix|length)] + $suffix end) as $key
                        | select(($g|has($key)|not) and (has("usage_dispatch.guards."+$key)|not))
                        | $key) end;
                if $p != "" and .accounts[$p].runtime != $k then error("missing peer \($p)") else . end
                | if (.accounts[$l].user // $r.user) != $r.user then error("login user changed") else . end
                | if $p == "" then [.models | keys[] | select(matches_family)]
                  else [.mix[] | select(row) | .models[] | select(offer) | .model] | unique end
                | if length == 0 then error("no matching model in the rules for \($l)") else . end
                | . as $models
                | {("accounts."+$l): (($d.accounts[$l] // {}) +
                    {host:$h,user:$r.user,runtime:$k,workers:($n // $d.accounts[$l].workers // 2)})}
                | reduce $models[] as $model (.;
                    guard_key($model) as $key
                    | ($g[$key] // {}) as $old
                    | if ($old.profile // $l) != $l or ($old.runtime // $k) != $k or ($old.account // $r.account) != $r.account
                      then error("guard \($key) belongs elsewhere") else . end
                    | .["usage_dispatch.guards."+$key] = ($old +
                        {runtime:$k,profile:$l,model:$model,account:$r.account,max_age_s:$age,
                         limits:([if $short != null then limit("5h";$short) else empty end, limit("week";$week)])}))
                | if $p == "" then . else .mix = [$d.mix[] | if row then .models |= map(
                    if offer and (.accounts | index($l) == null) then .accounts += [$l] else . end) else . end]
                  end
                ' "$at/now.json" >"$file.new" || no "no rules written"
            jq -S --slurpfile f "$file.new" '. as $d | $f[0] | with_entries(.key as $k | .value = ($d | getpath($k / ".")))' \
                "$at/now.json" >"$at/before"
            jq -S . "$file.new" >"$at/after"
            diff -U2 "$at/before" "$at/after" || [ $? = 1 ]
            mv "$file.new" "$file"
            echo "Inspect $file before running set for $login" ;;
        set)
            [ -f "$file" ] || no "first run rules for $login"
            user=$(jq -er --arg l "$login" '.["accounts."+$l].user' "$file")
            print=$(jq -er 'first(to_entries[] | select(.key | startswith("usage_dispatch.guards.")) | .value.account)' "$file")
            now=$(reading "$user" "$print") || no "missing reading. Run rules again"
            jq -e --arg l "$login" --argjson r "$now" '
                .["accounts."+$l].user == $r.user and
                all(to_entries[] | select(.key | startswith("usage_dispatch.guards.")); .value.account == $r.account)
            ' "$file" >/dev/null || no "sign-in changed. Run rules again"
            snapshot
            printf %s "$current" | jq -e --slurpfile before "$at/now.json" --slurpfile after "$file" '
                . as $d | $after[0] | to_entries | all(.[]; (.key/".") as $p |
                  ($d|getpath($p)) == ($before[0]|getpath($p)) or ($d|getpath($p)) == .value)' >/dev/null ||
                no "rules changed. Run rules again"
            for key in $(jq -r 'keys_unsorted[]' "$file"); do
                rule "$key" "$(jq -c --arg k "$key" '.[$k]' "$file")"
                echo "set $key"
            done ;;
        back)
            snapshot
            now=$(printf %s "$current" | jq -ec .mix) || no "rules unavailable"
            new=$(printf %s "$now" | jq -ec --arg l "$login" '
                map(.models |= [.[] | .accounts -= [$l] | select(.accounts != [])]) | select(all(.[]; .models != []))') ||
                no "give every row another account first"
            rm -f "$file"
            [ "$now" = "$new" ] || rule mix "$new"
            echo "no new turns for $login" ;;
        away)
            snapshot
            removable
            if $local_seat; then
                if signed; then can_unregister; fi
                prior=$(held) || no "holds unavailable"
                hold
                # If a concurrent edit blocks removal, undo our own hold.
                [ -n "$prior" ] || trap 'release' EXIT
                # The hold changed the revision. Check all references again.
                snapshot
                removable
            fi
            rm -f "$file"
            keys=$(printf %s "$current" | jq -r --arg l "$login" --arg k "$kind" '
                (.usage_dispatch.guards // {}) | to_entries[] | select(.value.profile == $l and .value.runtime == $k) | .key')
            # A rejected account deletion must leave every guard in force.
            rule "accounts.$login" null
            for key in $keys; do rule "usage_dispatch.guards.$key" null; done
            echo "rules removed for $login"
            if $local_seat; then
                trap - EXIT
                if signed; then unregister; fi
                release
            fi ;;
        esac ;;
    *) usage ;;
    esac
    exit 0
fi

# Build and seat homes use only the bootstrap PATH and the kit's own settings.
source_under_env "$here/mac.values" \
    MAC_AGY_LOGIN MAC_CODEX_LOGIN \
    JOBS START_SECONDS STOP_SECONDS STABLE_SECONDS RETRY_SECONDS
: "${JOBS:=4}" "${START_SECONDS:=60}" "${STOP_SECONDS:=120}" "${STABLE_SECONDS:=15}" "${RETRY_SECONDS:=1}"
: "${HOST:?}" "${ENDPOINT:?}" "${CLONE_URL:?}" "${PARENT:?}"
valid "$HOST"
mac_logins
if [ -n "${ACCOUNT_KIND:-}" ]; then
    select_login "$ACCOUNT_KIND"
    [ "$kind" = "$ACCOUNT_KIND" ] || usage
fi
export COPYFILE_DISABLE=1
shared='cap tree checks install'
required=$(catalog | awk '$10=="yes" {print "seat-" $1}')
extras=$(catalog | awk '$10=="no" {print "seat-" $1}')
# The seat gets the log and issues clients alone: no service, no credential.
clients='builder tester forge'
own="bridge roles cli $clients $required"
sums() { (cd "$1" && shasum -a 256 -c SHA256SUMS >/dev/null 2>&1) || no "bad checksums in $1"; }
seat_set() {
    sums "$1"
    optional=
    for unit in $extras; do
        [ ! -e "$1/bin/$unit" ] || optional="$optional $unit"
    done
    for u in $shared $own $optional; do
        [ -x "$1/bin/$u" ] || no "missing $u"
        for part in "bin/$u" "manifests/$u/unit.toml"; do
            sealed "$1" "$part"
        done
    done
}
case $step in
build|pack)
    [ -d "$HOME/queue-builder" ] || no "use the build home"
    [ "$(uname -m)" = arm64 ] || no "build on native arm64"
    [ -d "${1:-}" ] || no "name the set of mac.sh"
    set_=$(cd -P "$1" && pwd)
    seat=$set_/seat
    sums "$set_"
    for extra in $extras; do
        if grep -q "^$extra " "$set_/VERSIONS"; then own="$own $extra"; fi
    done
    if [ "$step" = pack ]; then
        seat_set "$seat"
        for meta in COMMIT VERSIONS; do cmp -s "$set_/$meta" "$seat/$meta" || no "rebuild seat for this set"; done
        tar -C "$seat" -cf - COMMIT VERSIONS bin manifests SHA256SUMS
        exit
    fi
    export CARGO_HOME="$HOME/cargo" PATH="$HOME/toolchain/bin:$SYSTEM:$HOME/.local/bin" CARGO_TARGET_DIR="$set_/target-seat"
    rm -rf "$seat/bin" "$seat/manifests"
    mkdir -p "$seat/bin"
    rm -f "$seat/SHA256SUMS"
    for u in $own; do
        # A build host's set can have the clients already.
        case " $clients " in *" $u "*)
            if [ -e "$set_/bin/$u" ]; then
                sealed "$set_" "bin/$u"
                install -m 700 "$set_/bin/$u" "$seat/bin/$u"
                echo "took $u of the set"
                continue
            fi ;;
        esac
        v=$(sed -n "s/^$u //p" "$set_/VERSIONS")
        [ -n "$v" ] || no "VERSIONS has no $u"
        # Take the artifact of this build only. Two units can call their binary hgl-ai.
        (cd "$set_/src/units/$u" && HGL_AI_BUILD_COMMIT=$v cargo build --release --locked -j "$JOBS" --bins \
            --message-format=json-render-diagnostics >"$seat/.artifacts")
        p=$(jq -ser '[.[] | select(.reason=="compiler-artifact" and .executable != null) | .executable] |
            if length == 1 then .[0] else error("expected one binary") end' "$seat/.artifacts")
        install -m 700 "$p" "$seat/bin/$u"
        echo "built $u at $v"
    done
    rm -f "$seat/.artifacts"
    for u in $shared; do install -m 700 "$set_/bin/$u" "$seat/bin/$u"; done
    for u in $shared $own; do
        mkdir -p "$seat/manifests/$u"
        install -m 600 "$set_/src/units/$u/unit.toml" "$seat/manifests/$u/unit.toml"
    done
    cp "$set_/COMMIT" "$set_/VERSIONS" "$seat/"
    rm -rf "$CARGO_TARGET_DIR"
    (cd "$seat" && find COMMIT VERSIONS bin manifests -type f | LC_ALL=C sort | xargs shasum -a 256 >.sums && mv .sums SHA256SUMS)
    echo "$seat is main $(cat "$seat/COMMIT")"
    exit ;;
esac

[ -d "$HOME/queue-bridge" ] && [ -d "$HOME/logins" ] || no "use the seat home"
launcher=$PARENT/launch-bridge
job=system/org.hgl-ai.v3.bridge
bridge=$HOME/services/bin/bridge
protected=$PARENT/units/bridge
bin=$HOME/.local/bin
cred=$HOME/credentials/bridge.$HOST.cred
forge=$HOME/.config/hgl-v3/forge-read.gitconfig
ready=$HOME/queue-bridge/ready
base=$HOME host=$HOME/host.toml
git_path=
if [ -f "$launcher" ]; then git_path=$(sed -n 's/^service_path=//p' "$launcher"); fi
if [ -z "$git_path" ]; then
    [ -d "$protected" ] || no "missing bootstrap service_path"
    git_path=$SYSTEM
fi
export PATH="$bin/v3/bin:$git_path:$bin:$HOME/.cargo/bin"
pids() {
    all=$(ps -axo pid=,uid=,command=) || return 1
    printf '%s\n' "$all" | awk -v u="$(id -u)" -v p="$bridge" '$2 == u && $3 == p { print $1 }'
}
turns() {
    all=$(ps -axo pid=,uid=,command=) || return 1
    printf '%s\n' "$all" | awk -v u="$(id -u)" '$2 == u && /[ \/]seat-[a-z0-9_-]+ (.* )?run( |$)/ { print $1 }'
}
idle() { run=$(turns) || no "cannot check turns"; [ -z "$run" ] || no "turn running ($run). Hold the host first"; }
job_state() {
    launchctl print "$job" 2>/dev/null | awk '$1=="state" && !s {s=$3 ($4=="" ? "" : " " $4)} END {print s ? s : "not registered"}'
}
# The pair runs the protected binary directly. Its jobs have no queue, and
# both can have a PID while the outgoing slot finishes its work.
bridge_state() {
    slots= running=
    for slot in a b; do
        if info=$(launchctl print "$job-$slot" 2>/dev/null); then
            pid=$(printf '%s\n' "$info" | awk -v exe="$protected/bin/bridge" -v user="$(id -un)" '
                $NF == "{" { depth++; next }
                $1 == "}" { depth--; next }
                depth != 1 || $2 != "=" { next }
                $1 == "program" { program=$3 }
                $1 == "username" { owner=$3 }
                $1 == "pid" && $3 ~ /^[1-9][0-9]*$/ { pid=$3 }
                END { if (program != exe || owner != user) exit 1; print pid }
            ') || no "unexpected job $job-$slot"
            if [ -n "$pid" ]; then
                slots="${slots:+$slots }bridge-$slot"
                running="${running:+$running }$pid"
            fi
        else
            case $? in 3|113|125) ;; *) no "cannot check $job-$slot" ;; esac
        fi
    done
    if [ -d "$protected" ] || [ -n "$slots" ]; then
        bridge=$protected/bin/bridge
        [ -n "$slots" ] || no "no running bridge slot. Check deploy"
    fi
}
reads() {
    bad=0
    for repo in ${REPOS:-hgl-ai}; do
        url=$(printf %s "$CLONE_URL" | sed "s/{repo}/$repo/")
        if GIT_TERMINAL_PROMPT=0 git ls-remote "$url" HEAD >/dev/null 2>&1; then echo "can read $repo"
        else echo "MISSING: forge access for $repo"; bad=1; fi
    done
    return $bad
}
need_set() {
    [ -d "${1:-}" ] || no "name the set at $here/sets/NAME"
    set_=$(cd -P "$1" && pwd)
    seat_set "$set_"
}
table() {
    printf "host = '%s'\nmachine = '%s'\nuser = '%s'\nendpoint = '%s'\n" "$HOST" "$(uname -n)" "$(id -un)" "$ENDPOINT"
    printf "\n[tree]\nclone_url = '%s'\n%s\n" "$CLONE_URL" "${BRANCH_PREFIX:+branch_prefix = '$BRANCH_PREFIX'}"
    for u in cap tree checks cli $clients roles $required; do program "$u" "$u"; done
    for u in $extras; do
        [ ! -x "$set_/bin/$u" ] || program "$u" "$u"
    done
    program "bridge.$HOST" bridge
    if [ "$kind" = agy ]; then printf "[program.seat-agy.settings]\naccount = '%s'\n" "$login"; fi
}
start() {
    if [ -n "$slots" ]; then echo "bridge unchanged ($slots, $running)"; return; fi
    running=$(pids)
    if [ -n "$running" ] && [ -f "$ready" ]; then echo "bridge unchanged ($running)"; return; fi
    "$launcher" start </dev/null
    end=$(($(date +%s) + START_SECONDS))
    one=
    while :; do
        p=$(pids)
        [ -z "$p" ] || [ "$p" != "$one" ] || break
        one=$p
        [ "$(date +%s)" -lt "$end" ] || no "bridge unstable. Run check or stop"
        sleep "$STABLE_SECONDS"
    done
    echo "bridge running ($one)"
}
stop() {
    [ -z "$slots" ] || no "$slots running. Deploy rolls the paired bridge"
    idle
    rm -f "$ready"
    # A second TERM cuts turns off. Keep the PID and start time across retries.
    running=$(pids)
    for p in $running; do
        one="$p $(ps -o lstart= -p "$p" || true)"
        ! grep -qxF "$one" "$here/stopping" 2>/dev/null || continue
        printf '%s\n' "$one" >>"$here/stopping"
        kill -TERM "$p" || true
    done
    end=$(($(date +%s) + STOP_SECONDS))
    while running=$(pids) || no "cannot check processes"; [ -n "$running" ] || [ "$(job_state)" != "not running" ]; do
        [ "$(date +%s)" -lt "$end" ] || no "job still $(job_state). Repeat stop to wait again"
        # launchd can miss that the queue directory is empty, and starts the job again and
        # again: a change in it makes launchd look.
        if [ -z "$running" ]; then
            (: >"${ready%/*}/look") 2>/dev/null || true
            rm -f "${ready%/*}/look"
        fi
        sleep "$RETRY_SECONDS"
    done
    rm -f "$here/stopping"
    echo "bridge stopped"
}

case $step in
reading) [ -n "$ACCOUNT_KIND" ] || usage; seat_reading ;;
put)
    what=${ACCOUNT_KIND:-${1:-}}
    [ ! -t 0 ] || no "put reads stdin"
    case $what in
    set)
        name=${2:?name the set}
        case $name in *[!A-Za-z0-9._-]*|.*) no "use a plain name" ;; esac
        to=$here/sets/$name
        [ ! -e "$to" ] || no "$to exists"
        mkdir -p "$here/sets"
        new=$(mktemp -d "$here/sets/.new.XXXXXX")
        trap 'rm -rf "$new"' EXIT
        tar -C "$new" -xf -
        seat_set "$new"
        mv "$new" "$to"
        echo "$to is main $(cat "$to/COMMIT")" ;;
    *)
        case $what in cred) to=$cred ;; forge) to=$forge ;; *) lookup "$what"; to=$here/$kind-cli ;; esac
        mkdir -p "$(dirname "$to")"
        new=$(mktemp "$to.XXXXXX")
        trap 'rm -f "$new"' EXIT
        cat >"$new"
        [ -s "$new" ] || no "empty input"
        case $what in
        cred) [ ! -e "$to" ] || cmp -s "$new" "$to" || no "another key already exists" ;;
        forge) git config -f "$new" --name-only --get-regexp '^http\..*\.extraheader$' >/dev/null 2>&1 || no "missing forge header" ;;
        *) chmod 700 "$new"; version "$new" "$what" || no "cannot verify $what version" ;;
        esac
        mv "$new" "$to"
        [ "$what" != forge ] || git config --global --get-all include.path 2>/dev/null | grep -qxF "$to" ||
            git config --global --add include.path "$to"
        echo "$what in place" ;;
    esac ;;
check)
    [ $# -eq 0 ] || { need_set "$1"; echo "$set_ is main $(cat "$set_/COMMIT")"; }
    [ -s "$cred" ] && echo "bridge key present" || echo "MISSING: put cred"
    reads || true
    for target in ${ACCOUNT_KIND:-agy codex}; do
        select_login "$target"
        if [ -x "$cli" ]; then
            said=$(version "$cli" "$kind") || no "cannot verify $cli"
            echo "$cli: $said"
        elif [ -f "$here/$kind-cli" ]; then echo "$kind ready for add"
        else echo "MISSING: put $kind"; fi
        signed && echo "$login registered" || echo "$login unregistered"
    done
    bridge_state
    if [ -n "$slots" ]; then
        echo "launch job $slots running, process $running, turns $(turns)"
    else
        echo "launch job $(job_state), requested $([ -e "$ready" ] && echo yes || echo no), process $(pids), turns $(turns)"
    fi
    [ ! -f "$here/set" ] || echo "staged $(cat "$here/set"), main $(cat "$(cat "$here/set")/COMMIT")"
    [ ! -f "$host" ] || HGL_AI_HOST_FILE="$host" "$bridge" health || true ;;
add)
    need_set "${1:-}"
    select_login "${ACCOUNT_KIND:-${2:-agy}}"
    [ -x "$set_/bin/seat-$kind" ] || no "set lacks seat-$kind"
    [ -s "$cred" ] || no "first put cred"
    reads || no "first put forge for REPOS"
    bridge_state
    if [ -n "$slots" ]; then
        cmp -s "$set_/bin/bridge" "$bridge" || no "$slots running. Deploy rolls the bridge program"
    else
        [ "$(job_state)" != "not registered" ] || no "missing bootstrap job $job"
        running=$(pids)
        cmp -s "$set_/bin/bridge" "$bridge" || { [ -z "$running" ] && [ ! -e "$ready" ]; } ||
            no "bridge differs. Hold, stop, then add"
    fi
    idle
    if [ ! -f "$marker" ] && { [ "$kind" != agy ] || [ ! -f "$here/placed" ]; }; then
        [ ! -e "$cli" ] && [ ! -L "$cli" ] || no "unmanaged $cli"
        [ -f "$here/$kind-cli" ] || no "first put $kind"
        mkdir -p "$bin"
        install -m 700 "$here/$kind-cli" "$cli.new"
        mv "$cli.new" "$cli"
        touch "$marker"
    fi
    # Another copy may be in Homebrew's folder, which is searched for Git: links in the first folder win over it.
    mkdir -p "$bin/v3/bin"
    for f in "$cli" "$bin/$kind"-*; do
        if [ -f "$f" ]; then ln -sfn "$f" "$bin/v3/bin/${f##*/}"; fi
    done
    [ "$(command -v "$kind")" -ef "$cli" ] || no "$cli is missing or shadowed on the bridge PATH"
    said=$(version "$cli" "$kind") || no "cannot verify $cli"
    echo "$cli: $said"
    table >"$here/table.toml"
    "$set_/bin/install" install stage <"$here/table.toml"
    if [ "$(cat "$here/set" 2>/dev/null)" != "$set_" ]; then
        [ ! -f "$here/set" ] || cp "$here/set" "$here/set.before"
        printf '%s\n' "$set_" >"$here/set"
    fi
    start
    owner_line
    echo "Then release the host and run rules for $login" ;;
start) [ -f "$here/set" ] || no "nothing staged"; bridge_state; start ;;
stop) bridge_state; stop ;;
doctor) [ -f "$here/set" ] || no "nothing staged"; "$(cat "$here/set")/bin/install" doctor ;;
away) select_login "${ACCOUNT_KIND:-${1:-}}"; unregister ;;
*) usage ;;
esac
