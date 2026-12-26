#!/bin/sh
# One login at a time. macbridge.sh contains the kind table and shared operations.
set -eu
[ $# -ge 3 ] || { echo 'usage: account.sh KIND LOGIN check|add|rules|set|back|away|hold|release|put [SET]' >&2; exit 2; }
export ACCOUNT_KIND=$1 ACCOUNT_LOGIN=$2
step=$3
shift 3
case $step in
    check|add|put|rules|set|back|away|hold|release) ;;
    *) exit 2 ;;
esac
exec sh "$(dirname "$0")/macbridge.sh" "$step" "$@"
