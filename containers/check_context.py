#!/usr/bin/env python3
"""Build hgl-ai from the role image's filtered container context."""

import argparse
import os
from pathlib import Path
import shutil
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parent.parent


def null_paths(output):
    return {os.fsdecode(path) for path in output.split(b"\0") if path}


def included_files(root):
    tracked = null_paths(subprocess.check_output(["git", "ls-files", "--cached", "-z"], cwd=root))
    ignored = null_paths(subprocess.check_output(
        ["git", "ls-files", "--cached", "--ignored",
         "--exclude-from=" + str(root / "containers/context.ignore"), "-z"],
        cwd=root,
    ))
    return sorted(tracked - ignored)


def copy_context(root, context):
    files = included_files(root)
    for relative in files:
        destination = context / relative
        destination.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(root / relative, destination)
    return files


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("root", nargs="?", type=Path, default=ROOT)
    args = parser.parse_args()
    root = args.root.resolve()
    with tempfile.TemporaryDirectory(prefix="role-image-context-") as tmp:
        context = Path(tmp) / "context"
        context.mkdir()
        files = copy_context(root, context)
        print(f"role image context: {len(files)} files", flush=True)
        subprocess.run(["cargo", "build", "--locked", "-p", "hgl-ai"], cwd=context, check=True)


if __name__ == "__main__":
    main()
