#!/usr/bin/env python3
"""The production timer-loop and timer-unit ratchet (design/components/scheduler.md,
hgl-ai#1396, #999 Q3 option a).

Scans production Rust code (`crates/*/src/**/*.rs`, excluding `#[cfg(test)]`,
`#[cfg(feature = "integration-tests")]`, and `tests/`) for
`tokio::time::{interval,interval_at,sleep,sleep_until}` and `std::thread::sleep` calls
outside the explicit Q3-option-a non-job allowlist, plus systemd/launchd timer-unit
generators (`[Timer]`, `OnCalendar`, `OnUnitActiveSec`, `OnUnitInactiveSec`,
`StartCalendarInterval`, `StartInterval`).

The tree must match `ci/timer-loops-baseline.tsv` entry for entry: an unlisted loop or
timer-unit generator fails, a count above its entry fails, and a count below fails until
the baseline is lowered in the same pull request.
"""

from __future__ import annotations

import argparse
import importlib.util
from pathlib import Path
import re
import subprocess
import sys

BASELINE = "ci/timer-loops-baseline.tsv"
KINDS = ("loop", "timer-unit")

# Explicit Q3-option-a non-job internal waits (`(path, fn_name)` -> reason).
# Only job loops belong on the scheduler; heartbeats, lease refreshes, CAS/hub/network/
# Slack/P1 retry backoffs, process/cgroup/cap/upgrade/handover/startup/CLI poll & shutdown
# timeouts, and the scheduler's own clock stay inside their parts.
ALLOWED_WAITS: dict[tuple[str, str], str] = {
    # Heartbeats
    ("crates/bridge/src/service.rs", "heartbeat_loop"): "bridge host heartbeat",
    ("crates/build/src/service.rs", "lane_loop"): (
        "builder heartbeat, lease refresher, handover wait, inbox retry, and job keepalive"
    ),
    ("crates/gh/src/power.rs", "run"): "coordinator main-node heartbeat and power recovery",
    # Lease refreshes and ack keepalives
    ("crates/bridge/src/lib.rs", "serve_inbox"): (
        "seat in_progress keepalive and handover/shutdown/deferred/cleanup waits"
    ),
    ("crates/bridge/src/lib.rs", "fetch_inbox"): "bridge inbox fetch retry backoff",
    ("crates/bridge/src/precheck.rs", "serve"): "bridge precheck seat lease refresh",
    ("crates/bridge/src/precheck.rs", "serve_request"): "single precheck request completion poll",
    ("crates/bridge/src/screen.rs", "run_screen"): "bridge screen seat lease refresh",
    ("crates/bridge/src/screen.rs", "run"): "bridge screen hub retry backoff",
    ("crates/bridge/src/service.rs", "lease_loop"): "bridge seat lease refresh loop",
    ("crates/gh/src/lock.rs", "lease_every"): "coordinator lock acquire poll",
    ("crates/gh/src/lock.rs", "keep"): "coordinator lock lease refresh",
    ("crates/hgl-ai/src/cmd/note.rs", "keep_lease"): "CLI note-wait lease refresh",
    ("crates/install/src/forge/staging.rs", "acquire"): "forge staging lease refresh",
    ("crates/release/src/release_back/store.rs", "keep_release_lease"): "release-back lease refresh",
    ("crates/release/src/release_back/store.rs", "acquire_release_lease_waiting"): (
        "release-back lease acquire poll"
    ),
    # CAS / hub / network / Slack / P1 retry backoffs
    ("crates/bridge/src/dispatch.rs", "fetch_loop"): "bridge dispatcher hub retry backoff",
    ("crates/bridge/src/inbox_record.rs", "sync_release_tries"): "durable release nak retry backoff",
    ("crates/bridge/src/inbox_record.rs", "persist_pending_releases"): "pending release retry backoff",
    ("crates/bridge/src/inbox_record.rs", "sync_watch_tries"): "watch record nak retry backoff",
    ("crates/bridge/src/seat_lease.rs", "take_seat"): "seat lease acquisition retry backoff",
    ("crates/bus/src/decision.rs", "append_decision"): "CAS retry backoff",
    ("crates/bus/src/hosts.rs", "tree_merge"): "CAS retry backoff",
    ("crates/bus/src/hosts.rs", "tree_del_of"): "CAS retry backoff",
    ("crates/bus/src/leases.rs", "ended_put"): "CAS retry backoff",
    ("crates/bus/src/screen.rs", "reserve_rule_id"): "CAS retry backoff",
    ("crates/bus/src/state.rs", "append_line"): "CAS retry backoff",
    ("crates/bus/src/usage.rs", "usage_put"): "CAS retry backoff",
    ("crates/bus/src/usage.rs", "usage_supersede"): "CAS retry backoff",
    ("crates/bus/src/usage.rs", "usage_quota_refusal"): "CAS retry backoff",
    ("crates/bus/src/usage.rs", "usage_provider_turn"): "CAS retry backoff",
    ("crates/console/src/service.rs", "p1_loop"): "console P1 notification retry backoff",
    ("crates/console/src/service.rs", "fold_loop"): "console hub reconnect backoff",
    ("crates/console/src/service.rs", "spawn_persist"): "console CAS/hub persist retry backoff",
    ("crates/console/src/service.rs", "restore_disk_with"): "console disk restore retry backoff",
    ("crates/console/src/service.rs", "start_background"): "console initial hub connect backoff",
    ("crates/gh/src/coord/harvest.rs", "watch"): "harvest subscriber hub reconnect backoff",
    ("crates/gh/src/store.rs", "put_latest"): "CAS retry backoff",
    ("crates/gh/src/store.rs", "append_bounded"): "CAS retry backoff",
    ("crates/gh/src/store.rs", "append_once"): "CAS retry backoff",
    ("crates/gh/src/store.rs", "put_fresh"): "CAS retry backoff",
    ("crates/slack/src/lib.rs", "run"): "Slack Socket Mode reconnect backoff",
    ("crates/slack/src/lib.rs", "clear_startup"): "Slack startup status retry backoff",
    ("crates/slack/src/lib.rs", "pause"): "Slack Socket Mode retry backoff",
    ("crates/slack/src/lib.rs", "drain_feed"): "Slack owner feed retry backoff",
    ("crates/slack/src/web.rs", "post"): "Slack API rate-limit Retry-After wait",
    # Process / cgroup / cap / upgrade / handover / startup / CLI polls and shutdown/TLS timeouts
    ("crates/bridge/src/lock.rs", "registry"): "worktree registry lock poll",
    ("crates/bridge/src/lock.rs", "turn_patiently"): "turn lock poll",
    ("crates/bridge/src/seats/proc.rs", "run_with_env"): "process cgroup poll and shutdown grace timeout",
    ("crates/bridge/src/seats/proc.rs", "gone_within"): "process group exit poll",
    ("crates/build/src/exec/launch.rs", "leader_token"): "leader token handoff poll",
    ("crates/build/src/exec/ssh.rs", "run_with_timeout"): "SSH child exit poll",
    ("crates/build/src/exec/ssh.rs", "connect_via"): "SSH control socket poll",
    ("crates/build/src/exec/ssh.rs", "supervise"): "SSH remote build cancel/exit poll",
    ("crates/build/src/exec/ssh.rs", "fetch"): "SSH fetch child exit poll",
    ("crates/build/src/exec/ssh.rs", "run_step"): "SSH step child exit poll",
    ("crates/build/src/exec/toolchain.rs", "lock"): "toolchain lock file poll",
    ("crates/build/src/log.rs", "serve"): "build log tailer drain poll",
    ("crates/build/src/service.rs", "await_wake"): "builder lane shutdown wake poll",
    ("crates/build/src/service.rs", "finish_handed_over"): "outgoing builder handover drain deadline",
    ("crates/build/src/service.rs", "finish"): "builder process exit wait",
    ("crates/bus/src/build.rs", "next_build_reply"): "build reply wait poll",
    ("crates/bus/src/build.rs", "poll_ordinary_reply"): "build reply wait poll",
    ("crates/bus/src/timers.rs", "acquire_with_poll"): "timer generator lease poll",
    ("crates/bus/src/upgrade.rs", "replaced"): "binary replacement watch poll",
    ("crates/cap/src/container.rs", "reap"): "wait for the reserved cgroup subtree to empty",
    ("crates/cap/src/container.rs", "kill_carriers"): "cgroup carrier drain poll",
    ("crates/cap/src/container.rs", "empty_session"): "systemd scope session drain poll",
    ("crates/cap/src/lib.rs", "scope_runs"): "cap scope startup poll",
    ("crates/cap/src/lib.rs", "run_quiet"): "cap quiet child poll",
    ("crates/cap/src/lib.rs", "drain"): "cap output drain poll",
    ("crates/cap/src/lib.rs", "supervise"): "cap child supervision poll",
    ("crates/cap/src/lib.rs", "drain_session"): "cap session process drain poll",
    ("crates/cap/src/remote_helper.rs", "wait_while"): "remote helper session drain poll",
    ("crates/console/src/service.rs", "run"): "console TLS certificate reload wait",
    ("crates/console/src/service.rs", "serve_until"): "console HTTP shutdown grace timeout",
    ("crates/gh/src/gate.rs", "read_back"): "gate read-back propagation wait",
    ("crates/gh/src/land.rs", "report_wait"): "CLI landing helper progress wait",
    ("crates/gh/src/land.rs", "wait_for_table"): "CLI landing helper table poll",
    ("crates/gh/src/land.rs", "wait_for_hold"): "CLI landing helper hold poll",
    ("crates/gh/src/land.rs", "land_locked_inner"): "CLI merge/check wait poll",
    ("crates/gh/src/land.rs", "main_with"): "CLI landing helper retry pause",
    ("crates/gh/src/merge.rs", "next"): "CLI merge check poll",
    ("crates/hgl-ai/src/cmd/bridge.rs", "wait_for_seats"): "CLI bridge drain poll",
    ("crates/hgl-ai/src/cmd/build.rs", "wait_for_pending_term"): "CLI signal drain wait",
    ("crates/hgl-ai/src/cmd/build.rs", "gate"): "CLI build gate poll",
    ("crates/hgl-ai/src/cmd/build.rs", "wait"): "CLI build wait poll",
    ("crates/hgl-ai/src/cmd/gh/crossing.rs", "stop"): "CLI landing helper stop deadline",
    ("crates/hgl-ai/src/cmd/gh/release_back.rs", "run"): "CLI release-back single-pass check poll",
    ("crates/hgl-ai/src/cmd/gh/release_back.rs", "publish"): "CLI release publish check poll",
    ("crates/hgl-ai/src/cmd/precheck/judgement/remote.rs", "run"): "precheck request completion poll",
    ("crates/install/src/forge/backup.rs", "snapshot_hub_store"): "cold snapshot file scan pause",
    ("crates/install/src/hub.rs", "read_boundary"): "CLI hub boundary canary poll",
    ("crates/install/src/server.rs", "wait_port"): "hub startup port wait poll",
    ("crates/install/src/server.rs", "run_hub"): "hub process restart backoff",
    ("crates/install/src/service/ab_units.rs", "wait_drained"): "systemd A/B unit drain poll",
    ("crates/install/src/sys.rs", "sleep"): "system trait sleep wrapper",
    ("crates/install/src/sys.rs", "probe_hub"): "install hub startup probe poll",
    ("crates/install/src/sys.rs", "probe_once"): "install hub TCP probe poll",
    ("crates/install/src/sys.rs", "exec"): "install command retry pause",
    ("crates/install/src/system.rs", "wait_port"): "install port readiness poll",
    ("crates/owner/src/lib.rs", "wait_folded"): "CLI owner thread fold poll",
    ("crates/release/src/bump/execute.rs", "wait"): "CLI release workflow poll",
    ("crates/release/src/release.rs", "watch_runs"): "CLI release workflow run poll",
    ("crates/release/src/tap.rs", "release"): "CLI Homebrew tap review/bottle workflow poll",
    ("crates/seatbelt/src/fetch_env.rs", "wait_bounded"): "fetch sandbox pipe drain poll",
    ("crates/seatbelt/src/fetch_env.rs", "wait_pipe_or_sleep"): "fetch sandbox pipe wait",
    ("crates/test-hub/src/lib.rs", "stop_graceful"): "test-hub process shutdown poll",
    ("crates/test-hub/src/lib.rs", "wait_for_ports"): "test-hub port startup poll",
    ("crates/tree/src/work.rs", "take"): "worktree lock poll",
    # Scheduler's own clock
    ("crates/bus/src/scheduler.rs", "run_service"): "scheduler service's own tick clock",
}

