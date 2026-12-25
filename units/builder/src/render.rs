//! Bounded human-readable build summaries, shared by the CLI and bridge receipts.

use std::fmt::Write as _;

use serde_json::Value;

use crate::build::{AdmissionWait, BuildStatus, SlotUse, StepStatus, Summary};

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

/// What a step waits for at the step pool, on one line.
pub(crate) fn waiting(w: &AdmissionWait) -> String {
    let ahead = w
        .ahead_bytes
        .map(|b| format!(" behind an earlier {} request", size(b)))
        .unwrap_or_default();
    // Say so where a figure was not measured, rather than print a zero.
    let pool = match (w.charged_bytes, w.resident_bytes) {
        (None, _) => format!("pool of {}, no fresh check", size(w.pool_bytes)),
        (Some(c), resident) => {
            let resident =
                resident.map_or("RSS not read".into(), |r| format!("{} resident", size(r)));
            let unread = match w.unread_steps {
                0 => String::new(),
                1 => ", 1 step unread".into(),
                n => format!(", {n} steps unread"),
            };
            format!(
                "pool charged {} of {} ({resident}{unread})",
                size(c),
                size(w.pool_bytes)
            )
        }
    };
    let available = w
        .available_bytes
        .map_or("MemAvailable not read".into(), |b| {
            format!("MemAvailable allows {}", size(b))
        });
    let cores = w.idle_cores.map_or("idle cores not measured".into(), |n| {
        format!("{n} idle cores")
    });
    format!(
        "waiting: step {} asks {}, held by {}{ahead}; {pool}; {available}; {cores}",
        cut(&w.step, 60),
        size(w.request_bytes),
        w.reason.as_str(),
    )
}

fn render_at(s: &Summary, width: usize, shown: usize) -> String {
    let mut o = String::new();
    let head = s
        .head
        .as_deref()
        .map(|h| format!(" at {}", &h[..h.len().min(12)]))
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
        .map(|b| format!(" onto {}", &b[..b.len().min(12)]))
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
            "  reused: {how} {} on {}; nothing ran again (logs: `hgl-ai build log {} STEP`)",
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
    if let Some(w) = s
        .admission
        .as_ref()
        .filter(|_| s.status == BuildStatus::Running)
    {
        let _ = writeln!(o, "  {}", waiting(w));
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
        "log: {location}on {} (hgl-ai build log {} STEP|REPORT --bytes START-END)",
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
fn table<const N: usize>(head: [&str; N], rows: &[[String; N]]) -> String {
    let head = head.map(str::to_owned);
    let lines = || std::iter::once(&head).chain(rows);
    let wide = |i: usize| lines().map(|l| l[i].chars().count()).max().unwrap_or(0);
    let widths: [usize; N] = std::array::from_fn(wide);
    let line = |cells: &[String; N]| {
        let mut o = String::new();
        for (cell, width) in cells.iter().zip(widths) {
            let _ = write!(o, "{cell:<width$}  ");
        }
        o.trim_end().to_owned()
    };
    lines().map(line).collect::<Vec<_>>().join("\n")
}

/// The text of `build list`, from the filtered build rows.
pub fn list(rows: &[Value]) -> String {
    if rows.is_empty() {
        return "no matching builds".into();
    }
    let cell = |v: &Value| match v {
        Value::Null => "-".to_owned(),
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                "-".to_owned()
            } else {
                crate::redact::single_line(trimmed, 100)
            }
        }
        v => crate::redact::single_line(&v.to_string(), 100),
    };
    let head = [
        "ID",
        "STATUS",
        "REPO",
        "UNIT",
        "PLATFORM",
        "HOST",
        "PURPOSE",
        "STARTED",
    ];
    let lines: Vec<[String; 8]> = rows
        .iter()
        .map(|r| {
            [
                cell(&r["id"]),
                cell(&r["status"]),
                cell(&r["repo"]),
                cell(&r["unit"]),
                cell(&r["platform"]),
                cell(&r["host"]),
                cell(&r["purpose"]),
                cell(&r["started_at"]),
            ]
        })
        .collect();
    table(head, &lines)
}

#[cfg(test)]
mod tests {
    use crate::build::{BuildStatus, Summary};

