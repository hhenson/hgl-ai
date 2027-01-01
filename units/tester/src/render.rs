//! Bounded human-readable build summaries, shared by the CLI and bridge receipts.

use std::fmt::Write as _;

use serde_json::Value;

use crate::{
    build::{BuildStatus, SlotUse, StepStatus, Summary},
    flakes::{Groups, ranked},
};

/// Errors and failing tests shown in the text and kept on the hub.
pub const SHOWN: usize = 20;
/// Bound on the text summary, in bytes.
pub const TEXT_LIMIT: usize = 4096;

fn step_counts(s: &Summary) -> (usize, usize, usize) {
    let count = |status: StepStatus| s.steps.iter().filter(|x| x.status == status).count();
    (
        count(StepStatus::Pass),
        count(StepStatus::Fail),
        count(StepStatus::Skipped),
    )
}

fn ms(ms: u64) -> String {
    if ms < 10_000 {
        format!("{:.1}s", ms as f64 / 1000.0)
    } else if ms < 120_000 {
        format!("{}s", ms / 1000)
    } else if ms < 7_200_000 {
        format!("{}m{:02}s", ms / 60_000, (ms / 1000) % 60)
    } else {
        format!("{}h{:02}m", ms / 3_600_000, (ms / 60_000) % 60)
    }
}

fn size(bytes: u64) -> String {
    crate::cap::format_size(bytes)
}

fn cut(s: &str, width: usize) -> String {
    let flat: String = s
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" | ");
    if flat.len() <= width {
        return flat;
    }
    let mut end = width.saturating_sub(3);
    while !flat.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &flat[..end])
}

fn log_name(s: &Summary, step: &str, source: Option<&str>) -> String {
    if let Some(src) = source {
        return src.to_string();
    }
    s.steps
        .iter()
        .find(|x| x.name == step)
        .and_then(|x| x.log.as_deref())
        .map(|l| l.rsplit(['/', '\\']).next().unwrap_or(l).to_string())
        .unwrap_or_else(|| format!("{step}.log"))
}

/// The text summary, at most [`TEXT_LIMIT`] bytes.
pub fn render(s: &Summary) -> String {
    fit("read summary.json", |width, shown| {
        render_at(s, width, shown)
    })
}

/// The text of `at` for the widest lines and the most findings that [`TEXT_LIMIT`] has room
/// for. `rest` says where to read what is cut even so.
fn fit(rest: &str, at: impl Fn(usize, usize) -> String) -> String {
    for width in [220, 160, 110, 80] {
        let t = at(width, SHOWN);
        if t.len() <= TEXT_LIMIT {
            return t;
        }
    }
    for n in (0..SHOWN).rev() {
        let t = at(80, n);
        if t.len() <= TEXT_LIMIT {
            return t;
        }
    }
    let mut t = at(60, 0);
    if t.len() > TEXT_LIMIT {
        let mut end = TEXT_LIMIT - 40;
        while !t.is_char_boundary(end) {
            end -= 1;
        }
        t.truncate(end);
        let _ = write!(t, "\n... cut; {rest}\n");
    }
    t
}

/// A commit's first characters. A base can also be a branch with any name.
fn short(s: &str) -> &str {
    s.char_indices().nth(12).map_or(s, |(end, _)| &s[..end])
}

/// The commit that ran and what it was merged onto, for a first line.
fn commits(s: &Summary) -> String {
    let head = s
        .head
        .as_deref()
        .map(|h| format!(" at {}", short(h)))
        .unwrap_or_default();
    let dirty = if s.worktree {
        "+worktree"
    } else if s.dirty {
        "+changes"
    } else {
        ""
    };
    let base = s
        .base
        .as_deref()
        .map(|b| format!(" onto {}", short(b)))
        .unwrap_or_default();
    format!("{head}{dirty}{base}")
}

