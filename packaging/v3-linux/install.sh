#!/bin/sh
# Run on the operator workstation. ssh joins the remote words with spaces.
set -efu
umask 077
die() { echo "v3-linux: $*" >&2; exit 1; }
[ "$#" -eq 5 ] || die 'usage: install.sh prepare|apply|verify SSH_ALIAS ACCOUNT REMOTE_BINARY PROFILE'
mode=$1
target=$2
account=$3
program=$4
profile=$5
case $mode in prepare|apply|verify) ;; *) die 'unknown operation' ;; esac
case $target in ''|-*|*[!a-zA-Z0-9_.-]*) die 'use an SSH config alias' ;; esac
case $account in root|''|[!a-z_]*|*[!a-z0-9_-]*) die 'invalid service account' ;; esac
case $program in /*/hgl-v3-linux) ;; *) die 'absolute installer path required' ;; esac
case $program in *[!a-zA-Z0-9_./-]*|*/../*|*/./*|*//*) die 'unsafe installer path' ;; esac
case $profile in /*) ;; *) die 'absolute profile path required' ;; esac
[ -f "$profile" ] && [ ! -L "$profile" ] || die "expected a regular operator profile"
exec 3< "$profile"
case $(uname -s) in
    Darwin) owner_mode=$(stat -f '%u %Lp' <&3) ;;
    Linux) owner_mode=$(stat -Lc '%u %a' /proc/self/fd/3) ;;
    *) die 'unsupported operator platform' ;;
esac
[ -f /dev/fd/3 ] && [ "$owner_mode" = "$(id -u) 600" ] ||
    die 'expected a private operator profile'
exec ssh -T -o BatchMode=yes -o StrictHostKeyChecking=yes "$target" \
    sudo -n -H -u "$account" -- /usr/bin/env -i PATH=/usr/bin:/bin:/usr/sbin:/sbin "$program" "$mode" <&3 3<&-
