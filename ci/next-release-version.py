#!/usr/bin/env python3
"""Print the next YEAR.MONTH.COUNT version from local Git tags, using UTC."""

from datetime import datetime, timezone
import re
import subprocess


def main():
    now = datetime.now(timezone.utc)
    prefix = f"{now.year}.{now.month}."
    tags = subprocess.check_output(
        ["git", "tag", "--list", "--no-column", f"{prefix}*"],
        encoding="utf-8",
        errors="replace",
    )
    counts = (tag.removeprefix(prefix) for tag in tags.splitlines())
    last = max((int(count) for count in counts if re.fullmatch(r"[1-9][0-9]*", count)), default=0)
    print(f"{prefix}{last + 1}")


if __name__ == "__main__":
    main()