fn via(s: &Summary) -> String {
    s.proxy
        .as_deref()
        .map(|p| format!(", via {p}"))
        .unwrap_or_default()
}

fn render_at(s: &Summary, width: usize, shown: usize) -> String {
    let mut o = String::new();
    let _ = writeln!(
        o,
        "build {} {}{} on {} ({}{}): {} in {}",
        s.id,
        s.repo,
        commits(s),
        s.host,
        s.platform,
        via(s),
        s.status.as_str().to_uppercase(),
        ms(s.wall_ms)
    );
    body(&mut o, s, None, width, shown);
    o
}

/// The text of `test status`, from the run's document `row` and its summary `s`: at most
/// [`TEXT_LIMIT`] bytes and, after them, the command that gets past the state.
pub fn status(row: &Value, s: &Summary, way: Option<&str>) -> String {
    let mut t = fit("`--json` gives the whole run", |width, shown| {
        status_at(row, s, width, shown)
    });
    if let Some(way) = way {
        let _ = writeln!(t, "way out: {way}");
    }
    t
}

fn status_at(row: &Value, s: &Summary, width: usize, shown: usize) -> String {
    let text = |v: &Value| v.as_str().map(|v| cut(v, width));
    let mut o = format!("test run {} {}", s.id, s.repo);
    // A rehearsal is of a set of units, and names none.
    if let Some(unit) = text(&row["unit"]) {
        let _ = write!(o, "/{unit}");
    }
    let _ = write!(o, "{} on {} ({}", commits(s), s.host, s.platform);
    if let Some(arch) = text(&row["arch"]) {
        let _ = write!(o, "-{arch}");
    }
    let _ = write!(o, "{}): {}", via(s), s.status.as_str().to_uppercase());
    // What has not started took no time.
    if s.wall_ms > 0 || matches!(s.status, BuildStatus::Pass | BuildStatus::Fail) {
        let _ = write!(o, " in {}", ms(s.wall_ms));
    }
    o.push('\n');
    let kind = text(&row["purpose"]).or_else(|| text(&row["kind"]));
    let build = text(&row["build"]).map(|b| format!("build {b}"));
    let about: Vec<_> = [kind, build].into_iter().flatten().collect();
    if !about.is_empty() {
        let _ = writeln!(o, "  {}", about.join(", "));
    }
    if let Some(by) = text(&row["replaced"]["by"]) {
        let _ = writeln!(o, "  replaced by test run {by}");
    }
    let fetch = &row["fetching"];
    if s.status == BuildStatus::Running
        && let (Some(file), Some(files)) = (fetch["file"].as_u64(), fetch["files"].as_u64())
    {
        let _ = write!(o, "  fetching artifact {file} of {files}");
        if let (Some(done), Some(size)) = (fetch["bytes"].as_u64(), fetch["size"].as_u64()) {
            let _ = write!(o, ", {done} of {size} bytes");
        }
        o.push('\n');
    }
    body(&mut o, s, Some(row), width, shown);
    o
}

