#!/usr/bin/env python3
"""Build hgl-ai from the role image's filtered container context."""

import argparse
from dataclasses import dataclass
import os
from pathlib import Path
import posixpath
import re
import shutil
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parent.parent


@dataclass(frozen=True)
class Rule:
    exclusion: bool
    regex: re.Pattern


def compile_pattern(pattern):
    expression = "^"
    i = 0
    while i < len(pattern):
        char = pattern[i]
        i += 1
        if char == "*":
            if i < len(pattern) and pattern[i] == "*":
                i += 1
                if i < len(pattern) and pattern[i] == "/":
                    i += 1
                expression += ".*" if i == len(pattern) else "(.*/)?"
            else:
                expression += "[^/]*"
        elif char == "?":
            expression += "[^/]"
        elif char in ".$":
            expression += "\\" + char
        elif char == "\\":
            if i == len(pattern):
                raise ValueError("trailing escape in context pattern")
            expression += "\\" + pattern[i]
            i += 1
        else:
            expression += char
    return re.compile(expression + "(/.*)?$")


def parse_rules(lines):
    rules = []
    for line in lines:
        pattern = line.strip()
        if not pattern:
            continue
        pattern = posixpath.normpath(pattern)
        exclusion = pattern.startswith("!")
        if exclusion:
            if pattern == "!":
                raise ValueError("illegal exclusion pattern: !")
            pattern = posixpath.normpath(pattern[1:]).lstrip("/")
        rules.append(Rule(exclusion, compile_pattern(pattern)))
    return rules


def ignored(path, rules):
    path = posixpath.normpath(path)
    if path == ".":
        return False
    matched = False
    for rule in rules:
        if rule.regex.match(path):
            matched = not rule.exclusion
    return matched


def included_files(root):
    rules = parse_rules((root / "containers/context.ignore").read_text().splitlines())
    included = []
    for directory, dirnames, filenames in os.walk(root):
        directory = Path(directory)
        dirnames[:] = sorted(name for name in dirnames if directory != root or name != ".git")
        names = filenames + [name for name in dirnames if (directory / name).is_symlink()]
        for name in names:
            relative = (directory / name).relative_to(root).as_posix()
            if relative != ".git" and not ignored(relative, rules):
                included.append(relative)
    return sorted(included)


def copy_context(root, context):
    files = included_files(root)
    for relative in files:
        destination = context / relative
        destination.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(root / relative, destination, follow_symlinks=False)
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
