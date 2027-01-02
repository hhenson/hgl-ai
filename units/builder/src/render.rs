//! Bounded human-readable build summaries, shared by the CLI and bridge receipts.

use std::collections::BTreeSet;
use std::fmt::Write as _;

use serde_json::Value;

use crate::build::{
    AdmissionWait, BuildStatus, LeftFor, SlotUse, StepSelection, StepStatus, Summary, TriggerSkip,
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

/// One line of at most `width` bytes: newlines become ` | `.
pub(crate) fn cut(s: &str, width: usize) -> String {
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
    format!(
        "waiting: step {} asks {}{}, held by {}{ahead}; {pool}; {available}",
        cut(&w.step, 60),
        size(w.request_bytes),
        w.jobs.map(|n| format!(" and {n} jobs")).unwrap_or_default(),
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
    if let Some(reason) = &s.slot_reason {
        let _ = writeln!(o, "  build slot: {}", clean(reason, 400));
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
    let settings_fault = s
        .reason
        .as_deref()
        .is_some_and(|r| r.starts_with(crate::service::SETTINGS_FAULT));
    if let Some(n) = s
        .queue_position
        .filter(|_| s.status == BuildStatus::Queued && !settings_fault)
    {
        let _ = writeln!(o, "  position {n} in the queue of {}", s.host);
    }
    if let Some(w) = s
        .admission
        .as_ref()
        .filter(|_| s.status == BuildStatus::Running)
    {
        let _ = writeln!(o, "  {}", waiting(w));
        for (name, jobs) in &w.held_jobs {
            let _ = writeln!(o, "  {} holds {jobs} jobs", cut(name, 100));
        }
        for (name, jobs) in &w.other_jobs {
            let _ = writeln!(o, "  waiting: step {} asks for {jobs} jobs", cut(name, 60));
        }
    }
    if let Some(r) = &s.reason {
        let _ = writeln!(o, "  {}", cut(r, width));
    }
    // Before the steps: a long list of them is cut at its end.
    if let Some(why) = &s.cxx_cache_unsaved {
        let _ = writeln!(o, "  C++ cache not saved: {}", cut(why, width));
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
        if st.left_for == Some(LeftFor::Train) {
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

const SPEED_COLUMNS: [(&str, bool); 11] = [
    ("GROUP", false),
    ("COUNT", true),
    ("BUILD P50", true),
    ("BUILD P90", true),
    ("BUILD MAX", true),
    ("TOTAL P50/P90", true),
    ("WAITED P50/P90", true),
    ("COMPILED P50/P90", true),
    ("RAN P50/P90", true),
    ("UNKNOWN P50/P90", true),
    ("HOSTS", false),
];

const RESOURCE_COLUMNS: [(&str, bool); 9] = [
    ("HOST", false),
    ("SLOTS", true),
    ("USED", true),
    ("WAITING", true),
    ("CPUS/STEP", true),
    ("LOAD 1M", true),
    ("POOL", true),
    ("REV", false),
    ("STATUS", false),
];

const WAITS_COLUMNS: [(&str, bool); 2] = [("WAIT", false), ("VALUE", false)];

/// One group's summary row for the human-readable `build speed` table.
#[derive(Debug, Clone, PartialEq)]
pub struct SpeedRow {
    pub group: String,
    pub count: usize,
    pub median_ms: Option<f64>,
    pub p90_ms: Option<u64>,
    pub max_ms: Option<u64>,
    /// The time from the ask to the end, and what of it the builds waited, compiled, ran, and
    /// ran without telling which of the two: the median, the 90th percentile, and how many of
    /// the builds tell it. The times above are of the build alone.
    pub parts: [Option<(f64, u64, usize)>; 5],
    pub hosts: BTreeSet<String>,
}

/// Concise human-readable table for `hgl-ai build speed`.
pub fn speed(rows: &[SpeedRow]) -> String {
    if rows.is_empty() {
        return "no matching passed builds\n".into();
    }
    let cells: Vec<[String; 11]> = rows
        .iter()
        .map(|row| {
            let p50 = row
                .median_ms
                .filter(|v| v.is_finite() && *v >= 0.0)
                .map_or_else(|| "-".into(), |v| ms(v.round() as u64));
            let p90 = row.p90_ms.map_or_else(|| "-".into(), ms);
            let max = row.max_ms.map_or_else(|| "-".into(), ms);
            let hosts = if row.hosts.is_empty() {
                "-".into()
            } else {
                let list: Vec<_> = row.hosts.iter().map(String::as_str).collect();
                list.join(", ")
            };
            let group = row.group.clone();
            let count = row.count.to_string();
            let [total, waited, compiled, ran, unknown] = row.parts.map(|part| {
                part.map_or_else(
                    || "-".into(),
                    |(p50, p90, of)| {
                        let times = format!("{}/{}", ms(p50.round() as u64), ms(p90));
                        match of == row.count {
                            true => times,
                            false => format!("{times} of {of}"),
                        }
                    },
                )
            });
            [
                group, count, p50, p90, max, total, waited, compiled, ran, unknown, hosts,
            ]
        })
        .collect();
    format_table(&SPEED_COLUMNS, &cells)
}

const CHANGE_COLUMNS: [(&str, bool); 11] = [
    ("ID", false),
    ("WHAT", false),
    ("PLATFORM", false),
    ("HOST", false),
    ("STATUS", false),
    ("TREE", false),
    ("TOTAL", true),
    ("WAITED", true),
    ("COMPILED", true),
    ("RAN", true),
    ("UNKNOWN", true),
];

const CHANGE_STEP_COLUMNS: [(&str, bool); 7] = [
    ("OF", false),
    ("STEP", false),
    ("STATUS", false),
    ("WALL", true),
    ("CPU", true),
    ("WAITED", true),
    ("DID", false),
];

/// The text of `hgl-ai build change`: a line for each build and, below it, each run of its
/// tests, and then a line for each of their steps.
pub fn change(report: &Value) -> String {
    let list = |v: &Value| v.as_array().cloned().unwrap_or_default();
    let word = |v: &Value| v.as_str().map_or_else(|| "-".into(), |s| clean(s, 80));
    let time = |v: &Value| v.as_u64().map_or_else(|| "-".into(), ms);
    let builds = list(&report["builds"]);
    let change = format!("{}#{}", word(&report["repo"]), report["change"]);
    if builds.is_empty() {
        return format!("no builds of {change}\n");
    }
    let (mut rows, mut steps, mut runs) = (Vec::new(), Vec::new(), 0);
    for build in &builds {
        let of = list(&build["runs"]);
        runs += of.len();
        for (row, kind) in std::iter::once((build, "build")).chain(of.iter().map(|r| (r, "test"))) {
            let platform = match row["arch"].as_str() {
                Some(_) => format!("{}-{}", word(&row["platform"]), word(&row["arch"])),
                None => word(&row["platform"]),
            };
            let status = match row["reused"].as_str() {
                Some(_) => format!("{} of {}", word(&row["status"]), word(&row["reused"])),
                None => word(&row["status"]),
            };
            rows.push([
                word(&row["id"]),
                format!("{kind} {} {}", word(&row["purpose"]), word(&row["unit"])),
                platform,
                word(&row["host"]),
                status,
                word(&row["tree"]),
                time(&row["total_ms"]),
                time(&row["waited_ms"]),
                time(&row["compiled_ms"]),
                time(&row["ran_ms"]),
                time(&row["unknown_ms"]),
            ]);
            steps.extend(list(&row["steps"]).iter().map(|step| {
                [
                    word(&row["id"]),
                    word(&step["name"]),
                    word(&step["status"]),
                    time(&step["wall_ms"]),
                    time(&step["cpu_ms"]),
                    time(&step["waited_ms"]),
                    match step["carried_from"].as_str() {
                        Some(_) => format!("carried from {}", word(&step["carried_from"])),
                        None => word(&step["did"]),
                    },
                ]
            }));
        }
    }
    let sum = &report["sum"];
    let parts = ["waited", "compiled", "ran", "unknown"].map(|part| {
        let (time, of) = (time(&sum[part]["ms"]), &sum[part]["count"]);
        match *of == sum["count"] {
            true => format!("{part} {time}"),
            false => format!("{part} {time} ({of} of {} tell it)", sum["count"]),
        }
    });
    let mut out = format!(
        "{change}: builds {}, test runs {runs}; in sum {}\n\n",
        builds.len(),
        parts.join(", "),
    );
    out += &format_table(&CHANGE_COLUMNS, &rows);
    if !steps.is_empty() {
        out.push('\n');
        out += &format_table(&CHANGE_STEP_COLUMNS, &steps);
    }
    out
}

/// Concise human-readable table for `hgl-ai builder resources [HOST]`.
pub fn resources(rows: &[Value]) -> String {
    if rows.is_empty() {
        return "no builder resources\n".into();
    }
    let cells: Vec<[String; 9]> = rows
        .iter()
        .map(|row| {
            let host = row["host"].as_str().unwrap_or("-").to_owned();
            let in_force = row["in_force"].as_object();
            let figures = in_force
                .and_then(|m| m.get("figures"))
                .and_then(Value::as_object);
            let fig = |key: &str| figures.and_then(|f| f.get(key));
            let pool = in_force
                .and_then(|m| m.get("pool_bytes"))
                .and_then(Value::as_u64)
                .map_or_else(|| "-".into(), size);
            let number = |v: Option<&Value>| {
                v.and_then(Value::as_u64)
                    .map_or_else(|| "-".into(), |n| n.to_string())
            };
            let slots = number(fig("slots"));
            let used = number(row.get("used"));
            let waiting = number(row.get("waiting"));
            let jobs = number(fig("step_jobs"));
            let load = row["load"]
                .as_f64()
                .map_or_else(|| "-".into(), |n| format!("{n:.2}"));
            let rev = in_force
                .and_then(|m| m.get("rules_revision"))
                .and_then(Value::as_u64)
                .map_or_else(|| "-".into(), |r| format!("r{r}"));
            let status = resource_status(row, in_force.is_some());
            [host, slots, used, waiting, jobs, load, pool, rev, status]
        })
        .collect();
    format_table(&RESOURCE_COLUMNS, &cells)
}

const LEFT_COLUMNS: [(&str, bool); 5] = [
    ("HOST", false),
    ("PLACES", true),
    ("SIZE", true),
    ("OLDEST", false),
    ("REASON", false),
];

const PLACE_COLUMNS: [(&str, bool); 5] = [
    ("PLACE", false),
    ("SIZE", true),
    ("SINCE", false),
    ("IN USE", false),
    ("REASON", false),
];

/// The size of all left places of a host, and how many of them have none yet.
pub(crate) fn left_size(host: &Value) -> String {
    let known = size(host["size_bytes"].as_u64().unwrap_or(0));
    match host["unmeasured"].as_u64().unwrap_or(0) {
        0 => known,
        n => format!("{known} and {n} not measured"),
    }
}

/// `build status` alone: the places that each builder has left, one line a host.
pub fn left_hosts(rows: &[Value]) -> String {
    if rows.is_empty() {
        return "no builder has told of left places\n".into();
    }
    let cells: Vec<_> = rows
        .iter()
        .map(|row| {
            let reasons = row["reasons"].as_object().into_iter().flatten();
            let reasons: Vec<_> = reasons
                .map(|(why, n)| format!("{n}: {}", clean(why, 120)))
                .collect();
            [
                clean(row["host"].as_str().unwrap_or("-"), 80),
                row["count"].as_u64().unwrap_or(0).to_string(),
                left_size(row),
                row["oldest"].as_str().unwrap_or("-").to_owned(),
                match reasons.is_empty() {
                    true => "-".into(),
                    false => reasons.join("; "),
                },
            ]
        })
        .collect();
    let mut out = String::from("places of finished tasks that no end removes\n");
    out.push_str(&format_table(&LEFT_COLUMNS, &cells));
    out.push_str(&left_ways(rows));
    out
}

/// `build left`: each left place, the oldest of a host first.
pub fn left(rows: &[Value]) -> String {
    let places = rows.iter().flat_map(|row| row["places"].as_array());
    let cells: Vec<_> = places
        .flatten()
        .map(|place| {
            let text = |k: &str| place[k].as_str().unwrap_or("-").to_owned();
            [
                clean(&text("place"), 160),
                place["size_bytes"].as_u64().map_or("-".into(), size),
                text("since"),
                if place["in_use"] == true { "yes" } else { "no" }.into(),
                clean(&text("reason"), 160),
            ]
        })
        .collect();
    if cells.is_empty() {
        return "no left places\n".into();
    }
    format_table(&PLACE_COLUMNS, &cells) + &left_ways(rows)
}

fn left_ways(rows: &[Value]) -> String {
    let left = rows.iter().filter(|row| row["count"].as_u64() > Some(0));
    left.filter_map(|row| row["host"].as_str())
        .map(|host| {
            format!(
                "remove those of {host}: {}\n",
                crate::service::left::way_out(host)
            )
        })
        .collect()
}

fn resource_status(row: &Value, has_in_force: bool) -> String {
    let mut notes = Vec::new();
    if let Some(refused) = row["refused"].as_object() {
        let error = refused
            .get("error")
            .and_then(Value::as_str)
            .map_or_else(|| "invalid rules".into(), |s| cut(s, 80));
        match refused.get("rules_revision").and_then(Value::as_u64) {
            Some(rev) => notes.push(format!("refused (r{rev}): {error}")),
            None => notes.push(format!("refused: {error}")),
        }
    }
    if let Some(unknown) = row["unknown"].as_array() {
        let names: Vec<_> = unknown.iter().filter_map(Value::as_str).collect();
        if !names.is_empty() {
            notes.push(format!("unknown: {}", names.join(", ")));
        }
    }
    if !notes.is_empty() {
        return notes.join("; ");
    }
    if has_in_force {
        "ok".into()
    } else {
        "none".into()
    }
}

fn format_table<const N: usize>(columns: &[(&str, bool); N], rows: &[[String; N]]) -> String {
    let mut widths = columns.map(|(header, _)| header.len());
    for row in rows {
        for (w, cell) in widths.iter_mut().zip(row) {
            *w = (*w).max(cell.len());
        }
    }
    let mut out = String::new();
    let write_row = |out: &mut String, cols: [&str; N]| {
        for (i, &col) in cols.iter().enumerate() {
            if i > 0 {
                out.push_str("  ");
            }
            if i + 1 == N {
                out.push_str(col);
            } else if columns[i].1 {
                let _ = write!(out, "{col:>w$}", w = widths[i]);
            } else {
                let _ = write!(out, "{col:<w$}", w = widths[i]);
            }
        }
        out.push('\n');
    };
    write_row(&mut out, columns.map(|(header, _)| header));
    for row in rows {
        write_row(&mut out, row.each_ref().map(String::as_str));
    }
    out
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
        "ID", "STATUS", "REPO", "UNIT", "PLATFORM", "HOST", "PURPOSE", "STARTED", "QUEUE",
    ];
    let lines: Vec<[String; 9]> = rows
        .iter()
        .map(|r| {
            [
                cell(&r["id"]),
                cell(&r["status"]),
                cell(&r["repo"]),
                cell(&r["unit"]),
                cell(&r["platform"]),
                cell(&r["host"]),
                if r["purpose"] == "iterate" {
                    "TEST".into()
                } else {
                    cell(&r["purpose"])
                },
                cell(&r["started_at"]),
                match (r["status"].as_str(), r["queue_position"].as_u64()) {
                    (Some("queued"), _)
                        if r["reason"]
                            .as_str()
                            .is_some_and(|s| s.starts_with(crate::service::SETTINGS_FAULT)) =>
                    {
                        clean(r["reason"].as_str().unwrap_or_default(), 240)
                    }
                    (Some("queued"), Some(n)) => format!(
                        "#{n} {}",
                        clean(r["reason"].as_str().unwrap_or_default(), 240)
                    ),
                    _ => String::new(),
                },
            ]
        })
        .collect();
    table(head, &lines)
}

fn clean(s: &str, max_bytes: usize) -> String {
    crate::redact::single_line(s.trim(), max_bytes)
}

fn opt_str<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn asked_body(row: &Value) -> Option<&Value> {
    row.get("asked")
        .and_then(|asked| asked.get("request").or_else(|| asked.get("event")))
        .and_then(|src| src.get("body"))
}

/// Compute elapsed time at the reader. A quiet build has no progress writes.
pub(crate) fn progress_age(row: &mut Value, now: hgl_ai_kit::clock::Time) {
    if row["status"] == "running"
        && let Some(last) = row["progress_at"]
            .as_str()
            .and_then(hgl_ai_kit::clock::parse_stamp)
    {
        let minutes = (now - last).num_minutes();
        if minutes >= 1 {
            row["progress"] = format!("no progress for {minutes} min").into();
        }
    }
}

/// Concise human-readable summary for `hgl-ai build status BUILD`.
pub fn status(row: &Value) -> String {
    let mut out = String::new();
    let id = opt_str(row, "id").map_or_else(|| "-".into(), |s| clean(s, 100));
    let raw_status = opt_str(row, "status");
    let state = raw_status.map_or_else(|| "UNKNOWN".into(), |s| clean(s, 40).to_ascii_uppercase());
    let mut qualifiers = Vec::new();
    if let Some(phase) = opt_str(row, "phase") {
        qualifiers.push(clean(phase, 40));
    }
    if let Some(progress) = opt_str(row, "progress") {
        qualifiers.push(clean(progress, 80));
    }
    if let Some(cause) = opt_str(row, "not_run_cause") {
        qualifiers.push(clean(cause, 60));
    } else if opt_str(row, "reason").is_some_and(|r| r.starts_with(crate::service::SETTINGS_FAULT))
    {
        qualifiers.push("settings fault".into());
    }
    if let Some(wall_ms) = row.get("wall_ms").and_then(Value::as_u64)
        && (wall_ms > 0 || matches!(raw_status, Some("pass" | "fail")))
    {
        qualifiers.push(ms(wall_ms));
    }
    if qualifiers.is_empty() {
        let _ = writeln!(out, "build {id}  {state}");
    } else {
        let _ = writeln!(out, "build {id}  {state} ({})", qualifiers.join(", "));
    }

    if let Some(repo) = opt_str(row, "repo") {
        let _ = writeln!(out, "repo:     {}", clean(repo, 120));
    }
    if let Some(unit) = opt_str(row, "unit") {
        let _ = writeln!(out, "unit:     {}", clean(unit, 80));
    }
    let issue = row
        .get("issue")
        .and_then(Value::as_u64)
        .or_else(|| asked_body(row)?.get("issue")?.as_u64());
    if let Some(purpose) = opt_str(row, "purpose") {
        let purpose = if purpose == "iterate" {
            "TEST"
        } else {
            purpose
        };
        let _ = write!(out, "purpose:  {}", clean(purpose, 60));
        if let Some(issue) = issue {
            let _ = write!(out, " (#{issue})");
        }
        if row.get("worktree").and_then(Value::as_bool) == Some(true) {
            out.push_str(" [worktree]");
        } else if row.get("dirty").and_then(Value::as_bool) == Some(true) {
            out.push_str(" [dirty]");
        }
        out.push('\n');
    } else if let Some(issue) = issue {
        let _ = writeln!(out, "issue:    #{issue}");
    }
    if let Some(platform) = opt_str(row, "platform") {
        let _ = write!(out, "platform: {}", clean(platform, 40));
        if let Some(arch) = opt_str(row, "arch") {
            let _ = write!(out, "-{}", clean(arch, 40));
        }
        out.push('\n');
    }
    if let Some(host) = opt_str(row, "host") {
        let _ = write!(out, "host:     {}", clean(host, 80));
        if let Some(proxy) = opt_str(row, "proxy") {
            let _ = write!(out, " (via {})", clean(proxy, 80));
        }
        out.push('\n');
    }

    status_commits(&mut out, row);
    status_meta(&mut out, row, raw_status);
    status_steps(&mut out, row, raw_status);
    status_errors(&mut out, row);
    status_tests(&mut out, row);
    status_warnings(&mut out, row);
    status_extras(&mut out, row);

    if let Some(way) = opt_str(row, "way_out") {
        let _ = writeln!(out, "way_out:  {}", clean(way, 320));
    }
    if let Some(way) = opt_str(row, "way_out_if_builder_gone") {
        let _ = writeln!(out, "way_out (if builder gone): {}", clean(way, 320));
    }
    out
}

fn status_commits(out: &mut String, row: &Value) {
    if let Some(head) = opt_str(row, "head") {
        let _ = writeln!(out, "commit:   {}", clean(head, 80));
    }
    if let Some(source_head) = opt_str(row, "source_head") {
        let _ = writeln!(out, "source:   {}", clean(source_head, 80));
    }
    let base_ref = opt_str(row, "base").or_else(|| opt_str(asked_body(row)?, "base"));
    let base_sha = opt_str(row, "base_sha");
    match (base_ref, base_sha) {
        (Some(r), Some(sha)) if r != sha => {
            let _ = writeln!(out, "base:     {} ({})", clean(r, 100), clean(sha, 80));
        }
        (_, Some(sha)) => {
            let _ = writeln!(out, "base:     {}", clean(sha, 80));
        }
        (Some(r), None) => {
            let _ = writeln!(out, "base:     {}", clean(r, 100));
        }
        (None, None) => {}
    }
    if let Some(compared) = opt_str(row, "compared")
        && Some(compared) != base_sha.or(base_ref)
    {
        let _ = writeln!(out, "compared: {}", clean(compared, 80));
    }
    if let Some(checkout_sha) = opt_str(row, "checkout_sha") {
        let _ = writeln!(out, "checkout: {}", clean(checkout_sha, 80));
    }
    if let Some(tree) = opt_str(row, "tree") {
        let _ = writeln!(out, "tree:     {}", clean(tree, 80));
    }
    let version = opt_str(row, "version");
    let stamp = opt_str(row, "stamp");
    if let Some(version) = version {
        let _ = write!(out, "version:  {}", clean(version, 80));
        if stamp == Some(version) {
            out.push_str(" (stamped)");
        }
        out.push('\n');
    }
    if let Some(stamp) = stamp
        && Some(stamp) != version
    {
        let _ = writeln!(out, "stamp:    {}", clean(stamp, 80));
    }
}

fn status_meta(out: &mut String, row: &Value, raw_status: Option<&str>) {
    let mut timing = Vec::new();
    if let Some(started) = opt_str(row, "started_at") {
        timing.push(format!("started {}", clean(started, 40)));
    }
    if let Some(ended) = opt_str(row, "ended_at") {
        timing.push(format!("ended {}", clean(ended, 40)));
    }
    if let Some(queued_ms) = row.get("queued_ms").and_then(Value::as_u64) {
        timing.push(format!("queued {}", ms(queued_ms)));
    }
    if let Some(usual_ms) = row.get("usual_ms").and_then(Value::as_u64) {
        timing.push(format!("usual {}", ms(usual_ms)));
    }
    if !timing.is_empty() {
        let _ = writeln!(out, "timing:   {}", timing.join(", "));
    }
    let settings_fault =
        opt_str(row, "reason").is_some_and(|r| r.starts_with(crate::service::SETTINGS_FAULT));
    if raw_status == Some("queued")
        && !settings_fault
        && let Some(pos) = row.get("queue_position").and_then(Value::as_u64)
    {
        let _ = writeln!(out, "queue:    position {pos}");
    }
    let mut details = Vec::new();
    if let Some(slot) = opt_str(row, "slot") {
        details.push(format!("slot {}", clean(slot, 40)));
    }
    if let Some(reason) = opt_str(row, "slot_reason") {
        details.push(clean(reason, 400));
    }
    if let Some(rev) = row.get("recipe_rev").and_then(Value::as_u64) {
        details.push(format!("recipe r{rev}"));
    }
    if let Some(without) = opt_str(row, "without") {
        details.push(format!("without {}", clean(without, 60)));
    }
    if let Some(for_id) = opt_str(row, "for") {
        details.push(format!("for {}", clean(for_id, 60)));
    }
    if let Some(from) = opt_str(row, "reoffered_from") {
        details.push(format!("re-offered from {}", clean(from, 60)));
    }
    if !details.is_empty() {
        let _ = writeln!(out, "details:  {}", details.join(", "));
    }
    if row["proof"] == "compiled" {
        out.push_str("proof:    compiled (no tests run)\n");
    }
    if let Some(stack) = row["compile_only"]["keep"]["stack"].as_str() {
        let until = opt_str(&row["compile_only"]["keep"], "until").unwrap_or("-");
        let size = row["pack_bytes"].as_u64().map_or_else(
            || {
                if matches!(row["status"].as_str(), Some("queued" | "running"))
                    && row["reservation_ended"].is_null()
                {
                    "pending".to_owned()
                } else {
                    "not reserved".to_owned()
                }
            },
            |n| format!("{n} bytes"),
        );
        let _ = writeln!(
            out,
            "pack:     stack generation {} until {} ({size})",
            clean(stack, 160),
            clean(until, 32)
        );
        if let Some(reason) = row["reservation_ended"]["reason"].as_str() {
            let _ = writeln!(out, "ended:    {}", clean(reason, 32));
        }
    }
    if let Some(run) = row["gate"]["run"].as_str() {
        let request = &row["gate"]["request"];
        let env = &request["env"];
        let _ = writeln!(
            out,
            "gate:     run {} asked by {} ({})",
            clean(run, 64),
            clean(env["sender"].as_str().unwrap_or("-"), 80),
            clean(env["id"].as_str().unwrap_or("-"), 160)
        );
        let _ = writeln!(out, "scope:    {} {}", env["about"], request["body"]);
    }
    if let Some(reused) = row.get("reused").and_then(Value::as_object) {
        let how = reused
            .get("how")
            .and_then(Value::as_str)
            .map_or("reused", |h| match h {
                "attached" => "attached to",
                "pass" => "recent pass of",
                other => other,
            });
        let from = reused
            .get("from")
            .and_then(Value::as_str)
            .map_or_else(|| "-".into(), |s| clean(s, 80));
        let host = reused
            .get("host")
            .and_then(Value::as_str)
            .map(|s| format!(" on {}", clean(s, 80)))
            .unwrap_or_default();
        let _ = writeln!(out, "reused:   {} {from}{host}", clean(how, 60));
    }
    if let Some(replaces) = opt_str(row, "replaces") {
        let _ = writeln!(out, "replaces: {}", clean(replaces, 80));
    }
    if let Some(replaced) = row.get("replaced").and_then(Value::as_object)
        && let Some(by) = replaced.get("by").and_then(Value::as_str)
    {
        let _ = write!(out, "replaced: by {}", clean(by, 80));
        if let Some(ov) = replaced.get("override").and_then(Value::as_str) {
            let _ = write!(out, " (override {})", clean(ov, 120));
        }
        out.push('\n');
    }
    if raw_status == Some("running")
        && let Some(adm) = row.get("admission")
        && !adm.is_null()
        && let Ok(wait) = serde_json::from_value::<AdmissionWait>(adm.clone())
    {
        let text = waiting(&wait);
        let rest = text.strip_prefix("waiting: ").unwrap_or(&text);
        let _ = writeln!(out, "waiting:  {}", clean(rest, 320));
        for (name, jobs) in &wait.held_jobs {
            let _ = writeln!(out, "holding:  {} holds {jobs} jobs", clean(name, 100));
        }
        for (name, jobs) in &wait.other_jobs {
            let _ = writeln!(
                out,
                "waiting:  step {} asks for {jobs} jobs",
                clean(name, 60)
            );
        }
    }
    if let Some(reason) = opt_str(row, "reason") {
        let _ = writeln!(out, "reason:   {}", clean(reason, 240));
    }
}

const PLAN_OMIT_REASONS: [&str; 4] = [
    "left out by the landed recipe",
    "left out by the override (without)",
    "iteration build has no comparison base",
    "build has no comparison base",
];

/// Whether a `skipped` step row was excluded before execution (and thus omitted from a
/// running build's `total_steps`), rather than selected and skipped after an earlier failure.
fn is_plan_omitted(st: &Value) -> bool {
    if st.get("status").and_then(Value::as_str) != Some("skipped") {
        return false;
    }
    let reason = st.get("reason").and_then(Value::as_str);
    st.get("trigger_skip").is_some_and(|v| !v.is_null())
        || st.get("selection").and_then(Value::as_str) == Some("unrelated")
        || reason.is_some_and(|r| PLAN_OMIT_REASONS.contains(&r))
}

fn status_steps(out: &mut String, row: &Value, raw_status: Option<&str>) {
    let steps = row
        .get("steps")
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice);
    let total_steps = row
        .get("total_steps")
        .and_then(Value::as_u64)
        .and_then(|n| usize::try_from(n).ok());
    if steps.is_empty() && !total_steps.is_some_and(|n| n > 0) {
        return;
    }
    let mut passed = 0usize;
    let mut failed = 0usize;
    let mut running = 0usize;
    let mut skipped = 0usize;
    let mut not_run = 0usize;
    let mut stopped = 0usize;
    let mut pending_rows = 0usize;
    for st in steps {
        match st.get("status").and_then(Value::as_str) {
            Some("pass") => passed += 1,
            Some("fail") => failed += 1,
            Some("running") => running += 1,
            Some("skipped") => skipped += 1,
            Some("not-run") => not_run += 1,
            Some("stopped") => stopped += 1,
            Some("pending" | "queued") => pending_rows += 1,
            _ => {}
        }
    }
    let is_active = matches!(raw_status, Some("running" | "queued" | "paused"));
    let pending_remaining = if is_active {
        let accounted = steps.iter().filter(|st| !is_plan_omitted(st)).count();
        total_steps.map_or(0, |total| total.saturating_sub(accounted))
    } else {
        0
    };
    let pending = pending_rows + pending_remaining;
    let mut counts = Vec::new();
    let other_any = failed + running + pending + skipped + not_run + stopped > 0;
    if passed > 0 || !other_any {
        counts.push(format!("{passed} passed"));
    }
    if failed > 0 {
        counts.push(format!("{failed} failed"));
    }
    if running > 0 {
        counts.push(format!("{running} running"));
    }
    if pending > 0 {
        counts.push(format!("{pending} pending"));
    }
    if skipped > 0 {
        counts.push(format!("{skipped} skipped"));
    }
    if not_run > 0 {
        counts.push(format!("{not_run} not-run"));
    }
    if stopped > 0 {
        counts.push(format!("{stopped} stopped"));
    }
    if let Some(total) = total_steps {
        let _ = writeln!(out, "steps:    {} (total {total})", counts.join(", "));
    } else {
        let _ = writeln!(out, "steps:    {}", counts.join(", "));
    }

    // Render every step in order without truncating active, pending, failed or later steps.
    let step_rows: Vec<(String, String, &Value)> = steps
        .iter()
        .map(|st| {
            let name = opt_str(st, "name").map_or_else(|| "-".into(), |s| clean(s, 80));
            let status = opt_str(st, "status").map_or_else(|| "-".into(), |s| clean(s, 40));
            (name, status, st)
        })
        .collect();
    let wname = step_rows
        .iter()
        .map(|(n, _, _)| n.chars().count())
        .max()
        .unwrap_or(4)
        .max(4);
    let wstatus = step_rows
        .iter()
        .map(|(_, s, _)| s.chars().count())
        .max()
        .unwrap_or(7)
        .max(7);
    for (name, status, st) in &step_rows {
        status_step_line(out, name, status, st, wname, wstatus);
    }
}

fn status_step_line(
    out: &mut String,
    name: &str,
    status: &str,
    st: &Value,
    wname: usize,
    wstatus: usize,
) {
    let wall_ms = st.get("wall_ms").and_then(Value::as_u64);
    let dur = match wall_ms {
        Some(w) if w > 0 || matches!(status, "pass" | "fail") => ms(w),
        _ => "-".into(),
    };
    let _ = write!(out, "  {name:<wname$}  {status:<wstatus$}  {dur:>7}");
    if let Some(exit) = st.get("exit").and_then(Value::as_i64).filter(|e| *e != 0) {
        let _ = write!(out, "  exit {exit}");
    }
    if let Some(limit) = opt_str(st, "limit") {
        let _ = write!(out, "  {} limit", clean(limit, 40));
    }
    if let Some(reserved) = st.get("reserved_bytes").and_then(Value::as_u64) {
        let _ = write!(out, "  reserved {}", size(reserved));
    }
    match (
        st.get("peak_bytes").and_then(Value::as_u64),
        st.get("cap_bytes").and_then(Value::as_u64),
    ) {
        (Some(p), Some(c)) => {
            let _ = write!(out, "  peak {}/{}", size(p), size(c));
        }
        (Some(p), None) => {
            let _ = write!(out, "  peak {}", size(p));
        }
        _ => {}
    }
    if let Some(jobs) = st.get("jobs").and_then(Value::as_u64) {
        let _ = write!(out, "  jobs {jobs}");
    }
    if let Some(cpu) = st.get("cpu_ms").and_then(Value::as_u64) {
        let _ = write!(out, "  cpu {}", ms(cpu));
    }
    if let Some(cache) = opt_str(st, "cache") {
        let _ = write!(out, "  Cargo cache {}", clean(cache, 40));
    }
    if let Some(first) = st.get("first_attempt").and_then(Value::as_object) {
        let label = if st.get("flaky").and_then(Value::as_bool) == Some(true) {
            "flaky"
        } else {
            "retried"
        };
        let _ = write!(out, "  {label} (first failed");
        if let Some(exit) = first.get("exit").and_then(Value::as_i64) {
            let _ = write!(out, " exit {exit}");
        }
        if let Some(w) = first.get("wall_ms").and_then(Value::as_u64) {
            let _ = write!(out, " in {}", ms(w));
        }
        out.push(')');
    }
    if st.get("left_for").and_then(Value::as_str) == Some("train") {
        out.push_str("  (left for the train)");
    } else if let Some(skip) = st.get("trigger_skip") {
        let why = serde_json::from_value::<TriggerSkip>(skip.clone())
            .map(|s| s.reason().to_owned())
            .ok()
            .or_else(|| skip.as_str().map(|s| clean(s, 60)));
        if let Some(why) = why {
            let _ = write!(out, "  ({why})");
        }
    } else if let Some(sel) = st.get("selection") {
        let why = serde_json::from_value::<StepSelection>(sel.clone())
            .map(|s| s.reason().to_owned())
            .ok()
            .or_else(|| sel.as_str().map(|s| clean(s, 60)));
        if let Some(why) = why {
            let _ = write!(out, "  ({why})");
        }
    }
    if let Some(reason) = opt_str(st, "reason") {
        let _ = write!(out, ": {}", clean(reason, 200));
    }
    out.push('\n');
}

fn status_errors(out: &mut String, row: &Value) {
    let errors = row
        .get("errors")
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice);
    let total = row
        .get("errors_total")
        .and_then(Value::as_u64)
        .unwrap_or(errors.len() as u64);
    if total == 0 && errors.is_empty() {
        return;
    }
    let n = errors.len().min(SHOWN);
    if n > 0 && (total as usize) > n {
        let _ = writeln!(out, "errors:   {total} (first {n})");
    } else {
        let _ = writeln!(out, "errors:   {total}");
    }
    for e in errors.iter().take(n) {
        let mut at = String::new();
        if let Some(file) = opt_str(e, "file") {
            at.push_str(&clean(file, 120));
            if let Some(line) = e.get("line").and_then(Value::as_u64) {
                let _ = write!(at, ":{line}");
                if let Some(col) = e.get("col").and_then(Value::as_u64) {
                    let _ = write!(at, ":{col}");
                }
            }
            at.push(' ');
        }
        if let Some(code) = opt_str(e, "code") {
            let _ = write!(at, "[{}] ", clean(code, 40));
        }
        let msg = opt_str(e, "message").map_or_else(|| "-".into(), |s| clean(s, 180));
        let times = e
            .get("count")
            .and_then(Value::as_u64)
            .filter(|c| *c > 1)
            .map(|c| format!(" (x{c})"))
            .unwrap_or_default();
        let loc = opt_str(e, "source")
            .or_else(|| opt_str(e, "step"))
            .map(|s| clean(s, 80));
        let range = match (
            e.get("start").and_then(Value::as_u64),
            e.get("end").and_then(Value::as_u64),
        ) {
            (Some(start), Some(end)) => Some(format!("{start}-{end}")),
            _ => None,
        };
        match (loc, range) {
            (Some(loc), Some(range)) => {
                let _ = writeln!(out, "  {at}{msg}{times}  [{loc} {range}]");
            }
            (Some(loc), None) => {
                let _ = writeln!(out, "  {at}{msg}{times}  [{loc}]");
            }
            _ => {
                let _ = writeln!(out, "  {at}{msg}{times}");
            }
        }
    }
}

fn status_tests(out: &mut String, row: &Value) {
    let Some(tests) = row.get("tests").and_then(Value::as_object) else {
        return;
    };
    let passed = tests.get("passed").and_then(Value::as_u64).unwrap_or(0);
    let failed = tests.get("failed").and_then(Value::as_u64).unwrap_or(0);
    let skipped = tests.get("skipped").and_then(Value::as_u64).unwrap_or(0);
    if passed + failed + skipped == 0 {
        return;
    }
    let _ = writeln!(
        out,
        "tests:    {passed} passed, {failed} failed, {skipped} skipped"
    );
    let failures = tests
        .get("failures")
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice);
    let n = failures.len().min(SHOWN);
    for f in failures.iter().take(n) {
        let name = opt_str(f, "name").map_or_else(|| "-".into(), |s| clean(s, 100));
        let msg = opt_str(f, "message").map_or_else(|| "-".into(), |s| clean(s, 160));
        let _ = writeln!(out, "  FAILED {name}: {msg}");
    }
    if (failed as usize) > n {
        let _ = writeln!(out, "  ... {} more failing", failed as usize - n);
    }
}

fn status_warnings(out: &mut String, row: &Value) {
    let total = row
        .get("warnings_total")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if total == 0 {
        return;
    }
    let mut kinds: Vec<(String, u64)> = row
        .get("warnings")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter_map(|(k, v)| v.as_u64().map(|n| (clean(k, 60), n)))
        .collect();
    kinds.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    if kinds.is_empty() {
        let _ = writeln!(out, "warnings: {total}");
        return;
    }
    let shown: Vec<String> = kinds
        .iter()
        .take(12)
        .map(|(k, n)| format!("{k} {n}"))
        .collect();
    let more = if kinds.len() > 12 { ", ..." } else { "" };
    let _ = writeln!(out, "warnings: {total} ({}{more})", shown.join(", "));
}

fn status_extras(out: &mut String, row: &Value) {
    for resource in row
        .get("resources")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let field = |key| clean(opt_str(resource, key).unwrap_or_default(), 64);
        let _ = writeln!(
            out,
            "resource {}/{} {} {}",
            field("name"),
            field("mode"),
            field("status"),
            field("key")
        );
    }
    if let Some(why) = opt_str(row, "cxx_cache_unsaved") {
        let _ = writeln!(out, "C++ cache not saved: {}", clean(why, 240));
    }
    if let Some(plan) = row.get("test_plan").and_then(Value::as_array)
        && !plan.is_empty()
    {
        let excluded = plan
            .iter()
            .filter(|row| {
                row.get("selection").is_some_and(|v| !v.is_null())
                    || row.get("trigger_skip").is_some_and(|v| !v.is_null())
            })
            .count();
        let selected = plan.len() - excluded;
        let _ = writeln!(out, "test_plan: {selected} selected, {excluded} excluded");
    }
    if let Some(packed) = row.get("packed").and_then(Value::as_array)
        && !packed.is_empty()
    {
        let _ = writeln!(out, "packed:   {} packages", packed.len());
    }
    if let Some(files) = row.get("files").and_then(Value::as_object)
        && !files.is_empty()
    {
        let _ = writeln!(out, "files:    {} (use --json for contents)", files.len());
    }
}

fn format_wait_duration(secs: u64) -> String {
    if secs == 0 {
        "0s".into()
    } else if secs.is_multiple_of(86_400) {
        format!("{}d", secs / 86_400)
    } else if secs.is_multiple_of(3_600) {
        format!("{}h", secs / 3_600)
    } else if secs.is_multiple_of(60) {
        format!("{}m", secs / 60)
    } else {
        format!("{secs}s")
    }
}

fn wait_duration_cell(value: &Value) -> String {
    match value {
        Value::Null => "-".to_owned(),
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                "-".to_owned()
            } else if !s.chars().any(char::is_control)
                && let Some(d) = hgl_ai_kit::settings::parse_duration(trimmed)
            {
                format_wait_duration(d.as_secs())
            } else {
                clean(s, 80)
            }
        }
        other => clean(&other.to_string(), 80),
    }
}

