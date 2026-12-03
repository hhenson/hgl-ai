#!/usr/bin/env python3
"""Reject deployment literals not accounted for by the reviewed #839 baseline."""

from __future__ import annotations

import argparse
from collections import Counter, defaultdict
from dataclasses import dataclass
import ipaddress
from pathlib import Path, PurePosixPath
import re
import subprocess
import sys

AUDIT = "00e74582edb1f00c4e75eef6c2b420184e09b6f3"
BASELINE = "ci/deployment-literals.tsv"
GENERATED = "crates/console/web/dist/"
WEB_SOURCE = "crates/console/web/src/"
TOOL_FILES = {BASELINE, "ci/check-deployment-literals.py", "ci/test_deployment_literals.py"}
TEXT_SUFFIXES = {
    ".css", ".html", ".js", ".json", ".jsonl", ".md", ".py", ".rb", ".rs",
    ".sb", ".sh", ".toml", ".tmpl", ".ts", ".tsx", ".txt", ".yaml", ".yml",
}
SOURCE_EXTENSIONS = {"rs", "ts", "tsx", "js", "py", "css", "html", "json", "toml", "md", "sh"}
SYNTHETIC_TLDS = {"example", "invalid", "test"}
DOMAIN_TLDS = {
    "ai", "biz", "cloud", "cn", "co", "com", "de", "fr",
    "io", "jp", "me", "net", "org", "rs", "systems", "uk", "us", "xyz",
    *SYNTHETIC_TLDS,
}
URL = re.compile(r"(?i)\b(?:https?|wss?|ssh|git|nats)://([^\s/<>\"'`\\]+)")
SSH_AUTHORITY = re.compile(r"(?i)\b(?:git|ssh)@([a-z0-9][a-z0-9.-]*(?::[1-9][0-9]{0,4})?)")
LOCALHOST = re.compile(r"(?i)(?<![a-z0-9_.-])(localhost(?::[1-9][0-9]{0,4})?)(?![a-z0-9_-])")
DOMAIN = re.compile(
    r"(?i)(?<![a-z0-9_.-])((?:[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?\.)+"
    r"(?:[a-z]{2,63})(?::[1-9][0-9]{0,4})?)(?![a-z0-9_-])"
)
DOMAIN_SUFFIX = re.compile(r"(?i)(?<![a-z0-9_-])((?:\.[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?){2,})(?![a-z0-9_-])")
IP = re.compile(r"(?<![a-z0-9_.-])((?:[0-9]{1,3}\.){3}[0-9]{1,3}(?::[1-9][0-9]{0,4})?)(?![a-z0-9_.-])")
HOME = re.compile(r"(?<![a-z0-9_.-])((?:~|/(?:home|Users)/[^\s/<>\"'`\[]+|/root|/(?:var/lib|Library)/[^\s/<>\"'`\[]+|[a-z]:\\Users\\[^\s\\<>\"'`\[]+)(?:[/\\][^\s<>\"'`\[]*)?)", re.I)
OWNER_FIELD = re.compile(
    r"(?i)\b(?:default_)?(?:github_)?(?:code_)?owner\b\s*(?::\s*[a-z0-9_<>, &'-]+)?(?:=|:)\s*[\"']([a-z][a-z0-9_-]{0,100})[\"']"
)
SEAT = re.compile(r"([\"'`])((?:linux|mac|win)[0-9]+|[wr][0-9]+)\1", re.I)
QUOTED_ROLE = re.compile(r"([\"'`])(controller|triage|architect|coord)\1", re.I)
SEAT_FIELD = re.compile(
    r"(?i)\b(?:seat|recipient|sender|controller|coordinator)(?:_seat)?\b\s*(?::\s*[a-z0-9_<>, &'-]+)?(?:=|:)\s*[\"']([a-z][a-z0-9_-]{0,100})[\"']"
)
MODEL_FIELD = re.compile(
    r"(?i)\bmodel\b\s*(?::\s*[a-z0-9_<>, &'-]+)?(?:=|:)\s*[\"']([a-z][a-z0-9./_-]{0,100})[\"']"
)
CODEOWNER = re.compile(r"(?<![a-z0-9_-])@([a-z0-9][a-z0-9-]{0,100})(?![a-z0-9_-])", re.I)
KNOWN_PORT = re.compile(r"(?<![0-9]):(22|443|3128|4222|4223|8443)(?![0-9])")
NAMED_PORT = re.compile(
    r"(?i)\b[a-z_]*(?:port|listen|endpoint)[a-z_]*\s*(?::\s*[a-z0-9_<>, &'-]+)?(?:=|:)\s*[\"']?([1-9][0-9]{1,4})(?![0-9.])"
)
URL_OWNER = re.compile(
    r"(?i)\b(?:https?|ssh|git)://[^\s/<>\"'`\\]+/([a-z0-9][a-z0-9_-]{0,100})/[^\s<>\"'`]+"
)
NON_OWNERS = {
    "api", "assets", "archive", "archives", "auth", "blobs", "css2", "docs", "download",
    "coding", "downloads", "en", "guide", "latest", "login", "o", "oauth", "oauth2", "organizations", "orgs", "questions",
    "reference", "releases", "repos", "repositories", "strings", "ubuntu", "uploads", "users", "v1", "v2", "www",
}
KNOWN_OWNER = re.compile(r"(?<![a-z0-9_-])(hhenson)(?![a-z0-9_-])", re.I)
RAW_STRING = re.compile(r"(?:b?r)(#+)?\"")
LIFETIME = re.compile(r"'[a-zA-Z_][a-zA-Z0-9_]*\b(?!')")


