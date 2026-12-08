#!/usr/bin/env python3
"""The structure ratchet of docs/design.md §13 (CRATE-5, CRATE-6; hgl-ai#946).

Counts in non-test Rust code: files that build an HTTP client, files that read or parse a
`Link` header, uses of `ForgeProvider::` outside `crates/config` and the provider modules,
`Gh` bounds outside the forge group, module edges between the baseline's groups, and
vendor, role, Git and forge references across the bridge, roles and seats boundaries
(hgl-ai#1022). The tree must match `ci/structure-baseline.tsv` entry for entry; a
count's total may not rise above the baseline at the merge base with `main`. The tier-3
baseline (`crates/config/src/tier3-baseline.txt`) is held to CRATE-6 against that merge
base: a new entry only follows a moved or split file whose origin had one, and an entry
for a path the change removed fails.
"""

from __future__ import annotations

import argparse
from collections import Counter, defaultdict
from dataclasses import dataclass, field
import importlib.util
import os
from pathlib import Path, PurePosixPath
import re
import subprocess
import sys

BASELINE = "ci/structure-baseline.tsv"
TIER3 = "crates/config/src/tier3-baseline.txt"
GROUPS = ("forge", "gate", "coord", "train", "release")
BRIDGE_COUNTS = ("seat-vendor", "role-name", "role-git", "role-forge")
BRIDGE_BASELINE = "# Bridge, roles and seats ratchet (hgl-ai#1022)."
BRIDGE_CRATES = ("crates/bridge/", "crates/roles/", "crates/seats/")
COUNTS = ("http-client", "link-header", "provider-branch", "gh-bound", "edge", *BRIDGE_COUNTS)
FILE_COUNTS = ("http-client", "link-header")
KINDS = ("group", *COUNTS)
# The provider modules and `config` may name the provider (CRATE-1).
PROVIDER_PATHS = (
    "crates/config/",
    "crates/forge/src/forge/github.rs",
    "crates/forge/src/forge/github/",
    "crates/forge/src/forge/forgejo.rs",
    "crates/forge/src/forge/forgejo/",
    "crates/gh/src/forge/github.rs",
    "crates/gh/src/forge/github/",
    "crates/gh/src/forge/forgejo.rs",
    "crates/gh/src/forge/forgejo/",
)
FORGE_CRATE = "crates/forge/"

HTTP_LIBRARY = re.compile(r"\b(?:reqwest|hyper|ureq|isahc|surf|attohttpc)\b")
HTTP_CLIENT = re.compile(
    r"\b(?:Client(?:Builder)?\s*::\s*(?:new|builder|default)\s*\("
    r"|reqwest\s*::\s*(?:blocking\s*::\s*)?get\s*\("
    r"|ureq\s*::\s*(?:agent|get|post|put|delete|request)\s*\()"
)
# A `Link` header read by name, a `rel="next"` parsed out of it, or a parser of it defined.
LINK_HEADER = re.compile(
    r"(?i)(?:\bheader\s*::\s*LINK\b"
    r"|\b(?:header\w*|get_all|eq_ignore_ascii_case)\s*\([^()]*\"link\""
    r"|\"link\s*:|\brel\s*=\s*\\?\"?next\b|\bfn\s+\w*next_links?\b)"
)
PROVIDER = re.compile(r"\bForgeProvider\s*::")
GH_PATH = r"(?:(?:crate|hgl_ai_gh|hgl_ai_forge)\s*::\s*)?(?:exec\s*::\s*)?Gh\b(?!\s*::)"
GH_BOUND = re.compile(
    r"(?:\b[A-Za-z_]\w*\s*:\s*(?:\?Sized\s*\+\s*)?|\bimpl\s+|\bdyn\s+|\+\s*)" + GH_PATH
)
MOD_DECL = re.compile(r"(?m)^[ \t]*(?:pub(?:\s*\([^)]*\))?\s+)?mod\s+([A-Za-z_]\w*)\s*;")
PATH_ATTR = re.compile(r"#\s*\[\s*path\s*=\s*\"([^\"]+)\"\s*\]\s*$")
TEST_UTIL_ATTR = re.compile(
    r"#\s*\[\s*cfg\s*\(\s*any\s*\(\s*test\s*,\s*feature\s*=\s*\"test-util\"\s*\)\s*\)\s*\]"
)
MODULE_PATH = re.compile(r"\b(crate|super|self)\b((?:\s*::\s*super\b)*)\s*::\s*")
IDENT = re.compile(r"[A-Za-z_]\w*")

