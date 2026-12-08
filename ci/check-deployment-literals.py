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
    ".css", ".container", ".html", ".js", ".json", ".jsonl", ".md", ".py",
    ".rb", ".rs", ".sb", ".sh", ".toml", ".tmpl", ".ts", ".tsx", ".txt", ".yaml", ".yml",
}
SOURCE_EXTENSIONS = {"rs", "ts", "tsx", "js", "py", "css", "html", "json", "toml", "md", "sh"}
SYNTHETIC_TLDS = {"example", "invalid", "test"}
DOMAIN_TLDS = {
    "ai", "biz", "cloud", "cn", "co", "com", "de", "fr", "io", "jp", "me", "net",
    "org", "rs", "systems", "uk", "us", "xyz", *SYNTHETIC_TLDS,
}
URL = re.compile(r"(?i)\b(?:https?|wss?|ssh|git|nats)://([^\s/<>\"'`\\]+)")
SSH_AUTHORITY = re.compile(r"(?i)\b(?:git|ssh)@([a-z0-9][a-z0-9.-]*(?::[1-9][0-9]{0,4})?)")
LOCALHOST = re.compile(r"(?i)(?<![a-z0-9_.-])(localhost(?::[1-9][0-9]{0,4})?)(?![a-z0-9_-])")
DOMAIN = re.compile(
    r"(?i)(?<![a-z0-9_.-])((?:[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?\.)+"
    r"(?:[a-z]{2,63})(?::[1-9][0-9]{0,4})?)(?![a-z0-9_-])"
)
DOMAIN_SUFFIX = re.compile(
    r"(?i)(?<![a-z0-9_-])((?:\.[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?){2,})(?![a-z0-9_-])"
)
IP = re.compile(
    r"(?<![a-z0-9_.-])((?:[0-9]{1,3}\.){3}[0-9]{1,3}(?::[1-9][0-9]{0,4})?)(?![a-z0-9_.-])"
)
HOME = re.compile(
    r"(?<![a-z0-9_.-])((?:~|/(?:home|Users)/[^\s/<>\"'`:\[]+|/root|"
    r"/(?:var/lib|Library)/[^\s/<>\"'`:\[]+|[a-z]:\\Users\\[^\s\\<>\"'`\[]+)"
    r"(?:[/\\][^\s<>\"'`:\[]*)?)",
    re.I,
)
OWNER_FIELD = re.compile(
    r"(?i)\b(?:default_)?(?:github_)?(?:code_)?owner\b\s*"
    r"(?::\s*[a-z0-9_<>, &'-]+)?(?:=|:)\s*[\"']([a-z][a-z0-9_-]{0,100})[\"']"
)
SEAT = re.compile(r"([\"'`])((?:linux|mac|win)[0-9]+|[wr][0-9]+)\1", re.I)
QUOTED_ROLE = re.compile(r"([\"'`])(controller|triage|architect|coord)\1", re.I)
SEAT_FIELD = re.compile(
    r"(?i)\b(?:seat|recipient|sender|controller|coordinator)(?:_seat)?\b\s*"
    r"(?::\s*[a-z0-9_<>, &'-]+)?(?:=|:)\s*[\"']([a-z][a-z0-9_-]{0,100})[\"']"
)
MODEL_FIELD = re.compile(
    r"(?i)\bmodel\b\s*(?::\s*[a-z0-9_<>, &'-]+)?(?:=|:)\s*"
    r"[\"']([a-z][a-z0-9./_-]{0,100})[\"']"
)
BRANCH_FIELD = re.compile(
    r"(?i)\bbranch_prefix\b\s*(?::\s*[a-z0-9_<>, &'-]+)?(?:=|:)\s*[\"']([^\"']+)[\"']"
)
REPO_FIELD = re.compile(
    r"(?i)\b(?:repo|repository|wrapper|source_repo|landing_repo|receipt_carry_repo)\b\s*"
    r"(?::\s*[a-z0-9_<>, &'-]+)?(?:=|:)\s*[\"']([a-z0-9][a-z0-9_.-]*)[\"']"
)
CODEOWNER = re.compile(r"(?<![a-z0-9_-])@([a-z0-9][a-z0-9-]{0,100})(?![a-z0-9_-])", re.I)
KNOWN_PORT = re.compile(r"(?<![0-9]):(22|443|3128|4222|4223|8443)(?![0-9])")
NAMED_PORT = re.compile(
    r"(?i)\b[a-z_]*(?:port|listen|endpoint)[a-z_]*\s*"
    r"(?::\s*[a-z0-9_<>, &'-]+)?(?:=|:)\s*[\"']?([1-9][0-9]{1,4})(?![0-9.])"
)
URL_OWNER = re.compile(
    r"(?i)\b(?:https?|ssh|git)://[^\s/<>\"'`\\]+/([a-z0-9][a-z0-9_-]{0,100})/[^\s<>\"'`]+"
)
NON_OWNERS = {
    "api", "assets", "archive", "archives", "auth", "blobs", "code", "coding", "css2",
    "docs", "download", "downloads", "en", "guide", "latest", "login", "o", "oauth",
    "oauth2", "organizations", "orgs", "questions", "reference", "releases", "repos",
    "repositories", "strings", "ubuntu", "uploads", "users", "v1", "v2", "www",
}
KNOWN_OWNER = re.compile(r"(?<![a-z0-9_-])(hhenson)(?![a-z0-9_-])", re.I)
RAW_STRING = re.compile(r"(?:b?r)(#+)?\"")
LIFETIME = re.compile(r"'[a-zA-Z_][a-zA-Z0-9_]*\b(?!')")
CFG_ATTRIBUTE = re.compile(r"(?m)^[ \t]*#\s*\[\s*cfg\s*\(")
WHERE = re.compile(r"\bwhere\b")
ITEM_WITH_GENERICS = re.compile(r"\b(?:fn|struct|enum|trait|type|impl)\b")
ELSE = re.compile(r"\belse\b")
AUDITED_VALUES = [
    "@codex review", "bridge@hgl-ai.invalid", "builder@hgl-ai.invalid",
    "chatgpt-codex-connector", "hgl-lander", "_hgl-bot", "_hgl-build", "_hgl-ai",
    "io.github.hhenson.hgl-ai", "hgl-compiler", "hgl_core", "hgl_spec", "homebrew-hgraph",
    "hgl-project", "hgl_std", "hgl-runtime", "hgraph", ".claude/skills", ".codex/skills",
    ".gemini/config/skills", ".kimi-code/skills", ".config/hgl-ai", ".local/share/hgl-ai",
    ".cache/hgl-ai", ".config/gh", ".claude", ".codex", ".gemini", ".kimi-code", ".gitconfig",
    "claude-opus-5-5",
    "claude-sonnet-5-5", "claude-haiku-5-5", "gpt-6.2-astra", "gpt-6.2-sol", "gpt-6-luna",
    "gpt-6.1-terra", "gemini-4-neon", "gemini-4-hydrogen", "gemini-3.8-flash",
    "kimi-code/k3.1-pro", "kimi-code/k3", "kimi-code/kimi-for-coding",
]
AUDITED_LOOKUP = {value.lower(): value for value in AUDITED_VALUES}
AUDITED = re.compile(
    r"(?<![a-z0-9_-])(" + "|".join(re.escape(value) for value in sorted(AUDITED_VALUES, key=len, reverse=True)) + r")(?![a-z0-9_-])",
    re.I,
)
GUIDANCE_GITHUB = re.compile(r"(?<![a-z0-9_-])(GitHub)(?![a-z0-9_-])", re.I)
GUIDANCE_FILES = {"crates/bridge/src/roles/prompt.rs", "skill/SKILL.md", "skill/controller-runbook.md"}
HGL_AI_CONFIG = re.compile(r"([\"'`])(hgl-ai)\1", re.I)
PLACEHOLDER_ROOTS = {"example", "examples", "fixture", "fixtures", "name", "user", "username", "service"}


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
    start: int
    end: int