/// Concise human-readable summary for `hgl-ai build waits [--host HOST]`.
pub fn waits(host: &str, doc: &Value) -> String {
    let mut out = String::new();
    let host = if host.trim().is_empty() {
        "-".to_owned()
    } else {
        clean(host, 80)
    };
    let owner = doc.get("owner");
    let owner = owner
        .and_then(Value::as_i64)
        .map(i128::from)
        .or_else(|| owner.and_then(Value::as_u64).map(i128::from));
    if let Some(owner) = owner {
        let _ = writeln!(out, "waits on {host} (owner {owner})");
    } else {
        let _ = writeln!(out, "waits on {host}");
    }
    if let Some(refused) = opt_str(doc, "refused") {
        let _ = writeln!(out, "refused: {}", clean(refused, 240));
    }
    let Some(in_force) = doc
        .get("in_force")
        .and_then(Value::as_object)
        .filter(|m| !m.is_empty())
    else {
        out.push_str("no waits in force\n");
        return out;
    };
    if let Some(enabled) = in_force.get("ready_placement").and_then(Value::as_bool) {
        let _ = writeln!(out, "ready_placement = {enabled}");
    }
    if let Some(modes) = in_force.get("ready_mode").and_then(Value::as_object) {
        let mut repos: Vec<_> = modes.keys().collect();
        repos.sort_unstable();
        for repo in repos {
            if let Some(mode) = modes[repo].as_str() {
                let _ = writeln!(out, "ready_mode.{} = {}", clean(repo, 100), clean(mode, 16));
            }
        }
    }
    let mut entries: Vec<_> = in_force
        .iter()
        .filter(|(k, _)| !matches!(k.as_str(), "ready_placement" | "ready_mode"))
        .collect();
    entries.sort_by_key(|(k, _)| k.as_str());
    let cells: Vec<[String; 2]> = entries
        .into_iter()
        .map(|(k, v)| {
            let key = if k.trim().is_empty() {
                "-".to_owned()
            } else {
                clean(k, 80)
            };
            [key, wait_duration_cell(v)]
        })
        .collect();
    if !cells.is_empty() {
        out.push_str(&format_table(&WAITS_COLUMNS, &cells));
    }
    out
}