/// All that follows the first line.
fn body(o: &mut String, s: &Summary, row: Option<&Value>, width: usize, shown: usize) {
    let rows = row.and_then(|r| r["steps"].as_array());
    if let Some(rev) = s.recipe_rev {
        let _ = write!(o, "  imported recipe r{rev}");
        if let Some(sha) = &s.checkout_sha {
            let _ = write!(o, ", checkout {sha}");
        }
        o.push('\n');
    }
    if let Some(source) = &s.source_head {
        let _ = writeln!(o, "  source head {source}");
    }
    if let Some(tree) = &s.tree {
        let _ = writeln!(o, "  tested tree {tree}");
    }
    match s.slot {
        Some(SlotUse::Warm) => o.push_str("  warm: in the change's build slot\n"),
        Some(SlotUse::Cold) => {
            o.push_str("  cold: from scratch, without using the change's warm slot\n");
        }
        None => {}
    }
    if s.worktree {
        o.push_str(
            "  worktree build: the role's tree as it stands, not a pushed commit; no verdict\n",
        );
    }
    if let Some(r) = &s.reused {
        let how = match r.how {
            crate::build::ReuseKind::Attached => "attached to the identical build",
            crate::build::ReuseKind::Pass => "answered by the recent pass of the identical build",
        };
        let _ = writeln!(
            o,
            "  reused: {how} {} on {}; nothing ran again (logs: `hgl-ai test log {} --step STEP`)",
            r.from, r.host, r.from
        );
    }
    if let Some(reason) = s.placement() {
        let _ = writeln!(o, "  {reason}");
    }
    if let Some(q) = s.queued_ms {
        let _ = writeln!(o, "  queued {} before it started", ms(q));
    }
    if let Some(n) = s.queue_position.filter(|_| s.status == BuildStatus::Queued) {
        let _ = writeln!(o, "  position {n} in the queue of {}", s.host);
    }
    if let Some(wait) = row.and_then(|r| r["handover"].as_str()) {
        let _ = writeln!(o, "  standby {wait}");
    } else if let Some(r) = &s.reason {
        let _ = writeln!(o, "  {}", cut(r, width));
    }
    if let Some(wait) = &s.admission {
        let reason = match wait.reason.as_str() {
            "backfill" => "an earlier step",
            "memory-pool" => "memory in the pool",
            "mem-available" => "available host memory",
            _ => "step admission",
        };
        let _ = write!(
            o,
            "  waiting: step {} waits for {reason} (needs {}, pool {}",
            cut(&wait.step, 60),
            size(wait.request_bytes),
            size(wait.pool_bytes)
        );
        if let Some(bytes) = wait.pool_free_bytes {
            let _ = write!(o, ", {} left in pool", size(bytes));
        }
        if let Some(bytes) = wait.available_bytes {
            let _ = write!(o, ", {} available on host", size(bytes));
        }
        if let Some(bytes) = wait.ahead_bytes {
            let _ = write!(o, ", earlier request {}", size(bytes));
        }
        o.push_str(")\n");
    } else {
        for name in s.waiting_jobs.keys() {
            let _ = writeln!(o, "  waiting: step {} waits for admission", cut(name, 60));
        }
    }
    if !s.steps.is_empty() {
        let (passed, failed, skipped) = step_counts(s);
        let _ = write!(
            o,
            "  steps: {passed} passed, {failed} failed, {skipped} skipped"
        );
        for status in [StepStatus::NotRun, StepStatus::Stopped, StepStatus::Running] {
            let n = s.steps.iter().filter(|x| x.status == status).count();
            if n > 0 {
                let _ = write!(o, ", {n} {}", status.as_str());
            }
        }
        o.push('\n');
    }
    let wname = s
        .steps
        .iter()
        .map(|x| x.name.len())
        .max()
        .unwrap_or(4)
        .max(4);
    for (index, st) in s.steps.iter().enumerate() {
        let mut line = format!(
            "  {:<wname$} {:<8} {:>7}",
            st.name,
            st.status.as_str(),
            if st.wall_ms > 0
                || (matches!(st.status, StepStatus::Pass | StepStatus::Fail)
                    && rows.is_none_or(|rows| {
                        rows.get(index)
                            .is_some_and(|row| row["wall_ms"].is_number())
                    }))
            {
                ms(st.wall_ms)
            } else {
                "-".into()
            }
        );
        if let Some(start) = st.start_offset_ms {
            let _ = write!(line, " start +{start}ms");
        }
        if let Some(wait) = st.admission_wait_ms {
            let _ = write!(line, " admission {wait}ms");
        }
        if let Some(jobs) = st.jobs {
            let _ = write!(line, " jobs {jobs}");
        }
        if let Some(jobs) = st.cmake_jobs {
            let _ = write!(line, " cmake {jobs}");
        }
        if let Some(c) = st.cpu_ms {
            let _ = write!(line, " cpu {}", ms(c));
        }
        if let Some(reserved) = st.reserved_bytes {
            let _ = write!(line, " reserved {}", size(reserved));
        }
        match (st.peak_bytes, st.cap_bytes) {
            (Some(p), Some(c)) => {
                let _ = write!(line, " peak {}/{}", size(p), size(c));
            }
            (Some(p), None) => {
                let _ = write!(line, " peak {}", size(p));
            }
            _ => {}
        }
        if let Some(c) = &st.cache {
            let _ = write!(line, " Cargo cache {c}");
        }
        if let Some(c) = &st.cxx_cache {
            let hits = u64::from(c.hits);
            let total = hits + u64::from(c.misses);
            let _ = write!(line, " ccache {hits}/{total}");
            if let Some(percent) = (100 * hits).checked_div(total) {
                let _ = write!(line, " ({percent}%)");
            }
            if c.uncacheable != 0 {
                let _ = write!(line, " {} uncacheable", c.uncacheable);
                if let Some(b) = &c.breakdown {
                    let _ = write!(
                        line,
                        " (explicit PCH {}, implicit PCH {}, other bypass {}, ccache {})",
                        b.explicit_pch, b.implicit_pch, b.other_bypass, b.ccache
                    );
                }
            }
            if let Some(commit) = &c.seed {
                let _ = write!(line, " selected seed {commit}");
            }
        }
        if let Some(e) = st.exit.filter(|e| *e != 0) {
            let _ = write!(line, " exit {e}");
        }
        if let Some(l) = &st.limit {
            let _ = write!(line, " {l} limit");
        }
        if let Some(first) = &st.first_attempt {
            let label = if st.flaky { "flaky" } else { "retried" };
            let _ = write!(line, " {label} ({}@first failed", st.name);
            if let Some(exit) = first.exit {
                let _ = write!(line, " exit {exit}");
            }
            let _ = write!(line, " in {})", ms(first.wall_ms));
        } else if st.flaky {
            line.push_str(" flaky");
        }
        if st.left_for == Some(crate::build::LeftFor::Train) {
            line.push_str(" (left for the train)");
        } else if let Some(skip) = st.trigger_skip {
            let _ = write!(line, " ({})", skip.reason());
        } else if let Some(selection) = st.selection {
            let _ = write!(line, " ({})", selection.reason());
        }
        if let Some(n) = st.changed_paths {
            let _ = write!(line, " (tests chosen from {n} changed paths)");
        }
        if let Some(r) = &st.reason {
            let _ = write!(line, ": {}", cut(r, width));
        }
        let _ = writeln!(o, "{line}");
    }
    if s.errors_total > 0 {
        let n = s.errors.len().min(shown);
        let _ = writeln!(o, "errors: {} (first {n})", s.errors_total);
        for e in s.errors.iter().take(n) {
            let mut at = String::new();
            if let Some(f) = &e.file {
                at.push_str(f);
                if let Some(l) = e.line {
                    let _ = write!(at, ":{l}");
                    if let Some(c) = e.col {
                        let _ = write!(at, ":{c}");
                    }
                }
                at.push(' ');
            }
            if let Some(c) = &e.code {
                let _ = write!(at, "[{c}] ");
            }
            let times = if e.count > 1 {
                format!(" (x{})", e.count)
            } else {
                String::new()
            };
            let _ = writeln!(
                o,
                "  {at}{}{times}  [{} {}-{}]",
                cut(&e.message, width),
                log_name(s, &e.step, e.source.as_deref()),
                e.start,
                e.end
            );
        }
    }
    let t = &s.tests;
    if t.passed + t.failed + t.skipped > 0 {
        let _ = writeln!(
            o,
            "tests: {} passed, {} failed, {} skipped",
            t.passed, t.failed, t.skipped
        );
        let n = t.failures.len().min(shown);
        for f in t.failures.iter().take(n) {
            let _ = writeln!(
                o,
                "  FAILED {}: {}  [{} {}-{}]",
                f.name,
                cut(&f.message, width),
                log_name(s, &f.step, f.source.as_deref()),
                f.start,
                f.end
            );
        }
        if (t.failed as usize) > n {
            let _ = writeln!(o, "  ... {} more failing", t.failed as usize - n);
        }
    }
    if s.warnings_total > 0 {
        let mut kinds: Vec<(&String, &u64)> = s.warnings.iter().collect();
        kinds.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
        let shown_kinds: Vec<String> = kinds
            .iter()
            .take(12)
            .map(|(k, n)| format!("{k} {n}"))
            .collect();
        let more = if kinds.len() > 12 { ", ..." } else { "" };
        let _ = writeln!(
            o,
            "warnings: {} ({}{more})",
            s.warnings_total,
            shown_kinds.join(", ")
        );
    }
    // A run that waits has no log yet.
    if s.status == BuildStatus::Queued {
        return;
    }
    let location = if s.log_dir.is_empty() {
        String::new()
    } else {
        format!("{} ", s.log_dir)
    };
    let _ = writeln!(
        o,
        "log: {location}on {} (hgl-ai test log {} --step STEP|REPORT --bytes START-END)",
        s.proxy.as_deref().unwrap_or(&s.host),
        s.id
    );
}