# Underscores and hyphens delimit vendor names in identifiers, env keys and literals.
SEAT_VENDOR = re.compile(
    r"(?i)(?<![a-z0-9])(?:agy|antigravity|anthropic|claude|codex|gemini|gpt|kimi|openai)(?![a-z0-9])"
)
ROLE_VARIANT = re.compile(r"\b(?:Architect|Controller|Implementor|Reviewer|Triage)\b")
ROLE_LITERAL = re.compile(r'"(?:architect|controller|implementor|reviewer|triage)"')
GIT_CALL = re.compile(
    r'\bCommand\s*::\s*new\s*\(\s*"git"|\bGit\s*::\s*\w+\s*\('
    r'|\.\s*git\s*\(|\bgit\s*(?:\.\s*run\s*)?\('
)
FORGE_CALL = re.compile(
    r'\bCommand\s*::\s*new\s*\(\s*"(?:forge|gh)"|\bhgl_ai_(?:forge|gh)\b'
    r'|\.\s*(?:branch_merged|issue_title|open_branch_head|task_branch_head|task_pr)\s*\('
    r'|\b(?:closed\s*\.\s*is_closed|forge\s*\.\s*\w+|gh\s*\.\s*(?:api|run))\s*\('
)

_spec = importlib.util.spec_from_file_location(
    "deployment_literals", Path(__file__).with_name("check-deployment-literals.py")
)
_literals = importlib.util.module_from_spec(_spec)
sys.modules.setdefault(_spec.name, _literals)
_spec.loader.exec_module(_literals)
mask_rust_tests = _literals.mask_rust_tests


@dataclass(frozen=True)
class Entry:
    kind: str
    key: str
    value: str
    reason: str


@dataclass
class Baseline:
    groups: dict[str, str] = field(default_factory=dict)
    counts: dict[str, dict[str, int]] = field(default_factory=lambda: {kind: {} for kind in COUNTS})
    reasons: dict[tuple[str, str], str] = field(default_factory=dict)

    def total(self, kind: str) -> int:
        return sum(self.counts[kind].values())


@dataclass
class Scan:
    counts: dict[str, Counter] = field(default_factory=lambda: {kind: Counter() for kind in COUNTS})
    lines: dict[tuple[str, str], int] = field(default_factory=dict)
    edges: dict[str, set[tuple[str, str]]] = field(default_factory=lambda: defaultdict(set))
    ungrouped: list[str] = field(default_factory=list)


def parse_baseline(text: str, source: str = BASELINE) -> Baseline:
    baseline = Baseline()
    for number, line in enumerate(text.splitlines(), 1):
        if not line.strip() or line.startswith("#"):
            continue
        fields = line.split("\t")
        if len(fields) != 4:
            raise ValueError(f"{source}:{number}: expected kind, key, value and reason")
        kind, key, value, reason = fields
        if kind not in KINDS or not key or not reason.strip():
            raise ValueError(f"{source}:{number}: unknown kind or empty key or reason")
        if (kind, key) in baseline.reasons:
            raise ValueError(f"{source}:{number}: duplicate {kind} entry {key}")
        baseline.reasons[(kind, key)] = reason
        if kind == "group":
            if value not in GROUPS:
                raise ValueError(f"{source}:{number}: group must be one of {', '.join(GROUPS)}")
            baseline.groups[key] = value
            continue
        if not value.isdigit() or int(value) < 1:
            raise ValueError(f"{source}:{number}: count must be positive")
        if kind in FILE_COUNTS and value != "1":
            raise ValueError(f"{source}:{number}: {kind} counts files; its count is 1")
        if kind == "edge":
            pair = key.split(">")
            if len(pair) != 2 or pair[0] == pair[1] or not set(pair) <= set(GROUPS):
                raise ValueError(f"{source}:{number}: an edge key is <group>><other group>")
        baseline.counts[kind][key] = int(value)
    return baseline


