#!/usr/bin/env python3
"""The test-time ratchet of design/4-non-functional.md Tests 1 and its Never line
(hgl-ai#1072, part of hgl-ai#305).

Counts, by file, in unit-tier test code (code that is not behind the `integration-tests`
feature): sleeps and wall-clock reads outside a paused runtime -- `thread::sleep`,
`tokio::time::sleep` and `timeout` (the `sleep` kind) and `Instant::now`,
`SystemTime::now` (the `clock` kind) -- and real processes and real hubs:
`Command::new` (the `process` kind) and a start of the test hub (the `hub` kind). The
tree must match `ci/test-time-baseline.tsv` entry for entry: a counted file with no
entry fails, a count above its entry fails, and a count below fails until the entry is
lowered in the same pull request. The named outer watchdogs that bound a hung test
(hgl-ai#309) are not counted; `timeout` under a paused runtime (`start_paused`) is not
counted either.
"""

from __future__ import annotations

import argparse
import importlib.util
from collections import defaultdict
import os
from pathlib import Path, PurePosixPath
import re
import subprocess
import sys

BASELINE = "ci/test-time-baseline.tsv"
KINDS = ("sleep", "clock", "process", "hub")

# The outer watchdog helpers that bound a hung test (hgl-ai#309): their real-time
# bodies (a poll limit, a yield between virtual-time steps, a stop bound) are the
# allowed exception to the rule and are not counted.
WATCHDOGS = {
    "crates/bridge/src/tests.rs": (
        "eventually",
        "paused_until",
        "settle",
        "join_paused",
        "stop_paused",
        "turn_lock_paused",
        "stop",
    ),
}

SLEEP = re.compile(
    r"\b(?:thread\s*::\s*sleep|tokio\s*::\s*time\s*::\s*sleep)\s*\(|\btimeout\s*\("
)
CLOCK = re.compile(r"\b(?:Instant|SystemTime)\s*::\s*now\b")
PROCESS = re.compile(r"\bCommand\s*::\s*new\s*\(")
# The canonical hub starts: `TestHub::start()` / `TestHub::try_start()`, and a
# `HubOptions` builder chain ending in `.start()` / `.try_start()`.
HUB = re.compile(r"\b(?:TestHub|HubOptions)\s*::\s*(?:start|try_start)\s*\(")
HUB_CHAIN = re.compile(r"\.\s*(?:start|try_start)\s*\(")
TOKIO_IMPORT = re.compile(
    r"\buse\s+(?:tokio\s*::\s*time|time)\s*::\s*"
    r"(?:Instant\s*;|\{[^}]*\bInstant\b[^}]*\})"
)
STD_IMPORT = re.compile(
    r"\buse\s+std\s*::\s*time\s*::\s*"
    r"(?:Instant\s*;|\{[^}]*\bInstant\b[^}]*\})"
)
PAUSED_ATTR = re.compile(r"#\s*\[\s*[^\[\]]*start_paused[^\[\]]*\]")
CFG_ATTR = re.compile(r"(?m)^[ \t]*#\s*\[\s*cfg\s*\(")
INNER_ATTR = re.compile(r"#\s*!\s*\[")
MOD_DECL = re.compile(r"(?m)^[ \t]*(?:pub(?:\s*\([^)]*\))?\s+)?mod\s+([A-Za-z_]\w*)\s*;")
INLINE_MOD = re.compile(r"(?m)^[ \t]*(?:pub(?:\s*\([^)]*\))?\s+)?mod\s+([A-Za-z_]\w*)\s*\{")
PATH_ATTR = re.compile(r"#\s*\[\s*path\s*=\s*\"([^\"]+)\"\s*\]\s*$")
TEST_BINARY = re.compile(r"crates/[^/]+/tests/[^/]+\.rs$")

_spec = importlib.util.spec_from_file_location(
    "test_time_literals", Path(__file__).with_name("check-deployment-literals.py")
)
_literals = importlib.util.module_from_spec(_spec)
sys.modules.setdefault(_spec.name, _literals)
_spec.loader.exec_module(_literals)
rust_construct_end = _literals.rust_construct_end
matching_delimiter = _literals.matching_delimiter
split_predicates = _literals.split_predicates