/// `1.2G`, `340M`, `12K`, `512B`.
pub fn human_bytes(b: u64) -> String {
    // Decimal units, as `min_free_gb` and the free space beside them (`df -H`).
    const K: f64 = 1000.0;
    let f = b as f64;
    if f >= K * K * K {
        format!("{:.1} GB", f / (K * K * K))
    } else if f >= K * K {
        format!("{:.0} MB", f / (K * K))
    } else if f >= K {
        format!("{:.0} kB", f / K)
    } else {
        format!("{b} B")
    }
}

/// Columns as wide as their widest cell, two spaces apart.
fn table(head: &[&str], rows: &[Vec<String>]) -> String {
    let head: Vec<String> = head.iter().map(|h| (*h).to_owned()).collect();
    let lines = || std::iter::once(&head).chain(rows);
    let wide = |i: usize| lines().map(|l| l[i].chars().count()).max().unwrap_or(0);
    let widths: Vec<usize> = (0..head.len()).map(wide).collect();
    let line = |cells: &Vec<String>| {
        let mut o = String::new();
        for (cell, width) in cells.iter().zip(&widths) {
            let _ = write!(o, "{cell:<width$}  ");
        }
        o.trim_end().to_owned()
    };
    lines().map(line).collect::<Vec<_>>().join("\n")
}