# Reactive per-call exceptions inside a function that also has a baselined periodic loop.
ALLOWED_CALL_SUBSTRINGS: dict[tuple[str, str], tuple[str, ...]] = {
    ("crates/bridge/src/seats/usage.rs", "run"): ("sleep_until(earliest)",),
}

QUALIFIED_CALL = re.compile(
    r"\b(?:tokio\s*::\s*time\s*::\s*(?:interval|interval_at|sleep|sleep_until)"
    r"|(?:std\s*::\s*)?thread\s*::\s*sleep)\s*\("
)
TIME_ALIAS_CALL = re.compile(r"\btime\s*::\s*(?:interval|interval_at|sleep|sleep_until)\s*\(")
SHORT_CALL = re.compile(r"(?<![.\w:])(interval|interval_at|sleep|sleep_until)\s*\(")
TOKIO_TIME_USE = re.compile(r"\buse\s+[^;]*\btokio\s*::\s*time\b[^;]*;")
STD_THREAD_USE = re.compile(r"\buse\s+[^;]*\bstd\s*::\s*thread\b[^;]*;")
FN_DEF = re.compile(
    r"(?m)^[ \t]*(?:pub(?:\s*\([^)]*\))?\s+)?(?:async\s+)?(?:unsafe\s+)?(?:const\s+)?"
    r"(?:extern\s+\"[^\"]*\"\s+)?fn\s+([A-Za-z_]\w*)\b"
)
TIMER_UNIT = re.compile(
    r"\[Timer\]|(?:(?<![A-Za-z0-9_])|\\n)"
    r"(?:OnCalendar|OnUnitActiveSec|OnUnitInactiveSec|StartCalendarInterval|StartInterval)\b"
)

