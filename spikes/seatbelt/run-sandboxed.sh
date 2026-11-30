#!/bin/sh
# Assemble a profile and run a command under it.
# Usage: run-sandboxed.sh builder-step|seat local|proxy|seat -- COMMAND...
# Environment (real or resolvable paths): HGL_SB_WORK, HGL_SB_CACHE, and
# HGL_SB_TOOLS, a colon-separated list of read-only toolchain roots (rustup,
# cargo bin, Homebrew prefixes). For a seat also HGL_SB_CLI_STATE and
# HGL_SB_HUB_CONFIG. Optional: HGL_SB_PROXY_PORT (default 3128),
# HGL_SB_HUB_PORT (default 4222).
# Single-user mode (the step runs under the owner's uid): set HGL_SB_DARWIN_TMP
# and HGL_SB_DARWIN_CACHE to per-run directories, because the per-user ones
# are then the owner's own; and HGL_SB_EXTRA to a profile part that is
# appended after deny-last.sb. Every profile also gets USER_DARWIN_TMP, the
# real per-user temp directory, and USER_DARWIN_TMP_RE, the same path escaped
# for an SBPL regex; single-user.sb uses them (clang's temporary files).
# The command gets its own HOME: a fresh directory in the scratch area for a
# builder step, the CLI state directory for a seat. The real home is not
# readable inside the profile, and some tools (git) fail on EPERM there.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
role=$1; net=$2; shift 2
[ "$1" = "--" ] && shift
: "${TMPDIR:?set TMPDIR to the scratch directory of the run}"
tmp=$(/bin/realpath "$TMPDIR")
profile=$(/usr/bin/mktemp "$tmp/profile.XXXXXX")
# SBPL string literal: escape backslash and double quote.
sbpl_str() { printf '"%s"' "$(printf '%s' "$1" | /usr/bin/sed 's/[\\"]/\\&/g')"; }
{
  cat "$here/common.sb" "$here/role-$role.sb"
  echo "; Generated: read-only toolchain roots from HGL_SB_TOOLS."
  old_ifs=$IFS; IFS=:
  for p in ${HGL_SB_TOOLS:?set HGL_SB_TOOLS}; do
    [ -n "$p" ] || continue
    rp=$(/bin/realpath "$p") || { echo "run-sandboxed: no such tools root" >&2; exit 2; }
    q=$(sbpl_str "$rp")
    # printf, not echo: macOS /bin/sh echo expands backslash escapes.
    printf '(allow file-read* (subpath %s))\n' "$q"
    printf '(allow file-read-metadata (path-ancestors %s))\n' "$q"
  done
  IFS=$old_ifs
  cat "$here/net-$net.sb" "$here/deny-last.sb"
  [ -z "${HGL_SB_EXTRA:-}" ] || cat "$HGL_SB_EXTRA"
} > "$profile"
cli_state=$(/bin/realpath "${HGL_SB_CLI_STATE:-$tmp}")
if [ "$role" = seat ]; then
  HOME=$cli_state
else
  HOME=$(/usr/bin/mktemp -d "$tmp/home.XXXXXX")
fi
export HOME
user_dtmp=$(/bin/realpath "$(/usr/bin/getconf DARWIN_USER_TEMP_DIR)")
set -- -f "$profile" \
  -D "TMP=$tmp" \
  -D "DARWIN_TMP=$(/bin/realpath "${HGL_SB_DARWIN_TMP:-$(/usr/bin/getconf DARWIN_USER_TEMP_DIR)}")" \
  -D "DARWIN_CACHE=$(/bin/realpath "${HGL_SB_DARWIN_CACHE:-$(/usr/bin/getconf DARWIN_USER_CACHE_DIR)}")" \
  -D "USER_DARWIN_TMP=$user_dtmp" \
  -D "USER_DARWIN_TMP_RE=$(printf '%s' "$user_dtmp" | /usr/bin/sed 's/[][\\.^$*+?(){}|]/\\&/g')" \
  -D "WORK=$(/bin/realpath "$HGL_SB_WORK")" \
  -D "CACHE=$(/bin/realpath "$HGL_SB_CACHE")" \
  -D "PROXY_PORT=${HGL_SB_PROXY_PORT:-3128}" \
  -D "HUB_PORT=${HGL_SB_HUB_PORT:-4222}" \
  -D "CLI_STATE=$cli_state" \
  -D "HUB_CONFIG=$(/bin/realpath "${HGL_SB_HUB_CONFIG:-$tmp}")" \
  "$@"
exec /usr/bin/sandbox-exec "$@"