/// A value of a row as one line, `-` where the row has none.
fn cell(v: &Value) -> String {
    match v {
        Value::Null => "-".to_owned(),
        Value::String(s) => cut(s, 220),
        v => v.to_string(),
    }
}

/// The columns of `test list`, by their fields' names.
const RUN: [(&str, &str); 8] = [
    ("ID", "id"),
    ("STATUS", "status"),
    ("REPO", "repo"),
    ("UNIT", "unit"),
    ("PLATFORM", "platform"),
    ("HOST", "host"),
    ("PURPOSE", "purpose"),
    ("STARTED AT", "started_at"),
];

/// The text of `test list`, from the run documents.
pub fn runs(rows: &[Value]) -> String {
    if rows.is_empty() {
        return "no matching test runs".into();
    }
    let lines: Vec<_> = rows
        .iter()
        .map(|row| RUN.map(|(_, name)| cell(&row[name])).to_vec())
        .collect();
    table(&RUN.map(|(title, _)| title), &lines)
}

/// The text of `test flakes`.
pub fn flakes(groups: &Groups) -> String {
    let rows: Vec<_> = ranked(groups)
        .into_iter()
        .map(|(key, rate)| {
            let unit = key.split_once('/').map_or(key, |(_, unit)| unit);
            let advice = if rate.move_to_integration {
                "move to integration"
            } else {
                ""
            };
            vec![
                rate.repo.clone(),
                unit.to_owned(),
                rate.platform.to_string(),
                rate.step.clone(),
                format!("{}/{}", rate.flakes, rate.runs),
                format!("{:.1}%", rate.percent()),
                advice.to_owned(),
            ]
        })
        .collect();
    if rows.is_empty() {
        return "no matching test ran in the last 7 days".into();
    }
    let head = [
        "REPO",
        "UNIT",
        "PLATFORM",
        "STEP",
        "FLAKES/RUNS",
        "7-DAY RATE",
        "",
    ];
    table(&head, &rows)
}