_spec = importlib.util.spec_from_file_location(
    "test_time_structure", Path(__file__).with_name("check-structure.py")
)
_structure = importlib.util.module_from_spec(_spec)
sys.modules.setdefault(_spec.name, _structure)
_spec.loader.exec_module(_structure)
production_files = _structure.production_files
module_dir = _structure.module_dir


def cfg_expression(code: str, at: int) -> str:
    """The cfg predicate text starting at the `(` of `cfg(`."""
    opening = code.find("(", at)
    if opening < 0:
        return ""
    closing = matching_delimiter(code, opening, "(", ")")
    if closing is None:
        return ""
    return code[opening + 1:closing]


def attribute_end(code: str, attr: re.Match) -> int | None:
    """The offset just past the `#[...]` attribute's closing bracket."""
    closing = matching_delimiter(code, attr.start() + 1, "[", "]")
    return closing + 1 if closing is not None else None


def compiled_under_test(expression: str) -> bool:
    """True when plain `cfg(test)` (the unit tier) satisfies the expression."""
    expression = expression.strip()
    if expression == "test":
        return True
    negated = re.match(r"not\s*\(", expression)
    if negated:
        closing = matching_delimiter(expression, negated.end() - 1, "(", ")")
        if closing == len(expression) - 1:
            return not compiled_under_test(expression[negated.end():closing])
        return False
    match = re.match(r"(all|any)\s*\(", expression)
    if not match:
        return False
    closing = matching_delimiter(expression, match.end() - 1, "(", ")")
    if closing != len(expression) - 1:
        return False
    parts = split_predicates(expression[match.end():closing])
    if match.group(1) == "all":
        return all(compiled_under_test(part) for part in parts)
    return bool(parts) and any(compiled_under_test(part) for part in parts)


def feature_only(expression: str) -> bool:
    """True when the expression is satisfied only with the integration-tests feature."""
    expression = expression.strip()
    if re.fullmatch(r"feature\s*=\s*\"integration-tests\"", expression):
        return True
    match = re.match(r"(all|any)\s*\(", expression)
    if not match:
        return False
    closing = matching_delimiter(expression, match.end() - 1, "(", ")")
    if closing != len(expression) - 1:
        return False
    parts = split_predicates(expression[match.end():closing])
    if match.group(1) == "all":
        return any(feature_only(part) for part in parts)
    return bool(parts) and all(feature_only(part) for part in parts)


def cfg_spans(code: str, keep: callable) -> list[tuple[int, int]]:
    """The spans of the items whose cfg attribute satisfies `keep`. Items nest: a kept
    item inside a masked one stays kept, and the other way around."""
    spans = []
    for attribute in CFG_ATTR.finditer(code):
        expression = cfg_expression(code, attribute.end() - 1)
        if not expression:
            continue
        end = attribute_end(code, attribute)
        if end is None:
            continue
        span_end = rust_construct_end(code, end)
        if span_end is None:
            continue
        if keep(expression):
            spans.append((attribute.start(), span_end))
    return spans


def mask_outside(code: str, keep_spans: list[tuple[int, int]]) -> str:
    """Blank everything except the kept spans; a nested span's fate wins."""
    if not keep_spans:
        return re.sub(r"[^\n]", " ", code)
    chars = list(code)
    opens = defaultdict(list)
    closes = set()
    for start, end in keep_spans:
        opens[start].append(end)
        closes.add(end)
    stack = []
    for position in range(len(code)):
        for end in opens.get(position, []):
            stack.append(end)
        if position in closes:
            stack = [end for end in stack if end != position]
        if not stack and code[position] != "\n":
            chars[position] = " "
    return "".join(chars)


def mask_spans(code: str, spans: list[tuple[int, int]]) -> str:
    """Blank the given spans (an inner kept span inside a masked one stays masked)."""
    chars = list(code)
    for start, end in spans:
        for position in range(start, min(end, len(code))):
            if code[position] != "\n":
                chars[position] = " "
    return "".join(chars)