#[cfg(test)]
mod tests {
    use crate::build::{BuildStatus, Summary};

    #[test]
    fn a_step_left_for_the_train_is_named_in_both_texts() {
        let row = serde_json::json!({
            "v": 1, "id": "20261221-124032-5d415f", "repo": "demo", "host": "lab1",
            "platform": "linux", "executor": "local", "status": "pass",
            "started_at": "20261221T124201Z", "log_dir": "",
            "steps": [{
                "name": "test-slow", "status": "skipped",
                "trigger_skip": "trigger-mismatch", "left_for": "train"
            }]
        });
        let summary: Summary = serde_json::from_value(row.clone()).unwrap();
        for text in [super::render(&summary), super::status(&row)] {
            let step = text
                .lines()
                .find(|line| line.contains("test-slow"))
                .unwrap();
            assert!(step.ends_with("(left for the train)"), "{step}");
        }
    }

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
                "resident_bytes": 48 * G, "available_bytes": 62 * G
            }
        }))
        .unwrap();
        let line = "  waiting: step fmt asks 128M, held by backfill block behind an earlier 24G \
                    request; pool charged 150G of 159G (48G resident); MemAvailable allows 62G\n";
        assert!(super::render(&s).contains(line), "{}", super::render(&s));
        let w = s.admission.as_mut().unwrap();
        (w.reason, w.jobs, w.ahead_bytes) = (crate::build::AdmissionBlock::Paused, Some(12), None);
        w.other_jobs.insert("lint".into(), 4);
        w.held_jobs.insert("peer/compile".into(), 8);
        let wire = serde_json::to_value(&*w).unwrap();
        assert_eq!(wire["reason"], "paused");
        assert!(super::render(&s).contains("12 jobs, held by admission paused"));
        assert!(super::render(&s).contains("step lint asks for 4 jobs"));
        assert!(super::render(&s).contains("peer/compile holds 8 jobs"));
        s.admission.as_mut().unwrap().held_jobs.clear();
        s.admission.as_mut().unwrap().other_jobs.clear();
        s.admission.as_mut().unwrap().jobs = None;
        // A macOS pool: no MemAvailable, no cgroup RSS.
        let w = s.admission.as_mut().unwrap();
        (w.reason, w.ahead_bytes) = (crate::build::AdmissionBlock::MemoryPool, None);
        (w.resident_bytes, w.unread_steps) = (None, 2);
        w.available_bytes = None;
        let line = "  waiting: step fmt asks 128M, held by memory pool; pool charged 150G of 159G \
                    (RSS not read, 2 steps unread); MemAvailable not read\n";
        assert!(super::render(&s).contains(line), "{}", super::render(&s));
        // A failed gate or sample: no figures from an earlier or empty check.
        let w = s.admission.as_mut().unwrap();
        (w.reason, w.charged_bytes, w.unread_steps) =
            (crate::build::AdmissionBlock::Paused, None, 0);
        let line = "  waiting: step fmt asks 128M, held by admission paused; pool of 159G, no \
                    fresh check; MemAvailable not read\n";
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
    fn speed_table_renders_groups_durations_hosts_and_empty() {
        use std::collections::BTreeSet;

        assert_eq!(super::speed(&[]), "no matching passed builds\n");
        let rows = vec![
            super::SpeedRow {
                group: "demo/builder/linux-x86_64".into(),
                count: 10,
                median_ms: Some(5500.0),
                p90_ms: Some(9000),
                max_ms: Some(10_000),
                parts: [
                    Some((6000.0, 30_000, 10)),
                    Some((500.0, 1000, 10)),
                    Some((4000.0, 7000, 9)),
                    Some((0.0, 20_000, 10)),
                    None,
                ],
                hosts: BTreeSet::from(["host-a".into(), "host-b".into()]),
            },
            super::SpeedRow {
                group: "demo/tester/macos-aarch64".into(),
                count: 1,
                median_ms: Some(125_000.0),
                p90_ms: Some(125_000),
                max_ms: Some(125_000),
                parts: [None; 5],
                hosts: BTreeSet::new(),
            },
        ];
        let want = "\
GROUP                      COUNT  BUILD P50  BUILD P90  BUILD MAX  TOTAL P50/P90  WAITED P50/P90  COMPILED P50/P90  RAN P50/P90  UNKNOWN P50/P90  HOSTS
demo/builder/linux-x86_64     10       5.5s       9.0s        10s       6.0s/30s       0.5s/1.0s    4.0s/7.0s of 9     0.0s/20s                -  host-a, host-b
demo/tester/macos-aarch64      1      2m05s      2m05s      2m05s              -               -                 -            -                -  -
";
        assert_eq!(super::speed(&rows), want);
    }

    #[test]
    fn resources_table_renders_limits_refusals_and_empty() {
        use serde_json::{Value, json};

        assert_eq!(super::resources(&[]), "no builder resources\n");
        let parse = |raw: &str| serde_json::from_str::<Value>(raw).unwrap();
        let rows = vec![
            parse(include_str!(
                "../../../contracts/builder/doc.builder.resources.v1.examples/ok/none-in-force-yet.json"
            )),
            parse(include_str!(
                "../../../contracts/builder/doc.builder.resources.v1.examples/ok/refused.json"
            )),
            parse(include_str!(
                "../../../contracts/builder/doc.builder.resources.v1.examples/ok/no-pool.json"
            )),
            json!({
                "host": "build-4", "used": 3,"waiting":1,"load":2.75,
                "owner": 3,
                "in_force": {
                    "figures": {
                        "step_reserve_gib": 12.5,
                        "step_max_parallel": 0,
                        "step_jobs": 2,
                        "jobs_by_step": {"test": 8},
                        "slots": 2,
                        "step_artifacts_mib": 0
                    },
                    "pool_bytes": 64u64 << 30,
                    "since": "20261224T093000Z",
                    "rules_revision": 9,
                    "set": {}
                },
                "refused": null,
                "unknown": [],
                "retry": "30s"
            }),
        ];
        let text = super::resources(&rows);
        let cells: Vec<_> = text
            .lines()
            .skip(1)
            .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
            .collect();
        assert_eq!(
            cells,
            [
                "build-1 - - - - - - - refused: the step pool cannot be read",
                "build-2 - - - - - 116G r812 refused (r815): step_reserve_gib leaves no memory for steps; unknown: step_colour",
                "build-3 - - - - - - - ok",
                "build-4 2 3 1 2 2.75 64G r9 ok",
            ]
        );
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
            "ID", "STATUS", "REPO", "UNIT", "PLATFORM", "HOST", "PURPOSE", "STARTED",
        ] {
            assert!(lines[0].contains(col), "{out}");
        }
        let purpose_col = lines[0].find("PURPOSE").unwrap();
        let started_col = lines[0].find("STARTED").unwrap();
        assert_eq!(lines[1].find("gate"), Some(purpose_col), "{out}");
        assert_eq!(lines[2].find("artifact"), Some(purpose_col), "{out}");
        assert_eq!(
            lines[1].find("20261221T124201Z"),
            Some(started_col),
            "{out}"
        );
        assert_eq!(&lines[2][started_col..], "-", "{out}");
        assert!(lines[2].contains(r"host-b\nnext"), "{out}");
        assert!(lines[2].contains(" - "), "{out}");
    }

    #[test]
    fn status_renders_queued_running_pass_fail_and_not_run_records() {
        use serde_json::{Value, json};

        let end = "hgl-ai build override end 20261218-171920-5d1a08 --reason TEXT";
        let gone = format!("{end} --host lab2");
        let queued = json!({
            "v": 1,
            "id": "20261218-171920-5d1a08",
            "repo": "hgl-ai",
            "unit": "tester",
            "purpose": "artifact",
            "platform": "linux",
            "arch": "x86_64",
            "host": "lab1",
            "head": "5ac91cea6c8d36fde72f2f24a5641edb26dd49a1",
            "base_sha": "5ac91cea6c8d36fde72f2f24a5641edb26dd49a1",
            "status": "queued",
            "queue_position": 2,
            "started_at": "20261218T171920Z",
            "reason": "waiting for a place on lab1",
            "steps": [],
            "way_out": end,
            "way_out_if_builder_gone": gone
        });
        let out = super::status(&queued);
        assert!(
            out.starts_with("build 20261218-171920-5d1a08  QUEUED\n"),
            "{out}"
        );
        assert!(out.contains("repo:     hgl-ai\n"), "{out}");
        assert!(out.contains("unit:     tester\n"), "{out}");
        assert!(out.contains("purpose:  artifact\n"), "{out}");
        assert!(out.contains("platform: linux-x86_64\n"), "{out}");
        assert!(out.contains("host:     lab1\n"), "{out}");
        assert!(
            out.contains("commit:   5ac91cea6c8d36fde72f2f24a5641edb26dd49a1\n"),
            "{out}"
        );
        assert!(
            out.contains("base:     5ac91cea6c8d36fde72f2f24a5641edb26dd49a1\n"),
            "{out}"
        );
        assert!(out.contains("queue:    position 2\n"), "{out}");
        assert!(
            out.contains("reason:   waiting for a place on lab1\n"),
            "{out}"
        );
        assert!(out.contains(&format!("way_out:  {end}\n")), "{out}");
        assert!(
            out.contains(&format!("way_out (if builder gone): {gone}\n")),
            "{out}"
        );

        let mut many_steps: Vec<Value> = (1..=12)
            .map(|i| json!({"name": format!("step-{i:02}"), "status": "pass", "wall_ms": 1000}))
            .collect();
        many_steps.push(json!({"name": "compile", "status": "running", "wall_ms": 12_000}));
        many_steps.push(json!({"name": "pack", "status": "pending"}));
        let running = json!({
            "v": 1,
            "id": "20261218-170511-b832fa",
            "repo": "hgl-ai",
            "unit": "builder",
            "purpose": "gate",
            "issue": 2420,
            "platform": "macos",
            "arch": "aarch64",
            "host": "lab2",
            "proxy": "lab1",
            "head": "081758b904176822cd468d609fe391b124fd07d3",
            "base": "main",
            "base_sha": "dd89230b3cad6c215c3fa63ace259db25906413a",
            "status": "running",
            "started_at": "20261218T170511Z",
            "total_steps": 16,
            "steps": many_steps,
            "way_out": "hgl-ai build override end 20261218-170511-b832fa --reason TEXT"
        });
        let out = super::status(&running);
        assert!(
            out.starts_with("build 20261218-170511-b832fa  RUNNING\n"),
            "{out}"
        );
        assert!(out.contains("purpose:  gate (#2420)\n"), "{out}");
        assert!(out.contains("host:     lab2 (via lab1)\n"), "{out}");
        assert!(
            out.contains("base:     main (dd89230b3cad6c215c3fa63ace259db25906413a)\n"),
            "{out}"
        );
        assert!(
            out.contains("steps:    12 passed, 1 running, 3 pending (total 16)\n"),
            "{out}"
        );
        assert!(out.contains("  step-01  pass"), "{out}");
        assert!(out.contains("  step-12  pass"), "{out}");
        assert!(out.contains("  compile  running"), "{out}");
        assert!(out.contains("  pack     pending"), "{out}");

        // Selected dependents skipped after a failed prerequisite count toward total_steps,
        // while plan-omitted skips do not.
        let running_dep_skip = json!({
            "v": 1,
            "id": "20261218-170512-b832fb",
            "repo": "hgl-ai",
            "unit": "builder",
            "purpose": "gate",
            "platform": "linux",
            "host": "lab1",
            "status": "running",
            "total_steps": 2,
            "steps": [
                {"name": "lint", "status": "fail", "exit": 1, "wall_ms": 2000},
                {
                    "name": "compile",
                    "status": "skipped",
                    "reason": "needs step lint, which did not pass"
                }
            ]
        });
        let out = super::status(&running_dep_skip);
        assert!(
            out.contains("steps:    1 failed, 1 skipped (total 2)\n"),
            "{out}"
        );
        assert!(!out.contains("pending"), "{out}");

        let running_plan_omit = json!({
            "v": 1,
            "id": "20261218-170513-b832fc",
            "repo": "hgl-ai",
            "unit": "repository",
            "purpose": "gate",
            "platform": "linux",
            "host": "lab1",
            "status": "running",
            "total_steps": 2,
            "steps": [
                {"name": "docs", "status": "skipped", "selection": "unrelated"},
                {"name": "compile", "status": "running"}
            ],
            "test_plan": [
                {"name": "unit"},
                {"name": "docs-links", "selection": "unrelated"},
                {"name": "nightly", "trigger_skip": "trigger-mismatch"}
            ]
        });
        let out = super::status(&running_plan_omit);
        assert!(
            out.contains("steps:    1 running, 1 pending, 1 skipped (total 2)\n"),
            "{out}"
        );
        let plan_line = "test_plan: 1 selected, 2 excluded\n";
        assert!(out.contains(plan_line), "{out}");

        let pass = json!({
            "v": 1,
            "id": "20261127-083000-3fa9c1",
            "repo": "hgl-ai",
            "unit": "builder",
            "purpose": "gate",
            "platform": "linux",
            "arch": "x86_64",
            "host": "lab1",
            "head": "081758b904176822cd468d609fe391b124fd07d3",
            "base_sha": "dd89230b3cad6c215c3fa63ace259db25906413a",
            "status": "pass",
            "wall_ms": 210_000,
            "slot": "warm",
            "recipe_rev": 41,
            "steps": [
                {
                    "name": "compile",
                    "status": "pass",
                    "wall_ms": 142_000,
                    "reserved_bytes": 4u64 << 30,
                    "peak_bytes": 2u64 << 30,
                    "cap_bytes": 8u64 << 30
                },
                {
                    "name": "compile-musl",
                    "status": "skipped",
                    "reason": "left out by the landed recipe"
                }
            ],
            "files": {"units/builder/unit.toml": "name = \"builder\""}
        });
        let out = super::status(&pass);
        assert!(
            out.starts_with("build 20261127-083000-3fa9c1  PASS (3m30s)\n"),
            "{out}"
        );
        assert!(out.contains("details:  slot warm, recipe r41\n"), "{out}");
        assert!(out.contains("reserved 4G  peak 2G/8G"), "{out}");
        assert!(
            out.contains("compile-musl  skipped        -: left out by the landed recipe"),
            "{out}"
        );
        assert!(
            out.contains("files:    1 (use --json for contents)\n"),
            "{out}"
        );
        assert!(!out.contains("way_out"), "{out}");

        // Ready records its comparison commit in `base` and `compared` with no
        // `base_sha`: show that commit once rather than repeating it on a second line.
        let sha = "dd89230b3cad6c215c3fa63ace259db25906413a";
        let ready = json!({
            "v": 1,
            "id": "20261226-041448-b1503a",
            "repo": "hgl-compiler",
            "unit": "repository",
            "purpose": "ready",
            "platform": "linux",
            "host": "lab1",
            "base": sha,
            "compared": sha,
            "status": "pass",
            "steps": []
        });
        let out = super::status(&ready);
        assert!(out.contains(&format!("base:     {sha}\n")), "{out}");
        assert!(!out.contains("compared:"), "{out}");

        let mut fail: Value = serde_json::from_str(include_str!(
            "../../../contracts/builder/doc.builder.build.v2.examples/ok/v2-protocol-summary.json"
        ))
        .unwrap();
        let fresh = "hgl-ai build override fresh 20261127-083000-7b4fa3 --reason TEXT";
        fail["way_out"] = json!(fresh);
        let out = super::status(&fail);
        assert!(
            out.starts_with("build 20261127-083000-7b4fa3  FAIL\n"),
            "{out}"
        );
        assert!(out.contains("  test  fail         81s  exit 101"), "{out}");
        assert!(
            out.contains("src/lib.rs:10:5 [E0308] mismatched types  [test 1234-2345]"),
            "{out}"
        );
        assert!(
            out.contains("warnings: 4 (unused_variables 3, dead_code 1)\n"),
            "{out}"
        );
        assert!(out.contains(&format!("way_out:  {fresh}\n")), "{out}");

        let not_run = json!({
            "v": 1,
            "id": "20261218-160000-000002",
            "repo": "hgl-ai",
            "unit": "builder",
            "purpose": "ready",
            "platform": "linux",
            "host": "lab1",
            "status": "not-run",
            "not_run_cause": "invalid-request",
            "reason": "unknown step bogus",
            "steps": []
        });
        let out = super::status(&not_run);
        assert!(
            out.starts_with("build 20261218-160000-000002  NOT-RUN (invalid-request)\n"),
            "{out}"
        );
        assert!(out.contains("reason:   unknown step bogus\n"), "{out}");
        assert!(!out.contains("way_out"), "{out}");
    }

    #[test]
    fn status_sanitizes_untrusted_strings_and_handles_minimal_rows() {
        use serde_json::json;

        assert_eq!(super::status(&json!({})), "build -  UNKNOWN\n");

        let secret_path = ["/", "home", "/alice/secret"].concat();
        let row = json!({
            "id": "20261218-160000-000003",
            "status": "not-run",
            "host": "host-a\nforged",
            "reason": format!("failed\x1b[31m with token=supersecret123 at {secret_path}"),
            "steps": [
                {
                    "name": "bad\nstep",
                    "status": "fail",
                    "reason": "line1\nline2"
                }
            ],
            "way_out": "hgl-ai build again 20261218-160000-000003\nrm -rf"
        });
        let out = super::status(&row);
        assert!(out.contains(r"host:     host-a\nforged"), "{out}");
        assert!(!out.contains('\x1b'), "{out}");
        assert!(!out.contains("supersecret123"), "{out}");
        assert!(!out.contains(&secret_path), "{out}");
        assert!(out.contains("[redacted]"), "{out}");
        assert!(out.contains(r"bad\nstep"), "{out}");
        assert!(out.contains(r"line1\nline2"), "{out}");
        assert!(
            out.contains(r"way_out:  hgl-ai build again 20261218-160000-000003\nrm -rf"),
            "{out}"
        );
    }

    #[test]
    fn waits_renders_empty_populated_and_refused_summaries() {
        use serde_json::json;

        assert_eq!(
            super::waits("host-a", &json!({})),
            "waits on host-a\nno waits in force\n"
        );
        assert_eq!(
            super::waits("", &json!({"in_force": {}})),
            "waits on -\nno waits in force\n"
        );
        let empty = json!({
            "owner": 42,
            "in_force": {},
            "refused": "the host file is not TOML"
        });
        assert_eq!(
            super::waits("host-a", &empty),
            "waits on host-a (owner 42)\nrefused: the host file is not TOML\nno waits in force\n"
        );

        let mut doc = serde_json::to_value(crate::waits::Shown::default()).unwrap();
        doc["owner"] = json!(1_734_540_000_000_000_000i64);
        let want = "\
waits on host-a (owner 1734540000000000000)
ready_placement = false
WAIT                 VALUE
absent_for           45m
alive_every          30s
alive_for            2m
artifact_cache       16
artifact_copy        1m
artifact_retry       5s
author_late          30m
author_wait          0s
build_limit          0s
cap_grace            25s
claim_late           1h
claim_look           2m
fault_known          7d
fetch_main           10m
keep_limit           1d
keep_sweep           1m
kept_bytes           68719476736
kept_retry           30s
left_look            10m
left_measure         6h
look_retry           30s
owner_retry          30s
progress_per_minute  4
ready_ask            30s
remote_grace         10s
reply_kept           30s
reply_refusals       5
reply_sweep_floor    1000
reread               30s
result_retry         15s
rules_retry          30s
standby_return       2s
step_output          5s
transfer_idle        5m
warm_wait            5m
";
        assert_eq!(super::waits("host-a", &doc), want);

        let refused = json!({
            "owner": 7,
            "in_force": {
                "artifact_copy": "0s",
                "fetch_main": "3600s",
                "kept_retry": "90s"
            },
            "refused": "waits.kept_retry is not from 1s to 3600s"
        });
        let want = "\
waits on host-b (owner 7)
refused: waits.kept_retry is not from 1s to 3600s
WAIT           VALUE
artifact_copy  0s
fetch_main     1h
kept_retry     90s
";
        assert_eq!(super::waits("host-b", &refused), want);
    }

    #[test]
    fn ready_modes_render_by_repository_outside_wait_durations() {
        let repo = "long-repository-name-".repeat(4);
        let mut doc = serde_json::json!({"in_force":{"ready_mode":{"demo":"head"}}});
        doc["in_force"]["ready_mode"][&repo] = "merged".into();
        let modes =
            format!("waits on host-a\nready_mode.demo = head\nready_mode.{repo} = merged\n");
        assert_eq!(super::waits("host-a", &doc), modes);
        doc["in_force"]["reread"] = "30s".into();
        let out = super::waits("host-a", &doc);
        let table = out.strip_prefix(&modes).unwrap();
        assert!(table.starts_with("WAIT") && table.contains("reread"));
        assert!(!table.contains("ready_mode"));
    }

    #[test]
    fn waits_sanitizes_control_characters_and_sensitive_text() {
        use serde_json::json;

        let secret_path = ["/", "home", "/alice/secret"].concat();
        let doc = json!({
            "owner": 9,
            "in_force": {
                "bad\nkey\x1b[31m": "30s\nforged\x1b[0m",
                "empty_val": "",
                "null_val": null
            },
            "refused": format!("bad\tline\r\n\x1b[31m\0 token=supersecret123 at {secret_path}")
        });
        let out = super::waits("host-a\nforged\x1b[31m", &doc);
        let no_ctrl = out.chars().all(|c| c == '\n' || !c.is_control());
        assert!(no_ctrl, "{out:?}");
        assert!(!out.contains('\x1b'), "{out:?}");
        assert!(!out.contains('\r'), "{out:?}");
        assert!(!out.contains('\t'), "{out:?}");
        assert!(!out.contains('\0'), "{out:?}");
        assert!(!out.contains("supersecret123"), "{out}");
        assert!(!out.contains(&secret_path), "{out}");
        assert!(
            out.starts_with("waits on host-a\\nforged\\u{1b}[31m (owner 9)\n"),
            "{out}"
        );
        assert!(out.contains(r"bad\nkey\u{1b}[31m"), "{out}");
        assert!(out.contains(r"30s\nforged\u{1b}[0m"), "{out}");
        assert!(out.contains("[redacted]"), "{out}");
        let row = |name: &str| out.lines().find(|l| l.starts_with(name)).unwrap();
        assert!(row("empty_val").ends_with("  -"), "{out}");
        assert!(row("null_val").ends_with("  -"), "{out}");
    }
}