/// Live queue counts and the effective default ceiling. JSON retains all rule details.
pub fn resources(rows: &[Value]) -> String {
    if rows.is_empty() {
        return "no tester has shown its figures".into();
    }
    let head = [
        "HOST",
        "SLOTS",
        "USED",
        "WAITING",
        "SHORT SLOTS",
        "SHORT MIN",
        "CPUS/STEP",
        "LOAD 1M",
        "FOR STEPS",
        "RESERVED",
        "IN USE",
        "GROWTH",
        "OLDEST WAIT",
        "AFTER FAILURE",
        "SHORT MIN",
        "STATUS",
    ];
    let mut lines = Vec::new();
    for row in rows {
        let good = &row["in_force"];
        let fig = &good["figures"];
        let pool = good["pool_bytes"].as_u64().map_or("-".into(), size);
        let load = row["load"]
            .as_f64()
            .map_or_else(|| "-".into(), |n| format!("{n:.2}"));
        let memory = &row["memory"];
        let bytes = |name: &str| memory[name].as_u64().map_or("-".into(), size);
        let wait = (memory["oldest_wait"]["seconds"].as_u64())
            .map_or("-".into(), |s| ms(s.saturating_mul(1000)));
        let mut notes = Vec::new();
        if let Some(alarm) = memory["alarm"].as_str() {
            let fix = memory["fix"].as_str().unwrap_or("-");
            notes.push(format!("ALARM: {alarm}; {fix}"));
        }
        if memory["unavailable"] == true {
            notes.push("step memory not read, shown as it was".into());
        }
        if let Some(reason) = row["reason"].as_str() {
            notes.push(reason.to_owned());
        }
        let refused = &row["refused"];
        if !refused.is_null() {
            notes.push(format!(
                "refused rules revision {}: {}",
                cell(&refused["rules_revision"]),
                cell(&refused["error"])
            ));
        }
        let short: Vec<_> = row["running_short"]
            .as_array()
            .into_iter()
            .flatten()
            .map(cell)
            .collect();
        // Used and set. A tester from before these slots shows neither.
        let reserved = match &fig["short_slots"] {
            Value::Null => "-".to_owned(),
            slots => format!("{}/{slots}", short.len()),
        };
        let unknown: Vec<_> = row["unknown"]
            .as_array()
            .into_iter()
            .flatten()
            .map(cell)
            .collect();
        if !unknown.is_empty() {
            notes.push(format!("unknown in the rules: {}", unknown.join(", ")));
        }
        if notes.is_empty() {
            notes.push(if good.is_null() { "none" } else { "ok" }.to_owned());
        }
        if !short.is_empty() {
            notes.push(format!("in extra short slots: {}", short.join(", ")));
        }
        lines.push(vec![
            cell(&row["host"]),
            cell(&fig["slots"]),
            cell(&row["used"]),
            cell(&row["waiting"]),
            reserved,
            cell(&fig["short_minutes"]),
            cell(&fig["step_jobs"]),
            load,
            pool,
            bytes("reserved_bytes"),
            bytes("in_use_bytes"),
            bytes("growth_bytes"),
            wait,
            cell(&fig["after_failure"]),
            cell(&fig["after_failure_minutes"]),
            notes.join("; "),
        ]);
    }
    table(&head, &lines)
}

