#!/bin/sh
# Review and run once as owner. Requires existing dedicated users, their
# shared places group, and a reviewed confined turn launcher in the second home.
set -efu
umask 077
PATH=/usr/bin:/bin:/usr/sbin:/sbin
export PATH
[ "$(id -u)" = 0 ]
[ "$(id -u @BRIDGE@)" != 0 ]
[ "$(id -u @USER@)" != 0 ]
[ "$(id -u @BRIDGE@)" != "$(id -u @USER@)" ]
for user in @BRIDGE@ @USER@; do
    id -Gn "$user" | tr ' ' '\n' | grep -qx hgl-v3-places
done
base=/usr/local/libexec
rule=/etc/sudoers.d/hgl-v3-@USER@
# Both destinations must already have protected, root-owned parents.
for dir in /usr /usr/local "$base" /etc/sudoers.d; do
    [ ! -L "$dir" ]
    stat -c '%u %a' "$dir" 2>/dev/null || stat -f '%u %Lp' "$dir"
done | awk '!( $1 == 0 && $2 ~ /^7[05][05]$/ ) { exit 1 } END { if (NR != 4) exit 1 }'
tmp=$(mktemp -d "$base/.seat.XXXXXXXX")
trap 'rm -rf "$tmp"' EXIT
cat > "$tmp/seat" <<'SEAT'
#!/bin/sh -p
set -efu
umask 077
PATH=/usr/bin:/bin:/usr/sbin:/sbin
export PATH
[ "$(id -u)" != 0 ]
cd -P "$HOME"
case "$1" in claude|agy|kimi|codex) runtime=$1 ;; *) exit 1 ;; esac
shift
exe="$HOME/bin/seat-$runtime"
export HGL_AI_HOST_FILE="$HOME/host.toml"
case "$1" in
    describe) [ "$#" = 2 ] && [ "$2" = --json ] || exit 1
        exec "$exe" "$@" ;;
    usage) [ "$#" = 4 ] && [ "$2" = --account ] && [ "$4" = --json ] || exit 1
        case "$3" in ''|*[!a-z0-9_-]*|-*|_*) exit 1 ;; esac
        exec "$exe" "$@" ;;
    run) exec "$HOME/bin/confined-turn" "$runtime" "$@" ;;
    login)
        [ "$#" = 3 ]
        case "$2" in ''|*[!a-z0-9_-]*|-*|_*) exit 1 ;; esac
        [ "${#2}" -le 32 ]
        case "$3" in pasted|device) ;; *) exit 1 ;; esac
        [ -d logins ] && [ ! -L logins ] || exit 1
        mkdir -p "logins/$2"
        [ ! -L "logins/$2" ]
        req=$(mktemp "$HOME/logins/.request.XXXXXXXX")
        trap 'rm -f "$req"' EXIT
        printf '{"account":"%s","by":"%s"}\n' "$2" "$3" > "$req"
        "$exe" login --request "$req" --json ;;
    *) exit 1 ;;
esac
SEAT
printf '%s\n' '@BRIDGE@ ALL=(@USER@) NOPASSWD: /usr/local/libexec/hgl-v3-seat' > "$tmp/rule"
visudo -cf "$tmp/rule"
publish() {
    if [ -e "$2" ] || [ -L "$2" ]; then
        [ -f "$2" ] && [ ! -L "$2" ] && cmp "$1" "$2" || exit 1
        owner_mode=$(stat -c '%u %a' "$2" 2>/dev/null || stat -f '%u %Lp' "$2")
        [ "$owner_mode" = "0 $3" ] || exit 1
    else
        chmod "$3" "$1"
        ln "$1" "$2"
    fi
}
publish "$tmp/seat" "$base/hgl-v3-seat" 755
publish "$tmp/rule" "$rule" 440
