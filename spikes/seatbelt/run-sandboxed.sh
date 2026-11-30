#!/bin/sh
# Assemble a profile and run a command under it.
# Usage: run-sandboxed.sh builder-step|seat local|proxy|seat -- COMMAND...
# Environment (real paths): HGL_SB_WORK, HGL_SB_CACHE, HGL_SB_TOOLS; for a
# seat also HGL_SB_CLI_STATE and HGL_SB_HUB_CONFIG. Optional: HGL_SB_PROXY_PORT
# (default 3128), HGL_SB_HUB_PORT (default 4222).
set -eu
here=$(cd "$(dirname "$0")" && pwd)
role=$1; net=$2; shift 2
[ "$1" = "--" ] && shift
: "${TMPDIR:?set TMPDIR to the scratch directory of the run}"
tmp=$(/bin/realpath "$TMPDIR")
profile=$(/usr/bin/mktemp "$tmp/profile.XXXXXX")
cat "$here/common.sb" "$here/role-$role.sb" "$here/net-$net.sb" "$here/deny-last.sb" > "$profile"
set -- -f "$profile" \
  -D "TMP=$tmp" \
  -D "DARWIN_TMP=$(/bin/realpath "$(/usr/bin/getconf DARWIN_USER_TEMP_DIR)")" \
  -D "DARWIN_CACHE=$(/bin/realpath "$(/usr/bin/getconf DARWIN_USER_CACHE_DIR)")" \
  -D "WORK=$(/bin/realpath "$HGL_SB_WORK")" \
  -D "CACHE=$(/bin/realpath "$HGL_SB_CACHE")" \
  -D "TOOLS=$(/bin/realpath "$HGL_SB_TOOLS")" \
  -D "PROXY_PORT=${HGL_SB_PROXY_PORT:-3128}" \
  -D "HUB_PORT=${HGL_SB_HUB_PORT:-4222}" \
  -D "CLI_STATE=$(/bin/realpath "${HGL_SB_CLI_STATE:-$tmp}")" \
  -D "HUB_CONFIG=$(/bin/realpath "${HGL_SB_HUB_CONFIG:-$tmp}")" \
  "$@"
exec /usr/bin/sandbox-exec "$@"