#[test]
fn a_base_is_shortened_by_characters() {
    let mut s: Summary = serde_json::from_value(serde_json::json!({
        "v": 1, "id": "id", "repo": "repo", "host": "host", "platform": "linux",
        "executor": "local", "status": "pass", "started_at": "now", "log_dir": "", "steps": []
    }))
    .unwrap();
    for (base, shown) in [
        ("dd89230b3cad6c215c3fa63ace259db25906413a", "dd89230b3cad"),
        ("main", "main"),
        ("eleven-byteé-branch", "eleven-byteé"),
        ("привет-мир-2026", "привет-мир-2"),
    ] {
        s.base = Some(base.into());
        assert!(
            render(&s).contains(&format!(" onto {shown} on host")),
            "{base}"
        );
    }
}

#[cfg(test)]
mod status_text {
    use super::*;
    use serde_json::json;

    const ID: &str = "20261218-181500-6e7f80";
    const HEAD: &str =
        "test run 20261218-181500-6e7f80 demo/builder at 081758b90417 on test-a (linux-x86_64): ";
    const ABOUT: &str = "  ready, build 20261127-083000-3fa9c1\n";
    const LOG: &str = "log: on test-a (hgl-ai test log 20261218-181500-6e7f80 \
        --step STEP|REPORT --bytes START-END)\n";

    fn text(edit: Value, way: Option<&str>) -> String {
        let mut row = json!({
            "v": 1, "id": ID, "repo": "demo", "unit": "builder", "host": "test-a",
            "head": "081758b904176822cd468d609fe391b124fd07d3",
            "platform": "linux", "arch": "x86_64", "executor": "local",
            "kind": "release", "purpose": "ready", "build": "20261127-083000-3fa9c1",
            "started_at": "20261218T181500Z", "log_dir": "", "steps": [],
        });
        for (k, v) in edit.as_object().unwrap() {
            row[k] = v.clone();
        }
        let s = serde_json::from_value(row.clone()).unwrap();
        status(&row, &s, way)
    }

    #[test]
    fn a_pass_shows_its_steps_and_times() {
        let t = text(
            json!({"status": "pass", "wall_ms": 106_000,
                "steps": [{"name": "unit", "status": "pass", "wall_ms": 8000}],
                "tests": {"passed": 496, "failed": 0, "skipped": 0}}),
            None,
        );
        let steps = "  steps: 1 passed, 0 failed, 0 skipped\n  unit pass        8.0s\n";
        let tests = "tests: 496 passed, 0 failed, 0 skipped\n";
        assert_eq!(t, format!("{HEAD}PASS in 106s\n{ABOUT}{steps}{tests}{LOG}"));
    }

    #[test]
    fn a_fail_shows_the_failing_test_and_the_way_out() {
        let t = text(
            json!({"status": "fail", "wall_ms": 9000,
                "steps": [{"name": "unit", "status": "fail", "wall_ms": 9000, "exit": 101}],
                "tests": {"passed": 1, "failed": 1, "skipped": 0, "failures": [{"step": "unit",
                    "name": "again", "message": "answered twice", "start": 5, "end": 60}]}}),
            Some("COMMAND"),
        );
        assert!(t.starts_with(&format!("{HEAD}FAIL in 9.0s\n")), "{t}");
        assert!(t.contains(" exit 101\n"), "{t}");
        let failed = "  FAILED again: answered twice  [unit.log 5-60]\n";
        assert!(t.contains(failed), "{t}");
        assert!(t.ends_with(&format!("{LOG}way out: COMMAND\n")), "{t}");
    }

