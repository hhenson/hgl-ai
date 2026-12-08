#!/bin/sh
# macOS can put its system Python ahead of a newer python3 on PATH.
minimum_version=3.12
remaining_path=${PATH}:
while [ -n "$remaining_path" ]; do
  directory=${remaining_path%%:*}
  remaining_path=${remaining_path#*:}
  python=${directory:-.}/python3
  if [ -x "$python" ] && "$python" -I -S -c \
    'import sys; sys.exit(sys.version_info[:2] < tuple(map(int, sys.argv[1].split("."))))' \
    "$minimum_version" 2>/dev/null; then
    exec "$python" "$@"
  fi
done

printf 'Python %s or newer is required. Put a compatible python3 on PATH.\n' "$minimum_version" >&2
exit 1