_spec = importlib.util.spec_from_file_location(
    "timer_loops_literals", Path(__file__).with_name("check-deployment-literals.py")
)
_literals = importlib.util.module_from_spec(_spec)
sys.modules.setdefault(_spec.name, _literals)
_spec.loader.exec_module(_literals)
matching_delimiter = _literals.matching_delimiter

_spec = importlib.util.spec_from_file_location(
    "timer_loops_structure", Path(__file__).with_name("check-structure.py")
)
_structure = importlib.util.module_from_spec(_spec)
sys.modules.setdefault(_spec.name, _structure)
_spec.loader.exec_module(_structure)
production_files = _structure.production_files

_spec = importlib.util.spec_from_file_location(
    "timer_loops_test_time", Path(__file__).with_name("check-test-time.py")
)
_test_time = importlib.util.module_from_spec(_spec)
sys.modules.setdefault(_spec.name, _test_time)
_spec.loader.exec_module(_test_time)
cfg_spans = _test_time.cfg_spans
feature_only = _test_time.feature_only
inner_cfg = _test_time.inner_cfg
mask_spans = _test_time.mask_spans


def line_of(text: str, offset: int) -> int:
    return text.count("\n", 0, offset) + 1


def imported_short_names(no_comments: str) -> tuple[set[str], bool]:
    """Short `interval`/`interval_at`/`sleep`/`sleep_until` names bound from `tokio::time`
    or `std::thread`, plus whether `time::...` is bound via `use tokio::time`."""
    names: set[str] = set()
    time_alias = False
    for match in TOKIO_TIME_USE.finditer(no_comments):
        stmt = match.group(0)
        if re.search(r"\btokio\s*::\s*time\s*(?:;|as\s+time\b|\{\s*self\b)", stmt):
            time_alias = True
        for name in ("interval", "interval_at", "sleep", "sleep_until"):
            if re.search(rf"\b{name}\b", stmt):
                names.add(name)
    for match in STD_THREAD_USE.finditer(no_comments):
        stmt = match.group(0)
        if re.search(r"\bsleep\b", stmt):
            names.add("sleep")
    return names, time_alias


