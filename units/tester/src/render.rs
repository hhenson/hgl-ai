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
    for width in [220, 160, 110, 80] {
        let t = render_at(s, width, SHOWN);
        if t.len() <= TEXT_LIMIT {
            return t;
        }
    }
    for n in (0..SHOWN).rev() {
        let t = render_at(s, 80, n);
        if t.len() <= TEXT_LIMIT {
            return t;
        }
    }
    let mut t = render_at(s, 60, 0);
    if t.len() > TEXT_LIMIT {
        let mut end = TEXT_LIMIT - 40;
        while !t.is_char_boundary(end) {
            end -= 1;
        }
        t.truncate(end);
        t.push_str("\n... cut; read summary.json\n");
    }
    t
}

/// A commit's first characters. A base can also be a branch with any name.
fn short(s: &str) -> &str {
    s.char_indices().nth(12).map_or(s, |(end, _)| &s[..end])
}

fn render_at(s: &Summary, width: usize, shown: usize) -> String {
    let mut o = String::new();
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
    let via = s
        .proxy
        .as_deref()
        .map(|p| format!(", via {p}"))
        .unwrap_or_default();
    let _ = writeln!(
        o,
        "build {} {}{head}{dirty}{base} on {} ({}{via}): {} in {}",
        s.id,
        s.repo,
        s.host,
        s.platform,
        s.status.as_str().to_uppercase(),
        ms(s.wall_ms)
    );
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
    if let Some(r) = &s.reason {
        let _ = writeln!(o, "  {}", cut(r, width));
    }
    if !s.steps.is_empty() {
        let (passed, failed, skipped) = step_counts(s);
        let _ = writeln!(
            o,
            "  steps: {passed} passed, {failed} failed, {skipped} skipped"
        );
    }
    let wname = s
        .steps
        .iter()
        .map(|x| x.name.len())
        .max()
        .unwrap_or(4)
        .max(4);
    for st in &s.steps {
        let mut line = format!(
            "  {:<wname$} {:<8} {:>7}",
            st.name,
            st.status.as_str(),
            if st.wall_ms > 0 || st.status == StepStatus::Pass || st.status == StepStatus::Fail {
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
        }
        if let Some(skip) = st.trigger_skip {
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
    o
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

/// The columns of `test resources` that are figures, by their settings' names.
const FIGURES: [(&str, &str); 8] = [
    ("POOL GIB", "step_pool_gib"),
    ("RESERVE GIB", "step_reserve_gib"),
    ("BACKFILL S", "step_backfill_seconds"),
    ("MIN JOBS", "step_min_jobs"),
    ("PEAK RUNS", "step_peak_runs"),
    ("MARGIN %", "step_peak_margin_percent"),
    ("MARGIN MIB", "step_peak_margin_mib"),
    ("UNMEASURED GIB", "step_unmeasured_gib"),
];

/// The text of `test resources`, from the rows that the testers wrote.
pub fn resources(rows: &[Value]) -> String {
    if rows.is_empty() {
        return "no tester has shown its figures".into();
    }
    let mut head = vec!["HOST", "FOR STEPS"];
    head.extend(FIGURES.map(|(title, _)| title));
    head.push("SINCE");
    let mut lines = Vec::new();
    let mut notes = String::new();
    for row in rows {
        let (host, good) = (cell(&row["host"]), &row["in_force"]);
        let pool = good["pool_bytes"].as_u64().map_or("-".into(), size);
        let mut line = vec![host.clone(), pool];
        line.extend(FIGURES.map(|(_, name)| cell(&good["figures"][name])));
        line.push(cell(&good["since"]));
        lines.push(line);
        let refused = &row["refused"];
        if !refused.is_null() {
            let (revision, error) = (cell(&refused["rules_revision"]), cell(&refused["error"]));
            let _ = write!(
                notes,
                "\n{host}: refused rules revision {revision}: {error}"
            );
        }
        let unknown = row["unknown"].as_array().into_iter().flatten();
        let unknown: Vec<_> = unknown.map(cell).collect();
        if !unknown.is_empty() {
            let _ = write!(
                notes,
                "\n{host}: unknown in the rules: {}",
                unknown.join(", ")
            );
        }
    }
    table(&head, &lines) + &notes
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