def git(root: Path, *args: str, check: bool = True) -> subprocess.CompletedProcess:
    return subprocess.run(
        ["git", "-C", str(root), *args], capture_output=True, text=True, check=check
    )


def tracked(root: Path) -> list[str]:
    output = subprocess.check_output(["git", "-C", str(root), "ls-files", "-z", "--", "crates"])
    return [path for path in output.decode().split("\0") if path.endswith(".rs")]


def strip_comments(text: str) -> tuple[str, str]:
    """Return the text with comments blanked, and with comments and literals blanked."""
    no_comments = list(text)
    code = list(text)
    i = 0
    n = len(text)

    def blank(target: list[str], start: int, end: int) -> None:
        for j in range(start, min(end, n)):
            if text[j] != "\n":
                target[j] = " "

    while i < n:
        if text.startswith("//", i):
            end = text.find("\n", i)
            end = n if end < 0 else end
            blank(no_comments, i, end)
            blank(code, i, end)
            i = end
        elif text.startswith("/*", i):
            depth, j = 1, i + 2
            while j < n and depth:
                if text.startswith("/*", j):
                    depth, j = depth + 1, j + 2
                elif text.startswith("*/", j):
                    depth, j = depth - 1, j + 2
                else:
                    j += 1
            blank(no_comments, i, j)
            blank(code, i, j)
            i = j
        elif raw := re.compile(r"b?r(#*)\"").match(text, i):
            if i and (text[i - 1].isalnum() or text[i - 1] == "_"):
                i += 1
                continue
            end = text.find('"' + raw.group(1), raw.end())
            end = n if end < 0 else end + 1 + len(raw.group(1))
            blank(code, i, end)
            i = end
        elif text[i] == '"' or (text[i] == "b" and text.startswith('b"', i)):
            j = i + (2 if text[i] == "b" else 1)
            while j < n and text[j] != '"':
                j += 2 if text[j] == "\\" else 1
            blank(code, i, j + 1)
            i = j + 1
        elif text[i] == "'" and re.compile(r"'(?:\\.[^']*|[^\\'])'").match(text, i):
            end = re.compile(r"'(?:\\.[^']*|[^\\'])'").match(text, i).end()
            blank(code, i, end)
            i = end
        else:
            i += 1
    return "".join(no_comments), "".join(code)


def crate_of(path: str) -> str | None:
    parts = PurePosixPath(path).parts
    if len(parts) >= 3 and parts[0] == "crates" and parts[2] == "src":
        return "/".join(parts[:3])
    return None


def module_dir(path: str) -> str:
    """The directory a file's `mod x;` declarations resolve in."""
    pure = PurePosixPath(path)
    if pure.name in {"lib.rs", "main.rs", "mod.rs"} or pure.parent.name == "bin":
        return str(pure.parent)
    return str(pure.with_suffix(""))