def fn_body_spans(code: str) -> list[tuple[int, int, str]]:
    """Spans `(open_brace, close_brace, fn_name)` for function bodies in `code`."""
    spans: list[tuple[int, int, str]] = []
    for match in FN_DEF.finditer(code):
        name = match.group(1)
        pos = code.find("(", match.end())
        if pos < 0:
            continue
        paren_end = matching_delimiter(code, pos, "(", ")")
        if paren_end is None:
            continue
        i = paren_end + 1
        n = len(code)
        angle = 0
        bracket = 0
        body_open = None
        while i < n:
            ch = code[i]
            if ch == "<":
                angle += 1
            elif ch == ">":
                if angle > 0:
                    angle -= 1
            elif ch == "[":
                bracket += 1
            elif ch == "]":
                if bracket > 0:
                    bracket -= 1
            elif ch == "(" and not bracket:
                end_p = matching_delimiter(code, i, "(", ")")
                if end_p is None:
                    break
                i = end_p
            elif ch == ";" and not angle and not bracket:
                break
            elif ch == "{" and not angle and not bracket:
                body_open = i
                break
            i += 1
        if body_open is None:
            continue
        body_close = matching_delimiter(code, body_open, "{", "}")
        if body_close is not None:
            spans.append((body_open, body_close, name))
    return spans


def enclosing_fn(spans: list[tuple[int, int, str]], offset: int) -> str:
    """Innermost function enclosing `offset`, or `<top>`."""
    best: tuple[int, str] | None = None
    for start, end, name in spans:
        if start <= offset <= end:
            width = end - start
            if best is None or width < best[0]:
                best = (width, name)
    return best[1] if best is not None else "<top>"