def normalize(text: str) -> str:
    return text.replace(r"\\", "\\").replace(r"\.", ".").replace(r"\/", "/").replace("[.]", ".")


def placeholder_segment(value: str) -> bool:
    value = value.lower()
    return value in PLACEHOLDER_ROOTS or value.startswith(("$", "{", "<", "["))


def synthetic(literal: str) -> bool:
    value = literal.lower().rstrip(".,;:")
    if value in {"~", "~/"}:
        return True
    path = value.replace("\\", "/")
    is_path = path.startswith(("/", "~")) or re.match(r"^[a-z]:/users/", path)
    if is_path:
        parts = [part for part in path.split("/") if part]
        if any(part in {"example", "examples", "fixture", "fixtures"} for part in parts):
            return True
        if parts[:1] in (["home"], ["users"], ["library"], ["~"]):
            return len(parts) > 1 and placeholder_segment(parts[1])
        if parts[:2] == ["var", "lib"]:
            return len(parts) > 2 and placeholder_segment(parts[2])
        if len(parts) > 2 and parts[0].endswith(":") and parts[1] == "users":
            return placeholder_segment(parts[2])
        return False
    if any(marker in value for marker in ("$", "{", "}", "<", ">", "[", "]")):
        return True
    host = value.rsplit("@", 1)[-1].split(":", 1)[0]
    if host in {"host", "hostname", "authority", "server"}:
        return True
    if any(host == suffix or host.endswith("." + suffix) for suffix in ("example.com", "example.net", "example.org")):
        return True
    labels = host.split(".")
    if labels[-1] in SYNTHETIC_TLDS or any(label == "example" or label.endswith("-example") for label in labels):
        return True
    try:
        address = ipaddress.ip_address(host)
    except ValueError:
        return False
    return any(
        address in ipaddress.ip_network(network)
        for network in ("192.0.2.0/24", "198.51.100.0/24", "203.0.113.0/24")
    )