def production_files(root: Path, files: list[str], revision: str | None = None) -> dict[str, tuple[str, str]]:
    """Each Rust file reached from a crate root through declarations outside test code,
    with its comment-free text and its code text, both with test-only items masked."""
    present = set(files)
    roots = [
        path for path in files
        if crate_of(path) and re.fullmatch(r"crates/[^/]+/src/(?:lib|main|bin/[^/]+)\.rs", path)
    ]
    reached: dict[str, tuple[str, str]] = {}
    pending = list(roots)
    while pending:
        path = pending.pop()
        if path in reached or path not in present:
            continue
        data = git(root, "show", f"{revision}:{path}").stdout if revision else (
            (root / path).read_bytes().decode("utf-8", errors="replace")
        )
        text = mask_rust_tests(data)
        no_comments, code = strip_comments(text)
        reached[path] = (no_comments, code)
        base = module_dir(path)
        for match in MOD_DECL.finditer(code):
            name = match.group(1)
            line_start = no_comments.rfind("\n", 0, match.start()) + 1
            previous = no_comments[:line_start].rstrip()
            # Skip test-only helper modules exported solely for cross-crate dev-dependencies.
            attrs_block = []
            cursor = previous
            while cursor:
                nl = cursor.rfind("\n")
                line = cursor[nl + 1:].strip()
                if not line.startswith("#["):
                    break
                attrs_block.append(line)
                cursor = cursor[:nl].rstrip() if nl >= 0 else ""
            if any(TEST_UTIL_ATTR.search(a) for a in attrs_block):
                continue
            attr = PATH_ATTR.search(previous[previous.rfind("\n") + 1:])
            if attr:
                parent = PurePosixPath(path).parent
                candidates = [os.path.normpath(str(parent / attr.group(1)))]
            else:
                candidates = [f"{base}/{name}.rs", f"{base}/{name}/mod.rs"]
            pending.extend(candidate for candidate in candidates if candidate in present)
    return reached


def module_of(path: str) -> list[str]:
    crate = crate_of(path)
    rest = PurePosixPath(path[len(crate) + 1:])
    parts = list(rest.with_suffix("").parts)
    if parts in (["lib"], ["main"]) or parts[:1] == ["bin"]:
        return []
    if parts and parts[-1] == "mod":
        parts.pop()
    return parts


SEPARATOR = re.compile(r"\s*::\s*")
ALIAS = re.compile(r"\s+as\s+[A-Za-z_]\w*")


def use_tree(code: str, start: int) -> tuple[list[list[str]], int]:
    """The paths of a use-tree or path expression at `start`, and the offset after it.

    A glob (`x::*`) ends its path at `x`, an alias (`x as y`) is skipped, and every
    branch of a `{...}` group moves the cursor, so malformed text cannot stall it."""
    i = start
    while i < len(code) and code[i].isspace():
        i += 1
    if i < len(code) and code[i] == "{":
        paths: list[list[str]] = []
        i += 1
        while i < len(code):
            while i < len(code) and code[i] in " \t\r\n,":
                i += 1
            if i >= len(code) or code[i] == "}":
                return paths, i + 1
            inner, after = use_tree(code, i)
            paths.extend(inner)
            i = max(after, i + 1)
        return paths, i
    if i < len(code) and code[i] == "*":
        return [[]], i + 1
    match = IDENT.match(code, i)
    if not match:
        return [[]], i
    head = match.group(0)
    i = match.end()
    after = SEPARATOR.match(code, i)
    if after and after.end() < len(code) and (
        code[after.end()] in "{*" or IDENT.match(code, after.end())
    ):
        tails, i = use_tree(code, after.end())
        return [[head, *tail] for tail in tails], i
    alias = ALIAS.match(code, i)
    return [[head]], alias.end() if alias else i


def resolve(groups: dict[str, str], crate: str, segments: list[str]) -> str | None:
    for size in range(len(segments), 0, -1):
        key = crate + "/" + "/".join(segments[:size])
        if key in groups:
            return key
    return None


def group_key(groups: dict[str, str], path: str) -> str | None:
    crate = crate_of(path)
    return resolve(groups, crate, module_of(path)) if crate else None


def bridge_matches(path: str, no_comments: str, code: str) -> dict[str, list[re.Match]]:
    if not path.startswith(BRIDGE_CRATES):
        return {}
    owner = PurePosixPath(path).parts[1]
    if owner == "bridge":
        owner = next(iter(module_of(path)), owner)
    matches = {}
    if owner != "seats":
        matches["seat-vendor"] = list(SEAT_VENDOR.finditer(no_comments))
    if owner != "roles":
        matches["role-name"] = sorted(
            [*ROLE_VARIANT.finditer(code), *ROLE_LITERAL.finditer(no_comments)], key=re.Match.start
        )
        matches["role-git"] = list(GIT_CALL.finditer(no_comments))
        matches["role-forge"] = list(FORGE_CALL.finditer(no_comments))
    return matches