def inner_cfg(code: str) -> str | None:
    """The expression of a leading inner `#![cfg(...)]` attribute, past comments."""
    position = 0
    while position < len(code):
        while position < len(code) and code[position].isspace():
            position += 1
        if code.startswith("//", position):
            end = code.find("\n", position)
            position = len(code) if end < 0 else end + 1
            continue
        if code.startswith("/*", position):
            end = code.find("*/", position + 2)
            position = len(code) if end < 0 else end + 2
            continue
        break
    inner = INNER_ATTR.match(code, position)
    if not inner:
        return None
    expression = cfg_expression(code, inner.end() - 1)
    return expression or None


def without_integration(code: str) -> str:
    """Blank what a plain unit-tier build does not compile: items satisfied only with
    the integration feature, and a whole file behind an inner `#![cfg(feature)]`."""
    expression = inner_cfg(code)
    if expression and feature_only(expression):
        return re.sub(r"[^\n]", " ", code)
    return mask_spans(code, cfg_spans(code, feature_only))


def without_watchdogs(code: str, helpers: tuple[str, ...]) -> str:
    """Blank the bodies of the named watchdog helpers."""
    spans = []
    for name in helpers:
        for match in re.compile(r"\bfn\s+" + re.escape(name) + r"\b").finditer(code):
            end = rust_construct_end(code, match.start())
            if end is not None:
                spans.append((match.start(), end))
    return mask_spans(code, spans)


def paused_spans(code: str) -> list[tuple[int, int]]:
    """The spans of items whose attribute starts a paused runtime (`start_paused`)."""
    spans = []
    for attribute in PAUSED_ATTR.finditer(code):
        end = rust_construct_end(code, attribute.end())
        if end is not None:
            spans.append((attribute.start(), end))
    return spans


def test_texts(root: Path, files: list[str]) -> tuple[dict[str, str], set[str]]:
    """Each tracked Rust file's unit-tier test text: what a plain `cargo test` compiles
    as test code. Production files keep only their test-compiled items; other files keep
    their whole text. Items satisfied only with the integration feature are blanked
    everywhere, so the module graph that remains is the unit tier's graph."""
    production = set(production_files(root, files))
    texts = {}
    for path in files:
        data = (root / path).read_bytes()
        text = data.decode("utf-8", errors="replace")
        if path in production:
            text = mask_outside(text, cfg_spans(text, compiled_under_test))
        texts[path] = without_integration(text)
    return texts, production


def inline_mod_spans(raw: str) -> list[tuple[int, int, str]]:
    """Spans `(open_brace, close_brace, dir_segment)` of inline `mod name { ... }` blocks."""
    code = _literals.rust_code(raw)
    spans = []
    for match in INLINE_MOD.finditer(code):
        opening = match.end() - 1
        closing = matching_delimiter(code, opening, "{", "}")
        if closing is not None:
            line_start = raw.rfind("\n", 0, match.start()) + 1
            previous = raw[:line_start].rstrip()
            attr = PATH_ATTR.search(previous[previous.rfind("\n") + 1:])
            segment = attr.group(1) if attr else match.group(1)
            spans.append((opening, closing, segment))
    spans.sort(key=lambda item: item[0])
    return spans


def test_graph(texts: dict[str, str], raw_texts: dict[str, str]) -> dict[str, list[str]]:
    """The unit-tier test module graph: parent file -> module files it declares."""
    graph = defaultdict(list)
    for path, text in texts.items():
        # A `crates/*/tests/*.rs` file is a crate root: its `mod x;` declarations
        # resolve in its own directory, not a sidecar `x/` beside the file.
        if TEST_BINARY.search(path):
            base = str(PurePosixPath(path).parent)
        else:
            base = module_dir(path)
        inline = inline_mod_spans(raw_texts[path])
        for match in MOD_DECL.finditer(text):
            name = match.group(1)
            enclosing = [mod for start, end, mod in inline if start < match.start() < end]
            mod_base = os.path.normpath("/".join([base, *enclosing])) if enclosing else base
            line_start = text.rfind("\n", 0, match.start()) + 1
            previous = text[:line_start].rstrip()
            attr = PATH_ATTR.search(previous[previous.rfind("\n") + 1:])
            if attr:
                parent = PurePosixPath(mod_base) if enclosing else PurePosixPath(path).parent
                candidates = [os.path.normpath(str(parent / attr.group(1)))]
            else:
                candidates = [f"{mod_base}/{name}.rs", f"{mod_base}/{name}/mod.rs"]
            graph[path].extend(candidates)
    return graph


