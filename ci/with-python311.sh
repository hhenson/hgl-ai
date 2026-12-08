#!/bin/sh
# macOS can put its system Python ahead of a newer python3 on PATH.
remaining_path=${PATH}:
while [ -n "$remaining_path" ]; do
  directory=${remaining_path%%:*}
  remaining_path=${remaining_path#*:}
  python=${directory:-.}/python3
  if [ -x "$python" ] && "$python" -I -S -c 'import sys; import tomllib; sys.exit(sys.version_info < (3, 11))' 2>/dev/null; then
    exec "$python" "$@"
  fi
done

echo 'Python 3.11 or newer is required. Put a compatible python3 on PATH.' >&2
exit 1