def trim_path(value: str) -> str:
    return value.rstrip(".,;:!?)]")


def findings(path: str, text: str, generated: bool = False) -> list[Finding]:
    result: list[Finding] = []

    def add(match: re.Match, category: str, literal: str, group: int = 1):
        literal = trim_path(literal)
        audited = AUDITED_LOOKUP.get(literal.lower())
        if audited:
            literal = audited
        elif category in {"authority", "host", "address"}:
            literal = literal.lower()
        if category == "owner" and literal.lower() == "owner":
            return
        if category == "model" and literal.lower() in {"none", "vendor-model"}:
            return
        if not audited and (not literal or synthetic(literal)):
            return
        start, end = match.span(group)
        result.append(Finding(path, text.count("\n", 0, match.start()) + 1, category, literal, start, end))

    for match in URL.finditer(text):
        add(match, "authority", match.group(1).rstrip(".,;:"))
    if not generated:
        for match in DOMAIN.finditer(text):
            literal = match.group(1)
            tld = literal.split(":", 1)[0].split(".")[-1].lower()
            if tld in DOMAIN_TLDS and tld not in SOURCE_EXTENSIONS:
                add(match, "host", literal)
        for match in DOMAIN_SUFFIX.finditer(text):
            literal = match.group(1)
            if literal.rsplit(".", 1)[-1].lower() in DOMAIN_TLDS:
                add(match, "host", literal)
        for match in URL_OWNER.finditer(text):
            owner = match.group(1)
            if owner.lower() not in NON_OWNERS:
                add(match, "owner", owner)
        for match in OWNER_FIELD.finditer(text):
            add(match, "owner", match.group(1))
        for match in SEAT_FIELD.finditer(text):
            add(match, "seat", match.group(1))
        for match in MODEL_FIELD.finditer(text):
            add(match, "model", match.group(1))
        for match in BRANCH_FIELD.finditer(text):
            add(match, "branch", match.group(1))
        for match in REPO_FIELD.finditer(text):
            if match.group(1).lower() in {"hgl-ai", "hgraph"}:
                add(match, "repository", match.group(1))
        for regex, category in ((SSH_AUTHORITY, "authority"), (LOCALHOST, "host")):
            for match in regex.finditer(text):
                add(match, category, match.group(1))
        if path == ".github/CODEOWNERS":
            for match in CODEOWNER.finditer(text):
                add(match, "owner", match.group(1))
    rules = [(IP, "address", 1), (HOME, "home", 1), (KNOWN_OWNER, "owner", 1)]
    if not generated:
        rules.extend(((SEAT, "seat", 2), (QUOTED_ROLE, "seat", 2)))
    for regex, category, group in rules:
        for match in regex.finditer(text):
            add(match, category, match.group(group), group)
    if not generated:
        for regex in (KNOWN_PORT, NAMED_PORT):
            for match in regex.finditer(text):
                add(match, "port", match.group(1))
        for match in AUDITED.finditer(text):
            add(match, "audited", match.group(1))
        if path in GUIDANCE_FILES:
            for match in GUIDANCE_GITHUB.finditer(text):
                add(match, "provider", match.group(1))
        if path == "crates/config/src/github.rs":
            for match in HGL_AI_CONFIG.finditer(text):
                add(match, "repository", match.group(2), 2)
    return dedup(result)