def unit_test_files(root: Path, files: list[str]) -> dict[str, str]:
    """The unit-tier test files with their counted text: a production file's inline
    test items, a `tests/` binary, and the module files they declare, with the named
    watchdog bodies blanked. A file behind an integration-only declaration is never
    reached: the declaring item is blanked."""
    production = set(production_files(root, files))
    raw_texts = {
        path: (root / path).read_bytes().decode("utf-8", errors="replace")
        for path in files
    }
    texts = {}
    for path, text in raw_texts.items():
        if path in production:
            text = mask_outside(text, cfg_spans(text, compiled_under_test))
        texts[path] = without_integration(text)
    graph = test_graph(texts, raw_texts)
    present = set(texts)
    compiled = {
        path: text
        for path, text in texts.items()
        if (path in production and text.strip())
        or TEST_BINARY.search(path)
    }
    reached = dict(compiled)
    pending = list(compiled)
    while pending:
        path = pending.pop()
        for candidate in graph.get(path, []):
            if candidate in present and candidate not in reached:
                reached[candidate] = texts[candidate]
                pending.append(candidate)
    return {
        path: without_watchdogs(text, WATCHDOGS.get(path, ()))
        for path, text in reached.items()
    }


def line_of(text: str, offset: int) -> int:
    return text.count("\n", 0, offset) + 1


def instant_is_wall(match: re.Match, full_text: str, counted_text: str) -> bool:
    """Whether an `Instant::now` match reads the wall clock: a Tokio-qualified path is
    virtual, a std-qualified path is the wall clock, and a bare name follows the file's
    `use` bindings (a glob such as `use super::*` carries the file's own binding)."""
    window = counted_text[max(0, match.start() - 60):match.start()]
    if re.search(r"(?:^|[^:\w])(?:std\s*::\s*)time\s*::\s*$", window):
        return True
    if re.search(r"(?:^|[^:\w])(?:tokio\s*::\s*)?time\s*::\s*$", window):
        return False
    if TOKIO_IMPORT.search(full_text) and not STD_IMPORT.search(full_text):
        return False
    return True


def hub_matches(text: str) -> list[re.Match]:
    """Test-hub starts: the canonical static calls, and a `HubOptions` builder chain
    that ends in `.start()` / `.try_start()`."""
    matches = list(HUB.finditer(text))
    for match in HUB_CHAIN.finditer(text):
        if "HubOptions" in text[max(0, match.start() - 600):match.start()]:
            matches.append(match)
    return matches


def scan(root: Path, files: list[str]) -> tuple[dict[str, dict[str, list[int]]], dict[tuple[str, str], int]]:
    """path -> kind -> match offsets in unit-tier test code, and the first match line
    of each counted (path, kind)."""
    found = {}
    first_lines = {}
    for path, text in sorted(unit_test_files(root, files).items()):
        full_text = (root / path).read_text()
        text = _structure.strip_comments(text)[1]
        paused = paused_spans(text)
        matches_by_kind = {
            "sleep": list(SLEEP.finditer(text)),
            "clock": [
                match for match in CLOCK.finditer(text)
                if match.group(0).startswith("SystemTime") or instant_is_wall(match, full_text, text)
            ],
            "process": list(PROCESS.finditer(text)),
            "hub": hub_matches(text),
        }
        if paused:
            matches_by_kind["sleep"] = [
                match for match in matches_by_kind["sleep"]
                if not any(start <= match.start() < end for start, end in paused)
            ]
        for kind in KINDS:
            if matches_by_kind[kind]:
                found.setdefault(path, {})[kind] = [match.start() for match in matches_by_kind[kind]]
                first_lines[(kind, path)] = line_of(text, matches_by_kind[kind][0].start())
    return found, first_lines