def seed_bridge_counts(root: Path, commit: str, base: Baseline) -> None:
    """Measure the first bridge ratchet against the source at its pre-ratchet merge base."""
    files = git(root, "ls-tree", "-r", "--name-only", "-z", commit, "--", *BRIDGE_CRATES).stdout
    for path, (no_comments, code) in production_files(root, files.split("\0"), commit).items():
        for kind, matches in bridge_matches(path, no_comments, code).items():
            if matches:
                base.counts[kind][path] = len(matches)


def scan(root: Path, groups: dict[str, str]) -> Scan:
    result = Scan()
    files = tracked(root)
    production = production_files(root, files)
    grouped_crates = {crate_of(key + ".rs") for key in groups}
    for path, (no_comments, code) in sorted(production.items()):
        def count(kind: str, key: str, matches: list[re.Match], text: str) -> None:
            if not matches:
                return
            result.counts[kind][key] += 1 if kind in FILE_COUNTS else len(matches)
            result.lines.setdefault((kind, key), text.count("\n", 0, matches[0].start()) + 1)

        if HTTP_LIBRARY.search(code):
            count("http-client", path, list(HTTP_CLIENT.finditer(code)), code)
        count("link-header", path, list(LINK_HEADER.finditer(no_comments)), no_comments)
        if not path.startswith(PROVIDER_PATHS):
            count("provider-branch", path, list(PROVIDER.finditer(code)), code)
        source = group_key(groups, path)
        if not path.startswith(FORGE_CRATE) and (source is None or groups[source] != "forge"):
            count("gh-bound", path, list(GH_BOUND.finditer(code)), code)
        for kind, matches in bridge_matches(path, no_comments, code).items():
            count(kind, path, matches, no_comments)
        crate = crate_of(path)
        if crate not in grouped_crates or not module_of(path):
            continue
        if source is None:
            result.ungrouped.append(path)
            continue
        own = module_of(path)
        for match in MODULE_PATH.finditer(code):
            word, supers = match.group(1), match.group(2).count("super")
            depth = supers + (word == "super")
            prefix = [] if word == "crate" else own[: max(len(own) - depth, 0)]
            for segments in use_tree(code, match.end())[0]:
                target = resolve(groups, crate, prefix + segments)
                if target and groups[target] != groups[source]:
                    result.edges[f"{groups[source]}>{groups[target]}"].add((source, target))
    for pair, edges in result.edges.items():
        result.counts["edge"][pair] = len(edges)
    return result


def merge_base(root: Path, ref: str | None) -> tuple[str, str] | None:
    """The merge base of HEAD with `ref` (default origin/main, then main), and that ref."""
    candidates = [ref] if ref else ["origin/main", "main"]
    for candidate in candidates:
        found = git(root, "merge-base", "HEAD", candidate, check=False)
        if found.returncode == 0 and found.stdout.strip():
            return found.stdout.strip(), candidate
    return None


def at(root: Path, commit: str, path: str) -> str | None:
    shown = git(root, "show", f"{commit}:{path}", check=False)
    return shown.stdout if shown.returncode == 0 else None


def renames(root: Path, base: str) -> tuple[dict[str, str], dict[str, set[str]]]:
    """New path -> old path, and the paths by status (A, M, D, R: the old side), from `base`
    to the work tree."""
    output = git(root, "diff", "--find-renames", "--name-status", "-z", base, "--").stdout
    fields = output.split("\0")
    moved: dict[str, str] = {}
    status_paths: dict[str, set[str]] = defaultdict(set)
    i = 0
    while i < len(fields) - 1:
        status = fields[i]
        if status.startswith("R"):
            old, new = fields[i + 1], fields[i + 2]
            moved[new] = old
            status_paths["R"].add(old)
            i += 3
            continue
        status_paths[status[:1]].add(fields[i + 1])
        i += 2
    return moved, status_paths