@dataclass(frozen=True)
class Entry:
    path: str
    literal: str
    count: int
    disposition: str
    reason: str


@dataclass(frozen=True)
class Finding:
    path: str
    line: int
    category: str
    literal: str


def normalize(text: str) -> str:
    return text.replace(r"\.", ".").replace(r"\/", "/").replace("[.]", ".")


def synthetic(literal: str) -> bool:
    value = literal.lower().rstrip(".,;:")
    if any(marker in value for marker in ("$", "{", "}", "<", ">", "[", "]")):
        return True
    if value in {"~", "~/"}:
        return True
    host = value.rsplit("@", 1)[-1].split(":", 1)[0]
    if any(host == suffix or host.endswith("." + suffix) for suffix in ("example.com", "example.net", "example.org")):
        return True
    labels = host.split(".")
    if labels[-1] in SYNTHETIC_TLDS or any(label == "example" or label.endswith("-example") for label in labels):
        return True
    try:
        address = ipaddress.ip_address(host)
    except ValueError:
        pass
    else:
        return any(address in ipaddress.ip_network(network) for network in ("192.0.2.0/24", "198.51.100.0/24", "203.0.113.0/24"))
    if value.startswith(("/", "~")):
        parts = set(PurePosixPath(value).parts)
        return bool(parts & {"example", "examples", "fixture", "fixtures", "<home>", "{home}", "$HOME"})
    return False


def trim_path(value: str) -> str:
    return value.rstrip(".,;:!?)]}")


def findings(path: str, text: str, generated: bool = False) -> list[Finding]:
    result: list[Finding] = []

    def add(match: re.Match, category: str, literal: str):
        literal = trim_path(literal)
        if literal and not synthetic(literal):
            result.append(Finding(path, text.count("\n", 0, match.start()) + 1, category, literal))

    for match in URL.finditer(text):
        authority = match.group(1).rstrip(".,;:")
        add(match, "authority", authority.lower())
    if not generated:
        for match in DOMAIN.finditer(text):
            literal = match.group(1).lower()
            tld = literal.split(":", 1)[0].split(".")[-1]
            if tld in DOMAIN_TLDS and tld not in SOURCE_EXTENSIONS:
                add(match, "host", literal)
        for match in DOMAIN_SUFFIX.finditer(text):
            literal = match.group(1).lower()
            if literal.rsplit(".", 1)[-1] in DOMAIN_TLDS:
                add(match, "host", literal)
        for match in URL_OWNER.finditer(text):
            owner = match.group(1)
            if owner.lower() not in NON_OWNERS and not synthetic(owner):
                add(match, "owner", owner)
        for match in OWNER_FIELD.finditer(text):
            if not synthetic(match.group(1)):
                add(match, "owner", match.group(1))
        for match in SEAT_FIELD.finditer(text):
            add(match, "seat", match.group(1))
        for match in MODEL_FIELD.finditer(text):
            add(match, "model", match.group(1))
        for regex, category in ((SSH_AUTHORITY, "authority"), (LOCALHOST, "host")):
            for match in regex.finditer(text):
                add(match, category, match.group(1).lower())
        if path == ".github/CODEOWNERS":
            for match in CODEOWNER.finditer(text):
                add(match, "owner", match.group(1))
    rules = [(IP, "address", 1), (HOME, "home", 1), (KNOWN_OWNER, "owner", 1)]
    if not generated:
        rules.extend(((SEAT, "seat", 2), (QUOTED_ROLE, "seat", 2)))
    for regex, category, group in rules:
        for match in regex.finditer(text):
            add(match, category, match.group(group))
    if not generated:
        for regex in (KNOWN_PORT, NAMED_PORT):
            for match in regex.finditer(text):
                add(match, "port", match.group(1))
    return result