def parse_baseline(text: str, source: str = BASELINE) -> dict[tuple[str, str], int]:
    entries = {}
    for number, line in enumerate(text.splitlines(), 1):
        if not line.strip() or line.startswith("#"):
            continue
        fields = line.split("\t")
        if len(fields) != 4:
            raise ValueError(f"{source}:{number}: expected kind, path, count and reason")
        kind, path, value, reason = fields
        if kind not in KINDS or not path or not reason.strip():
            raise ValueError(f"{source}:{number}: unknown kind or empty path or reason")
        if not value.isdigit() or int(value) < 1:
            raise ValueError(f"{source}:{number}: count must be positive")
        if (kind, path) in entries:
            raise ValueError(f"{source}:{number}: duplicate {kind} entry {path}")
        entries[(kind, path)] = int(value)
    return entries


def compare(
    entries: dict[tuple[str, str], int],
    found: dict[str, dict[str, list[int]]],
    first_lines: dict[tuple[str, str], int],
) -> list[str]:
    errors = []
    for path, offsets in sorted(found.items()):
        for kind in KINDS:
            have = len(offsets.get(kind, []))
            want = entries.get((kind, path), 0)
            if want == 0:
                if have:
                    errors.append(
                        f"{path}:{first_lines[(kind, path)]}: {kind} counted {have} "
                        f"with no baseline entry"
                    )
            elif have == 0:
                errors.append(
                    f"{path}: baseline {kind} entry {want} is stale (counted 0); delete it"
                )
            elif have > want:
                errors.append(
                    f"{path}:{first_lines[(kind, path)]}: baseline {kind} {want}, "
                    f"counted {have}; a rise is rejected"
                )
            elif have < want:
                errors.append(
                    f"{path}: baseline {kind} {want}, counted {have}; lower the entry"
                )
    for kind, path in sorted(
        set(entries) - {(kind, path) for path in found for kind in KINDS}
    ):
        errors.append(
            f"{path}: baseline {kind} entry {entries[(kind, path)]} is stale "
            f"(counted 0); delete it"
        )
    return errors


def tracked(root: Path) -> list[str]:
    output = subprocess.check_output(["git", "-C", str(root), "ls-files", "-z", "--", "crates"])
    return [path for path in output.decode().split("\0") if path.endswith(".rs")]


def check(root: Path) -> tuple[list[str], dict[tuple[str, str], int], dict[str, dict[str, list[int]]]]:
    baseline_path = root / BASELINE
    entries = parse_baseline(baseline_path.read_text() if baseline_path.exists() else "")
    found, first_lines = scan(root, tracked(root))
    errors = compare(entries, found, first_lines)
    return errors, entries, found


def render(found: dict[str, dict[str, list[int]]]) -> str:
    lines = []
    for path in sorted(found):
        for kind in KINDS:
            if found[path].get(kind):
                lines.append(f"{kind}\t{path}\t{len(found[path][kind])}\tTODO")
    return "\n".join(lines) + "\n"


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--root", type=Path, default=Path(__file__).resolve().parent.parent)
    parser.add_argument("--print", action="store_true", help="print the counted tree as baseline rows")
    args = parser.parse_args()
    root = args.root.resolve()
    if args.print:
        found, _ = scan(root, tracked(root))
        sys.stdout.write(render(found))
        return 0
    try:
        errors, entries, found = check(root)
    except (ValueError, LookupError) as error:
        print(f"test-time: {error}", file=sys.stderr)
        return 2
    for error in errors:
        print(error, file=sys.stderr)
    totals = ", ".join(
        f"{kind} {sum(len(found.get(path, {}).get(kind, [])) for path in found)}"
        for kind in KINDS
    )
    print(f"test-time: {totals}; {len(entries)} baseline entries")
    if errors:
        print(f"test-time: {len(errors)} error(s)", file=sys.stderr)
        return 1
    print("test-time: pass")
    return 0


if __name__ == "__main__":
    sys.exit(main())