def tier3_errors(root: Path, base: str) -> list[str]:
    before = at(root, base, TIER3)
    if before is None or not (root / TIER3).exists():
        return []
    old = {line for line in before.splitlines() if line}
    new = {line for line in (root / TIER3).read_text().splitlines() if line}
    moved, status = renames(root, base)
    removed = status["D"] | status["R"]
    errors = []
    for path in sorted(new - old):
        origin = moved.get(path)
        if origin is None and path in status["A"]:
            # A file split from `x.rs` into `x/...` comes from `x.rs`, which the split changes.
            origin = next(
                (
                    str(parent) + ".rs" for parent in PurePosixPath(path).parents
                    if str(parent) + ".rs" in old
                    and str(parent) + ".rs" in status["M"] | removed
                ),
                None,
            )
        if origin is None or origin not in old:
            errors.append(
                f"{TIER3}: new entry {path} has no moved or split origin with an entry "
                f"(origin: {origin or 'none'}); a path whose origin had none gets none (CRATE-6)"
            )
    for path in sorted(new & removed):
        errors.append(f"{TIER3}: entry {path} is left for a path this change removed (CRATE-6)")
    return errors


def compare(current: Baseline, found: Scan) -> list[str]:
    errors = []
    for path in found.ungrouped:
        errors.append(f"{path}: module has no group in {BASELINE}; add a group row")
    for kind in COUNTS:
        expected = current.counts[kind]
        actual = found.counts[kind]
        for key in sorted(set(expected) | set(actual)):
            want, have = expected.get(key, 0), actual.get(key, 0)
            where = f"{key}:{found.lines[(kind, key)]}" if (kind, key) in found.lines else key
            if want == 0:
                detail = ""
                if kind == "edge":
                    detail = " (" + ", ".join(f"{a}->{b}" for a, b in sorted(found.edges[key])) + ")"
                errors.append(f"{where}: {kind} counted {have} with no baseline entry{detail}")
            elif have == 0:
                errors.append(f"{key}: baseline {kind} entry is stale (counted 0); delete it")
            elif have != want:
                action = "lower the entry" if have < want else "a rise is rejected"
                errors.append(f"{where}: baseline {kind} {want}, counted {have}; {action}")
    return errors


def judge(current: Baseline, base: Baseline | None, found: Scan) -> tuple[list[str], list[str]]:
    """Errors for a rise against the merge base's baseline, and the changes to print."""
    errors: list[str] = []
    changes: list[str] = []
    if base is None:
        changes.append(f"no {BASELINE} at the merge base: judged against the one carried")
        return errors, changes
    for kind in COUNTS:
        total = sum(found.counts[kind].values())
        if total > base.total(kind):
            errors.append(
                f"{kind}: total {total} rises above {base.total(kind)} at the merge base; "
                "a count may fall and never rise"
            )
        fallen = {
            key for key, count in base.counts[kind].items()
            if current.counts[kind].get(key, 0) < count
        }
        for key in sorted(set(base.counts[kind]) | set(current.counts[kind])):
            was, now = base.counts[kind].get(key), current.counts[kind].get(key)
            if was is None:
                changes.append(f"added: {kind} {key} {now}")
                reason = current.reasons[(kind, key)]
                if not any(old in reason for old in fallen):
                    errors.append(
                        f"{BASELINE}: new {kind} entry {key} names none of the entries it "
                        f"replaces ({', '.join(sorted(fallen)) or 'none fell'})"
                    )
            elif now is None:
                changes.append(f"removed: {kind} {key} {was}")
            elif now != was:
                changes.append(f"changed: {kind} {key} {was} -> {now}")
    for key in sorted(set(base.groups) | set(current.groups)):
        was, now = base.groups.get(key), current.groups.get(key)
        if was != now:
            changes.append(f"group: {key} {was or '-'} -> {now or '-'}")
    return errors, changes


