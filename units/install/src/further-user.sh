#!/bin/sh
# Owner runs this script with the reviewed hgl-ai-install executable as $1.
set -efu
umask 077
PATH=/usr/bin:/bin:/usr/sbin:/sbin
export PATH
[ "$(id -u)" = 0 ]
[ "$#" = 1 ]
[ "$(id -u @BRIDGE@)" != 0 ]
[ "$(id -u @USER@)" != 0 ]
[ "$(id -u @BRIDGE@)" != "$(id -u @USER@)" ]
for user in @BRIDGE@ @USER@; do
    id -Gn "$user" | tr ' ' '\n' | grep -qx hgl-v3-places
done
base=/usr/local/libexec
rules=/etc/sudoers.d
rule=$rules/hgl-v3-@USER@
places=@PLACES@
owner_mode() {
    stat -c '%u %a' "$1" 2>/dev/null || stat -f '%u %Lp' "$1"
}
protected() {
    [ -d "$1" ] && [ ! -L "$1" ] || exit 1
    case "$(owner_mode "$1")" in "0 7"[05][05]) ;; *) exit 1 ;; esac
}
for dir in /usr /usr/local "$base" "$rules"; do protected "$dir"; done
tmp=$(mktemp -d "$base/.seat.XXXXXXXX")
trap 'rm -rf "$tmp"' EXIT
policy=$(mktemp -d "$rules/.seat.XXXXXXXX")
trap 'rm -rf "$tmp" "$policy"' EXIT
cat < "$1" > "$tmp/seat"
if command -v sha256sum >/dev/null; then
    sum=$(sha256sum < "$tmp/seat")
else
    sum=$(shasum -a 256 < "$tmp/seat")
fi
[ "${sum%% *}" = '@DIGEST@' ]
printf '%s\n' 'Defaults!/usr/local/libexec/hgl-v3-seat env_reset,always_set_home,!setenv' \
    '@BRIDGE@ ALL=(@USER@) NOPASSWD: NOSETENV: /usr/local/libexec/hgl-v3-seat' > "$policy/rule"
visudo -cf "$policy/rule"
# The private homes stay 0700. Only the bridge creates top-level places.
for dir in /opt /opt/hgl-v3; do
    if [ ! -e "$dir" ]; then mkdir -m 755 "$dir"; fi
    protected "$dir"
done
bridge=$(id -u @BRIDGE@)
# An interrupted run leaves the new directory empty with mode 700, before
# or after its chown. Finish only that one.
group_of() { stat -c %G "$1" 2>/dev/null || stat -f %Sg "$1"; }
unfinished() {
    [ -d "$1" ] && [ ! -L "$1" ] || return 1
    # The word shows that the listing ended and keeps any newline before it.
    found=$(ls -A "$1" && echo end) && [ "$found" = end ] || return 1
    case "$(owner_mode "$1")" in
    "0 700") ;;
    "$bridge 700") [ "$(group_of "$1")" = hgl-v3-places ] ;;
    *) return 1 ;;
    esac
}
if [ ! -e "$places" ]; then mkdir -m 700 "$places"; fi
if unfinished "$places"; then
    chown @BRIDGE@:hgl-v3-places "$places"
    chmod @REGISTRY_MODE@ "$places"
fi
# Say each condition that the places do not meet.
wrong=
add() { wrong="${wrong:+$wrong, and }$1"; }
if [ -L "$places" ]; then
    add "it is a link"
elif [ ! -d "$places" ]; then
    add "it is not a folder"
fi
has_group=$(group_of "$places") || has_group=unknown
[ "$has_group" = hgl-v3-places ] || add "its group is $has_group, not hgl-v3-places"
has=$(owner_mode "$places") || has="unknown unknown"
[ "${has% *}" = "$bridge" ] || add "UID ${has% *} owns it, not $bridge"
[ "${has#* }" = @REGISTRY_MODE@ ] || add "its mode is ${has#* }, not @REGISTRY_MODE@"
if [ -n "$wrong" ]; then
    echo "unsafe task places: $places: $wrong" >&2
    exit 1
fi
publish() {
    if [ -e "$2" ] || [ -L "$2" ]; then
        [ -f "$2" ] && [ ! -L "$2" ] && cmp "$1" "$2" || exit 1
        [ "$(owner_mode "$2")" = "0 $3" ] || exit 1
    else
        chmod "$3" "$1"
        ln "$1" "$2"
    fi
}
publish "$tmp/seat" "$base/hgl-v3-seat" 755
publish "$policy/rule" "$rule" 440