def timer_call_offsets(no_comments: str, code: str) -> list[int]:
    """Offsets of `tokio::time::{interval,interval_at,sleep,sleep_until}` and
    `std::thread::sleep` calls in `code`."""
    offsets: set[int] = set()
    for match in QUALIFIED_CALL.finditer(code):
        offsets.add(match.start())
    short_names, time_alias = imported_short_names(no_comments)
    if time_alias:
        for match in TIME_ALIAS_CALL.finditer(code):
            offsets.add(match.start())
    if short_names:
        for match in SHORT_CALL.finditer(code):
            if match.group(1) not in short_names:
                continue
            prefix = code[max(0, match.start() - 12):match.start()]
            if re.search(r"\bfn\s+$", prefix):
                continue
            offsets.add(match.start())
    return sorted(offsets)


def is_allowed_call(path: str, fn_name: str, line_text: str) -> bool:
    if (path, fn_name) in ALLOWED_WAITS:
        return True
    substrings = ALLOWED_CALL_SUBSTRINGS.get((path, fn_name))
    if substrings and any(sub in line_text for sub in substrings):
        return True
    return False


def scan(
    root: Path, files: list[str]
) -> tuple[dict[str, dict[str, list[int]]], dict[tuple[str, str], int]]:
    """`path -> kind -> match offsets` in production code, and first line per `(kind, path)`."""
    rust_files = [path for path in files if path.endswith(".rs")]
    prod = production_files(root, rust_files)
    found: dict[str, dict[str, list[int]]] = {}
    first_lines: dict[tuple[str, str], int] = {}

    for path in sorted(prod):
        no_comments, code = prod[path]
        # Mask integration-only items using `no_comments` (where cfg string literals are intact)
        # and apply those exact spans to both `no_comments` and `code`.
        expr = inner_cfg(no_comments)
        if expr and feature_only(expr):
            continue
        int_spans = cfg_spans(no_comments, feature_only)
        if int_spans:
            no_comments = mask_spans(no_comments, int_spans)
            code = mask_spans(code, int_spans)
        lines = no_comments.splitlines()
        spans = fn_body_spans(code)

        loop_offsets = []
        for offset in timer_call_offsets(no_comments, code):
            ln = line_of(code, offset)
            line_text = lines[ln - 1] if 0 < ln <= len(lines) else ""
            fn_name = enclosing_fn(spans, offset)
            if not is_allowed_call(path, fn_name, line_text):
                loop_offsets.append(offset)
        if loop_offsets:
            found.setdefault(path, {})["loop"] = loop_offsets
            first_lines[("loop", path)] = line_of(code, loop_offsets[0])

        unit_offsets = [m.start() for m in TIMER_UNIT.finditer(no_comments)]
        if unit_offsets:
            found.setdefault(path, {})["timer-unit"] = unit_offsets
            first_lines[("timer-unit", path)] = line_of(no_comments, unit_offsets[0])

    # Also catch any checked-in systemd/launchd timer unit files in packaging/.
    for path in sorted(files):
        if not path.startswith("packaging/"):
            continue
        text = (root / path).read_bytes().decode("utf-8", errors="replace")
        unit_offsets = [m.start() for m in TIMER_UNIT.finditer(text)]
        if unit_offsets:
            found.setdefault(path, {})["timer-unit"] = unit_offsets
            first_lines[("timer-unit", path)] = line_of(text, unit_offsets[0])

    return found, first_lines


def parse_baseline(text: str, source: str = BASELINE) -> dict[tuple[str, str], int]:
    entries: dict[tuple[str, str], int] = {}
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
    output = subprocess.check_output(
        ["git", "-C", str(root), "ls-files", "-z", "--", "crates", "packaging"]
    )
    return [path for path in output.decode().split("\0") if path]


def check(
    root: Path,
) -> tuple[list[str], dict[tuple[str, str], int], dict[str, dict[str, list[int]]]]:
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
        print(f"timer-loops: {error}", file=sys.stderr)
        return 2
    for error in errors:
        print(error, file=sys.stderr)
    totals = ", ".join(
        f"{kind} {sum(len(found.get(path, {}).get(kind, [])) for path in found)}"
        for kind in KINDS
    )
    print(f"timer-loops: {totals}; {len(entries)} baseline entries")
    if errors:
        print(f"timer-loops: {len(errors)} error(s)", file=sys.stderr)
        return 1
    print("timer-loops: pass")
    return 0


if __name__ == "__main__":
    sys.exit(main())