    #[test]
    fn a_queued_run_shows_its_place_and_no_time_or_log() {
        let t = text(
            json!({"status": "queued", "queue_position": 2}),
            Some("COMMAND"),
        );
        let place = "  position 2 in the queue of test-a\n";
        let way = "way out: COMMAND\n";
        assert_eq!(t, format!("{HEAD}QUEUED\n{ABOUT}{place}{way}"));
    }

    #[test]
    fn fetching_shows_both_counts_only_during_the_run() {
        let mut row = json!({"status":"running","steps":[],"fetching":{
            "file":2,"files":3,"bytes":65536,"size":90000}});
        assert!(text(row.clone(), None).contains("fetching artifact 2 of 3, 65536 of 90000 bytes"));
        row["status"] = "not-run".into();
        assert!(!text(row, None).contains("fetching"));
    }

    #[test]
    fn a_running_run_counts_the_step_that_runs() {
        let t = text(
            json!({"status": "running", "wall_ms": 61_000, "steps": [
                {"name": "unit", "status": "pass", "wall_ms": 8000},
                {"name": "contract", "status": "running", "jobs": 8}], "waiting_jobs": {"suite": 12}, "held_jobs": {"peer/compile": 8},
                "admission":{"step":"suite","reason":"mem-available","request_bytes":8589934592u64,
                    "pool_bytes":17179869184u64,"pool_free_bytes":2147483648u64,"available_bytes":1073741824}}),
            None,
        );
        assert!(t.starts_with(&format!("{HEAD}RUNNING in 61s\n")), "{t}");
        assert!(!t.contains("peer/compile"), "{t}");
        assert!(
            t.contains(&format!(
                "step suite waits for available host memory (needs {}, pool {}, {} left in pool, {} available on host)",
                size(8 << 30),
                size(16 << 30),
                size(2 << 30),
                size(1 << 30)
            )),
            "{t}"
        );
        assert!(t.contains("jobs 8"), "{t}");
        let steps = "  steps: 1 passed, 0 failed, 0 skipped, 1 running\n";
        assert!(t.contains(steps), "{t}");
    }

    #[test]
    fn a_run_that_did_not_run_says_why() {
        let t = text(
            json!({"status": "not-run", "reason": "no room on the disk", "steps": [
                {"name": "unit", "status": "not-run", "reason": "no cargo"}]}),
            Some("COMMAND"),
        );
        let why = "  no room on the disk\n  steps: 0 passed, 0 failed, 0 skipped, 1 not-run\n";
        let start = format!("{HEAD}NOT-RUN\n{ABOUT}{why}");
        assert!(t.starts_with(&start), "{t}");
        assert!(t.contains(": no cargo\n"), "{t}");
        assert!(t.ends_with("way out: COMMAND\n"), "{t}");
    }

    #[test]
    fn a_replaced_run_and_a_rehearsal_say_so() {
        let by = "20261218-190000-1f2e3d";
        let t = text(json!({"status": "pass", "replaced": {"by": by}}), None);
        assert!(t.contains(&format!("\n  replaced by test run {by}\n")));
        let t = text(
            json!({"status": "queued", "kind": "rehearsal",
                "unit": null, "purpose": null, "build": null, "head": null}),
            None,
        );
        let first = format!("test run {ID} demo on test-a (linux-x86_64): QUEUED\n");
        assert_eq!(t, format!("{first}  rehearsal\n"));
    }

    #[test]
    fn a_long_text_is_cut_and_keeps_the_way_out() {
        let steps: Vec<_> = (0..200)
            .map(|n| json!({"name": format!("step-{n}"), "status": "pass"}))
            .collect();
        let t = text(json!({"status": "fail", "steps": steps}), Some("COMMAND"));
        let end = "\n... cut; `--json` gives the whole run\nway out: COMMAND\n";
        assert!(t.ends_with(end), "{t}");
        assert!(t.len() <= TEXT_LIMIT + "way out: COMMAND\n".len());
    }
}