def moved_entries(root: Path, base_commit: str, base: Baseline | None, current: Baseline) -> list[str]:
    if base is None:
        return []
    moved, _ = renames(root, base_commit)
    lines = []
    for kind in COUNTS:
        for new, old in sorted(moved.items()):
            if old in base.counts[kind] and new in current.counts[kind] and old not in current.counts[kind]:
                lines.append(f"moved: {kind} {old} -> {new}")
    return lines


def check(root: Path, base_ref: str | None) -> tuple[list[str], list[str], Baseline, Scan]:
    path = root / BASELINE
    current_text = path.read_text() if path.exists() else ""
    current = parse_baseline(current_text)
    found_base = merge_base(root, base_ref)
    if found_base is None:
        raise LookupError(
            f"no merge base with {base_ref or 'origin/main or main'}; the check needs one (CRATE-5)"
        )
    commit, ref = found_base
    base_text = at(root, commit, BASELINE)
    base = parse_baseline(base_text, f"{commit[:12]}:{BASELINE}") if base_text is not None else None
    found = scan(root, current.groups)
    errors = compare(current, found)
    if BRIDGE_BASELINE not in current_text.splitlines():
        errors.append(f"{BASELINE}: missing bridge ratchet header")
    target_text = at(root, ref, BASELINE)
    if base is None and target_text is not None:
        # Only the change that adds the ratchet is judged on the baseline it carries.
        errors.append(
            f"{BASELINE}: the merge base {commit[:12]} predates the ratchet but {ref} has it; "
            f"update the branch onto {ref}"
        )
    if base is not None and BRIDGE_BASELINE not in base_text.splitlines():
        if target_text is not None and BRIDGE_BASELINE in target_text.splitlines():
            errors.append(
                f"{BASELINE}: the merge base {commit[:12]} predates the bridge ratchet but {ref} has it; "
                f"update the branch onto {ref}"
            )
        seed_bridge_counts(root, commit, base)
    rise, changes = judge(current, base, found)
    errors.extend(rise)
    changes.extend(moved_entries(root, commit, base, current))
    errors.extend(tier3_errors(root, commit))
    return errors, changes, current, found


def render(found: Scan, groups: dict[str, str], reasons: dict[tuple[str, str], str]) -> str:
    lines = []
    for key in sorted(groups):
        lines.append(f"group\t{key}\t{groups[key]}\t{reasons.get(('group', key), 'TODO')}")
    for kind in COUNTS:
        for key in sorted(found.counts[kind]):
            reason = reasons.get((kind, key), "TODO")
            lines.append(f"{kind}\t{key}\t{found.counts[kind][key]}\t{reason}")
    return "\n".join(lines) + "\n"


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--root", type=Path, default=Path(__file__).resolve().parent.parent)
    parser.add_argument(
        "--base", default=os.environ.get("HGL_AI_STRUCTURE_BASE"),
        help="the ref whose merge base with HEAD holds the judged baseline (default origin/main, then main)",
    )
    parser.add_argument("--print", action="store_true", help="print the counted tree as baseline rows")
    args = parser.parse_args()
    root = args.root.resolve()
    if args.print:
        current = parse_baseline((root / BASELINE).read_text() if (root / BASELINE).exists() else "")
        found = scan(root, current.groups)
        sys.stdout.write(render(found, current.groups, current.reasons))
        return 0
    try:
        errors, changes, current, found = check(root, args.base)
    except (ValueError, LookupError) as error:
        print(f"structure: {error}", file=sys.stderr)
        return 2
    for line in changes:
        print(f"structure: {line}")
    totals = ", ".join(f"{kind} {sum(found.counts[kind].values())}" for kind in COUNTS)
    print(f"structure: {totals}; {len(current.groups)} grouped modules")
    for error in errors:
        print(error, file=sys.stderr)
    if errors:
        print(f"structure: {len(errors)} error(s)", file=sys.stderr)
        return 1
    print("structure: pass")
    return 0


if __name__ == "__main__":
    sys.exit(main())