def mask_rust_tests(text: str) -> str:
    masked = list(text)
    i = 0
    block_depth = 0
    raw_hashes = None
    while i < len(text):
        if block_depth:
            masked[i] = " " if text[i] != "\n" else "\n"
            if text.startswith("/*", i):
                masked[i:i + 2] = "  "
                block_depth += 1
                i += 2
            elif text.startswith("*/", i):
                masked[i:i + 2] = "  "
                block_depth -= 1
                i += 2
            else:
                i += 1
            continue
        if raw_hashes is not None:
            end = '"' + "#" * raw_hashes
            if text.startswith(end, i):
                for j in range(i, i + len(end)):
                    masked[j] = " "
                i += len(end)
                raw_hashes = None
            else:
                masked[i] = " " if text[i] != "\n" else "\n"
                i += 1
            continue
        if text.startswith("//", i):
            end = text.find("\n", i)
            end = len(text) if end < 0 else end
            masked[i:end] = " " * (end - i)
            i = end
            continue
        if text.startswith("/*", i):
            masked[i:i + 2] = "  "
            block_depth = 1
            i += 2
            continue
        raw = RAW_STRING.match(text, i)
        if raw:
            raw_hashes = len(raw.group(1) or "")
            masked[i:i + len(raw.group(0))] = " " * len(raw.group(0))
            i += len(raw.group(0))
            continue
        if text[i] in "\"'":
            quote = text[i]
            if quote == "'" and LIFETIME.match(text, i):
                i += 1
                continue
            masked[i] = " "
            i += 1
            while i < len(text):
                if text[i] == "\\":
                    masked[i:i + 2] = "  "
                    i += 2
                elif text[i] == quote:
                    masked[i] = " "
                    i += 1
                    break
                else:
                    masked[i] = " " if text[i] != "\n" else "\n"
                    i += 1
            continue
        i += 1
    code = "".join(masked)
    chars = list(text)
    excluded = []
    attributes = re.finditer(r"(?m)^[ \t]*#\s*\[\s*cfg\s*\(\s*test\s*\)\s*\]", text)
    for attribute in attributes:
        opening = text.find("{", attribute.end())
        if opening < 0:
            continue
        depth = 0
        for i in range(opening, len(code)):
            if code[i] == "{":
                depth += 1
            elif code[i] == "}":
                depth -= 1
                if depth == 0:
                    excluded.append((attribute.start(), i + 1))
                    break
    for start, end in excluded:
        chars[start:end] = [c if c == "\n" else " " for c in text[start:end]]
    return "".join(chars)


def selected(path: str) -> bool:
    if path in TOOL_FILES or path.startswith(GENERATED) or path in {"Cargo.lock", "crates/console/web/package-lock.json"}:
        return False
    parts = PurePosixPath(path).parts
    name = PurePosixPath(path).name
    if any(part in {"tests", "test", "fixtures", "fixture", "examples", "example"} for part in parts):
        return False
    if name in {"tests.rs", "test.rs", "live_tests.rs"} or ".test." in name or name.startswith(("test_", "test-")) or name.endswith("_test.rs"):
        return False
    suffix = PurePosixPath(path).suffix
    return suffix in TEXT_SUFFIXES or name.startswith("Containerfile") or path.startswith("packaging/") or path == ".github/CODEOWNERS"


def read(path: Path) -> str | None:
    data = path.read_bytes()
    if b"\0" in data:
        return None
    return data.decode("utf-8", errors="replace")


def load_baseline(root: Path) -> list[Entry]:
    entries = []
    path = root / BASELINE
    if not path.exists():
        return entries
    for number, line in enumerate(path.read_text().splitlines(), 1):
        if not line or line.startswith("#"):
            continue
        fields = line.split("\t")
        if len(fields) != 5:
            raise ValueError(f"{BASELINE}:{number}: expected path, literal, count, disposition and reason")
        file, literal, count, disposition, reason = fields
        if not file or not literal or not reason or disposition not in {"deployment", "protocol", "provenance"}:
            raise ValueError(f"{BASELINE}:{number}: empty field or invalid disposition")
        if not count.isdigit() or int(count) < 1:
            raise ValueError(f"{BASELINE}:{number}: count must be positive")
        entries.append(Entry(file, literal, int(count), disposition, reason))
    keys = Counter((entry.path, entry.literal) for entry in entries)
    duplicates = [key for key, count in keys.items() if count > 1]
    if duplicates:
        raise ValueError(f"{BASELINE}: duplicate entries: {duplicates}")
    return entries


