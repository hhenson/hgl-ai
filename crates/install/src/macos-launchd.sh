loaded() {
    if sudo launchctl print "$1" >/dev/null 2>&1; then return 0; else status=$?; fi
    # launchctl's missing service/domain (including an offline GUI session).
    case "$status" in 3|113|125) return 1;; *) fail "cannot inspect $1 (exit $status)";; esac
}

reject_other_label() {
    [ ! -e "$2" ] && [ ! -L "$2" ] && ! loaded "system/$1" ||
        fail "launchd label $1 appeared; regenerate the install script"
}