    #[test]
    fn a_running_build_names_what_holds_its_next_step() {
        const G: u64 = 1 << 30;
        let mut s: Summary = serde_json::from_value(serde_json::json!({
            "v": 1, "id": "20261221-124032-5d415f", "repo": "demo", "host": "lab1",
            "platform": "linux", "executor": "local", "status": "running",
            "started_at": "20261221T124201Z", "log_dir": "", "steps": [],
            "admission": {
                "step": "fmt", "reason": "backfill", "request_bytes": G / 8,
                "ahead_bytes": 24 * G, "pool_bytes": 159 * G, "charged_bytes": 150 * G,
                "resident_bytes": 48 * G, "available_bytes": 62 * G, "idle_cores": 77
            }
        }))
        .unwrap();
        let line = "  waiting: step fmt asks 128M, held by backfill block behind an earlier 24G \
                    request; pool charged 150G of 159G (48G resident); MemAvailable allows 62G; \
                    77 idle cores\n";
        assert!(super::render(&s).contains(line), "{}", super::render(&s));
        // A macOS pool: no MemAvailable, a fixed CPU share, no cgroup RSS.
        let w = s.admission.as_mut().unwrap();
        (w.reason, w.ahead_bytes) = (crate::build::AdmissionBlock::MemoryPool, None);
        (w.resident_bytes, w.unread_steps) = (None, 2);
        (w.available_bytes, w.idle_cores) = (None, None);
        let line = "  waiting: step fmt asks 128M, held by memory pool; pool charged 150G of 159G \
                    (RSS not read, 2 steps unread); MemAvailable not read; idle cores not \
                    measured\n";
        assert!(super::render(&s).contains(line), "{}", super::render(&s));
        // A failed gate or sample: no figures from an earlier or empty check.
        let w = s.admission.as_mut().unwrap();
        (w.reason, w.charged_bytes, w.unread_steps) =
            (crate::build::AdmissionBlock::Paused, None, 0);
        let line = "  waiting: step fmt asks 128M, held by admission paused; pool of 159G, no \
                    fresh check; MemAvailable not read; idle cores not measured\n";
        assert!(super::render(&s).contains(line), "{}", super::render(&s));
        let json = serde_json::to_value(&s).unwrap();
        assert_eq!(
            json["admission"],
            serde_json::json!({"step": "fmt", "reason": "paused",
                "request_bytes": G / 8, "pool_bytes": 159 * G})
        );
        s.status = BuildStatus::Pass;
        assert!(!super::render(&s).contains("waiting:"));
    }

    #[test]
    fn list_formats_an_aligned_table_and_handles_empty_or_missing_fields() {
        assert_eq!(super::list(&[]), "no matching builds");
        let rows = [
            serde_json::json!({
                "id": "20261221-124032-5d415f",
                "status": "pass",
                "repo": "hgl-ai",
                "unit": "builder",
                "platform": "linux",
                "host": "host-a",
                "purpose": "gate",
                "started_at": "20261221T124201Z"
            }),
            serde_json::json!({
                "id": "20261221-124100-abcdef",
                "status": "queued",
                "repo": "demo",
                "unit": "",
                "platform": "macos",
                "host": "host-b\nnext",
                "purpose": "artifact"
            }),
        ];
        let out = super::list(&rows);
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 3, "{out}");
        for col in [
            "ID",
            "STATUS",
            "REPO",
            "UNIT",
            "PLATFORM",
            "HOST",
            "PURPOSE",
            "STARTED",
        ] {
            assert!(lines[0].contains(col), "{out}");
        }
        let purpose_col = lines[0].find("PURPOSE").unwrap();
        let started_col = lines[0].find("STARTED").unwrap();
        assert_eq!(lines[1].find("gate"), Some(purpose_col), "{out}");
        assert_eq!(lines[2].find("artifact"), Some(purpose_col), "{out}");
        assert_eq!(lines[1].find("20261221T124201Z"), Some(started_col), "{out}");
        assert_eq!(&lines[2][started_col..], "-", "{out}");
        assert!(lines[2].contains(r"host-b\nnext"), "{out}");
        assert!(lines[2].contains(" - "), "{out}");
    }
}
