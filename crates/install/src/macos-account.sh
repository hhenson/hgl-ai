check_home_parent() {
    parent=${1%/*}
    [ -n "$parent" ] || parent=/
    while [ "$parent" != / ]; do
        [ -d "$parent" ] && [ ! -L "$parent" ] && [ "$(stat -f %u "$parent")" = 0 ] ||
            fail "home parent must be a root-owned directory: $parent"
        mode=$(stat -f %Lp "$parent")
        [ "$((0$mode & 022))" = 0 ] || fail "home parent is writable: $parent"
        parent=${parent%/*}
        [ -n "$parent" ] || parent=/
    done
}

# `sysadminctl -roleAccount` refuses a role account without a UID in 450-499
# (hgl-ai#1252). Given the account list, print the first free UID, or nothing.
free_role_uid() {
    printf '%s\n' "$1" | awk '
        $2 >= 450 && $2 <= 499 { used[$2] = 1 }
        END {
            for (uid = 450; uid <= 499; uid++)
                if (!used[uid]) { print uid; exit }
            exit 1
        }'
}