def tracked(root: Path, pattern: str | None = None) -> list[str]:
    command = ["git", "-C", str(root), "ls-files", "-z"]
    if pattern:
        command.append(pattern)
    return subprocess.check_output(command).decode().split("\0")[:-1]


def scan(root: Path, entries: list[Entry]) -> tuple[list[str], dict[str, str], dict[str, list[Finding]]]:
    by_path = defaultdict(dict)
    for entry in entries:
        by_path[entry.path][entry.literal] = entry
    texts = {}
    all_findings = defaultdict(list)
    errors = []
    for path in tracked(root):
        if not selected(path):
            continue
        text = read(root / path)
        if text is None:
            continue
        if path.endswith(".rs"):
            text = mask_rust_tests(text)
        text = normalize(text)
        texts[path] = text
        all_findings[path] = findings(path, text)
    for path in sorted(set(texts) | {key for key in by_path if not key.endswith("/")}):
        text = texts.get(path, "")
        found = all_findings[path]
        generic = Counter(item.literal for item in found)
        categories = {item.literal: item.category for item in found}
        first_line = {item.literal: item.line for item in reversed(found)}
        for literal in sorted(set(generic) | set(by_path[path])):
            entry = by_path[path].get(literal)
            actual = text.count(literal) if entry else generic[literal]
            if entry is None:
                errors.append(f"{path}:{first_line[literal]}: new {categories[literal]} literal {literal!r} ({generic[literal]} occurrence(s))")
            elif actual != entry.count:
                action = "delete or reconcile the resolved baseline entry" if actual < entry.count else "additional occurrences are rejected"
                errors.append(f"{path}: baseline {literal!r}: expected {entry.count}, found {actual}; {action}")
    return errors, texts, all_findings


def scan_generated(root: Path, entries: list[Entry], source_texts: dict[str, str], source_findings: dict[str, list[Finding]]) -> list[str]:
    generated_entries = {entry.literal: entry for entry in entries if entry.path == GENERATED}
    source_literals = {item.literal for path, items in source_findings.items() if path.startswith(WEB_SOURCE) for item in items}
    source_literals |= {entry.literal for entry in entries if entry.path.startswith(WEB_SOURCE) and entry.literal in source_texts.get(entry.path, "")}
    texts = {}
    found = defaultdict(list)
    for path in tracked(root, GENERATED + "*"):
        text = read(root / path)
        if text is None:
            continue
        text = normalize(text)
        texts[path] = text
        found[path] = findings(path, text, generated=True)
    combined = "\n".join(texts.values())
    generic = Counter(item.literal for items in found.values() for item in items)
    locations = {item.literal: item for items in found.values() for item in reversed(items)}
    errors = []
    for literal in sorted(set(generic) | set(generated_entries)):
        entry = generated_entries.get(literal)
        actual = combined.count(literal) if entry else generic[literal]
        if entry and actual != entry.count:
            errors.append(f"{GENERATED}: generated baseline {literal!r}: expected {entry.count}, found {actual}")
        elif not entry and literal not in source_literals:
            item = locations[literal]
            errors.append(f"{item.path}:{item.line}: generated {item.category} literal {literal!r} has no first-party source or reviewed provenance")
    return errors


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", type=Path, default=Path(__file__).resolve().parent.parent)
    parser.add_argument("--inventory", action="store_true", help="print the remaining baseline after checking")
    args = parser.parse_args()
    root = args.root.resolve()
    try:
        entries = load_baseline(root)
    except ValueError as error:
        print(error, file=sys.stderr)
        return 2
    errors, texts, found = scan(root, entries)
    errors.extend(scan_generated(root, entries, texts, found))
    for error in errors:
        print(error, file=sys.stderr)
    counts = Counter(entry.disposition for entry in entries if entry.path != GENERATED)
    occurrences = Counter()
    for entry in entries:
        if entry.path != GENERATED:
            occurrences[entry.disposition] += entry.count
    print(
        f"deployment-literal baseline: {counts['deployment']} entries / {occurrences['deployment']} deployment occurrences; "
        f"{counts['protocol']} protocol and {counts['provenance']} provenance exceptions; audit {AUDIT}"
    )
    if args.inventory:
        for entry in entries:
            print(f"{entry.path}\t{entry.literal}\t{entry.count}\t{entry.disposition}\t{entry.reason}")
    if errors:
        print(f"deployment-literal guard: {len(errors)} error(s)", file=sys.stderr)
        return 1
    print("deployment-literal guard: pass; #838 requires zero deployment entries before cutover")
    return 0


if __name__ == "__main__":
    sys.exit(main())