def dedup(items: list[Finding]) -> list[Finding]:
    seen = set()
    result = []
    for item in items:
        key = (item.literal, item.start, item.end)
        if key not in seen:
            seen.add(key)
            result.append(item)
    return result


def rust_code(text: str) -> str:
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
    return "".join(masked)


def matching_delimiter(code: str, start: int, opening: str, closing: str) -> int | None:
    depth = 0
    for i in range(start, len(code)):
        if code[i] == opening:
            depth += 1
        elif code[i] == closing:
            depth -= 1
            if depth == 0:
                return i
    return None


def split_predicates(text: str) -> list[str]:
    parts = []
    start = 0
    depth = 0
    for i, char in enumerate(text):
        if char in "([":
            depth += 1
        elif char in ")]":
            depth -= 1
        elif char == "," and depth == 0:
            parts.append(text[start:i])
            start = i + 1
    parts.append(text[start:])
    return parts


def test_only_cfg(expression: str) -> bool:
    expression = expression.strip()
    if expression == "test":
        return True
    match = re.match(r"all\s*\(", expression)
    if not match:
        return False
    closing = matching_delimiter(expression, match.end() - 1, "(", ")")
    if closing != len(expression) - 1:
        return False
    return any(test_only_cfg(part) for part in split_predicates(expression[match.end():closing]))


def rust_construct_end(code: str, start: int) -> int | None:
    paren = bracket = angle = 0
    where_clause = False
    generics_allowed = False
    i = start
    while i < len(code):
        char = code[i]
        if char == ";" and not paren and not bracket:
            return i + 1
        if char == "}" and not paren and not bracket:
            return i
        if char == "(":
            paren += 1
        elif char == ")":
            if not paren:
                return i
            paren -= 1
        elif char == "[":
            bracket += 1
        elif char == "]":
            if not bracket:
                return i
            bracket -= 1
        elif not paren and not bracket and ITEM_WITH_GENERICS.match(code, i):
            generics_allowed = True
        elif not paren and not bracket and not angle and WHERE.match(code, i):
            where_clause = True
        elif char == "<" and generics_allowed and not paren and not bracket:
            angle += 1
        elif char == ">" and angle and not paren and not bracket and code[i - 1] not in "-=":
            angle -= 1
        elif not paren and not bracket and not angle:
            if char == "{":
                end = matching_delimiter(code, i, "{", "}")
                if end is None:
                    return None
                end += 1
                while end < len(code) and code[end].isspace():
                    end += 1
                if ELSE.match(code, end):
                    i = end + 4
                    continue
                if end < len(code) and code[end] in ";,":
                    end += 1
                return end
            if char == "," and not where_clause:
                return i + 1
        i += 1
    return None


def mask_rust_tests(text: str) -> str:
    code = rust_code(text)
    chars = list(text)
    excluded = []
    for attribute in CFG_ATTRIBUTE.finditer(code):
        bracket = code.find("[", attribute.start())
        opening = code.find("(", bracket)
        closing = matching_delimiter(code, opening, "(", ")")
        if closing is None:
            continue
        end = matching_delimiter(code, bracket, "[", "]")
        if end is None or not test_only_cfg(code[opening + 1:closing]):
            continue
        end = rust_construct_end(code, end + 1)
        if end is not None:
            excluded.append((attribute.start(), end))
    for start, end in excluded:
        chars[start:end] = [c if c == "\n" else " " for c in text[start:end]]
    return "".join(chars)


def selected(path: str) -> bool:
    if path in TOOL_FILES or path.startswith(GENERATED):
        return False
    if path in {"Cargo.lock", "crates/console/web/package-lock.json"}:
        return False
    parts = PurePosixPath(path).parts
    name = PurePosixPath(path).name
    if any(part in {"tests", "test", "fixtures", "fixture", "examples", "example"} for part in parts):
        return False
    if name in {"tests.rs", "test.rs", "live_tests.rs"} or ".test." in name or name.endswith("_test.rs"):
        return False
    if name.startswith(("test_", "test-")) and not path.startswith("ci/"):
        return False
    return (
        PurePosixPath(path).suffix in TEXT_SUFFIXES
        or name.startswith("Containerfile")
        or path.startswith("packaging/")
        or path == ".github/CODEOWNERS"
    )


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
        if file == GENERATED and disposition != "provenance":
            raise ValueError(f"{BASELINE}:{number}: generated entries require provenance disposition")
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


def scan(root: Path, entries: list[Entry]) -> tuple[list[str], dict[str, list[Finding]]]:
    by_path = defaultdict(dict)
    for entry in entries:
        by_path[entry.path][entry.literal] = entry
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
        all_findings[path] = findings(path, text)
    for path in sorted(set(all_findings) | {key for key in by_path if not key.endswith("/")}):
        found = all_findings[path]
        actual = Counter(item.literal for item in found)
        categories = {item.literal: item.category for item in found}
        first_line = {item.literal: item.line for item in reversed(found)}
        for literal in sorted(set(actual) | set(by_path[path])):
            entry = by_path[path].get(literal)
            if entry is None:
                errors.append(
                    f"{path}:{first_line[literal]}: new {categories[literal]} literal "
                    f"{literal!r} ({actual[literal]} occurrence(s))"
                )
            elif actual[literal] != entry.count:
                action = (
                    "delete or reconcile the resolved baseline entry"
                    if actual[literal] < entry.count
                    else "additional occurrences are rejected"
                )
                errors.append(
                    f"{path}: baseline {literal!r}: expected {entry.count}, "
                    f"found {actual[literal]}; {action}"
                )
    return errors, all_findings


def scan_generated(
    root: Path,
    entries: list[Entry],
    source_findings: dict[str, list[Finding]],
) -> list[str]:
    generated_entries = {entry.literal: entry for entry in entries if entry.path == GENERATED}
    source_literals = {
        item.literal
        for path, items in source_findings.items()
        if path.startswith(WEB_SOURCE)
        for item in items
    }
    found = defaultdict(list)
    for path in tracked(root, GENERATED + "*"):
        text = read(root / path)
        if text is not None:
            found[path] = findings(path, normalize(text), generated=True)
    actual = Counter(item.literal for items in found.values() for item in items)
    locations = {item.literal: item for items in found.values() for item in reversed(items)}
    errors = []
    for literal in sorted(set(actual) | set(generated_entries)):
        entry = generated_entries.get(literal)
        if entry and actual[literal] != entry.count:
            errors.append(
                f"{GENERATED}: generated baseline {literal!r}: expected {entry.count}, "
                f"found {actual[literal]}"
            )
        elif not entry and literal not in source_literals:
            item = locations[literal]
            errors.append(
                f"{item.path}:{item.line}: generated {item.category} literal {literal!r} "
                "has no first-party source or reviewed provenance"
            )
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
    errors, found = scan(root, entries)
    errors.extend(scan_generated(root, entries, found))
    for error in errors:
        print(error, file=sys.stderr)
    counts = Counter(entry.disposition for entry in entries)
    occurrences = Counter()
    for entry in entries:
        occurrences[entry.disposition] += entry.count
    generated = sum(entry.disposition == "provenance" for entry in entries if entry.path == GENERATED)
    print(
        f"deployment-literal baseline: {counts['deployment']} entries / "
        f"{occurrences['deployment']} deployment occurrences; {counts['protocol']} protocol and "
        f"{counts['provenance']} provenance exceptions ({generated} generated); audit {AUDIT}"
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
