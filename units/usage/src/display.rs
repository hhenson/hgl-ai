//! Display and staleness helpers moved from v2 `crates/usage/src/lib.rs`.

use std::collections::BTreeMap;

use hgl_ai_kit::{Time, clock::parse_stamp};
use serde::Deserialize;

use crate::record::UsageRecord;
use crate::way;

/// Hours from `now` to a bucket's reset, one decimal; negative once passed.
pub fn hours_to(resets_at: Option<&str>, now: Time) -> Option<f64> {
    let secs = (parse_stamp(resets_at?)? - now).num_seconds();
    let h = (secs as f64 / 360.0).round() / 10.0;
    // Passed by under six minutes still reads as passed: never `-0.0` or `0.0`.
    Some(if secs <= 0 && h == 0.0 { -0.1 } else { h })
}

fn reset_cell(resets_at: Option<&str>, now: Time) -> String {
    match hours_to(resets_at, now) {
        None => "-".to_string(),
        Some(h) if h < 0.0 => "passed".to_string(),
        Some(h) => format!("{h:.1}h"),
    }
}

fn age(secs: i64) -> String {
    match secs.max(0) {
        s if s < 120 => format!("{s}s"),
        s if s < 7200 => format!("{}m", s / 60),
        s if s < 172_800 => format!("{}h", s / 3600),
        s => format!("{}d", s / 86_400),
    }
}

fn sanitize(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() { '?' } else { c })
        .collect()
}

/// Why a record no longer describes a login in use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stale {
    /// The record's login reported another vendor account later (`replaced_by`).
    Replaced(String),
    /// Nobody has observed it for longer than its shortest window: the numbers say
    /// nothing of the window now running.
    NotSeen,
}

impl Stale {
    /// The word shown for it: `replaced` or `not seen`.
    pub fn word(&self) -> &'static str {
        match self {
            Stale::Replaced(_) => "replaced",
            Stale::NotSeen => "not seen",
        }
    }
}

/// A window's length in minutes: `5h`, `week`, `month`, or `<n>m`, `<n>h`, `<n>d`.
pub fn window_minutes(window: &str) -> Option<i64> {
    match window {
        "week" => Some(7 * 1440),
        "month" => Some(30 * 1440),
        w => {
            let n: i64 = w.get(..w.len().checked_sub(1)?)?.parse().ok()?;
            match w.as_bytes().last()? {
                b'm' => Some(n),
                b'h' => n.checked_mul(60),
                b'd' => n.checked_mul(1440),
                _ => None,
            }
        }
    }
}

/// Whether `r` is stale at `now` (shared by `usage show` and the console, which applies
/// the same rule). A record with no window of a known length cannot be judged old.
pub fn stale(r: &UsageRecord, now: Time) -> Option<Stale> {
    if let Some(by) = &r.replaced_by {
        return Some(Stale::Replaced(by.clone()));
    }
    let shortest = r
        .buckets
        .iter()
        .filter_map(|b| window_minutes(&b.window))
        .min()?;
    let seen = parse_stamp(&r.observed_at)?;
    ((now - seen).num_seconds() > shortest.saturating_mul(60)).then_some(Stale::NotSeen)
}

/// Each window that keeps work off `r` at `now`, with its end. An `exhaustion` does so
/// also where the window's own figure is lower, and ends at its reset. A full figure does so
/// until a reading replaces it.
fn spent(r: &UsageRecord, now: Time) -> Vec<String> {
    let open = |resets_at: &str| parse_stamp(resets_at).is_none_or(|end| now < end);
    let mut out = Vec::new();
    for e in r.exhaustion.iter().filter(|e| open(&e.resets_at)) {
        let line = format!("{} {} until {}", e.scope, e.window, e.resets_at);
        if !out.contains(&line) {
            out.push(line);
        }
    }
    for b in r.buckets.iter().filter(|b| b.used_pct >= 100.0) {
        let line = match &b.resets_at {
            Some(end) if !open(end) => format!(
                "{} {}: its reset {end} has passed, and its last figure is still full",
                b.scope, b.window
            ),
            Some(end) => format!("{} {} until {end}", b.scope, b.window),
            None => format!("{} {}", b.scope, b.window),
        };
        if !out.contains(&line) {
            out.push(line);
        }
    }
    out
}

fn render_rows(rows: &[Vec<String>]) -> String {
    let cols = rows.first().map_or(0, Vec::len);
    let widths: Vec<usize> = (0..cols)
        .map(|i| rows.iter().map(|r| r[i].chars().count()).max().unwrap_or(0))
        .collect();
    let mut out = String::new();
    for r in rows {
        let cells: Vec<String> = r
            .iter()
            .zip(&widths)
            .map(|(c, w)| format!("{c:<w$}"))
            .collect();
        out.push_str(cells.join("  ").trim_end());
        out.push('\n');
    }
    out
}

/// The `usage show` table: one row per bucket, then the records' notes; a STATE column
/// names each stale record's state (`usage show --all`).
pub fn table(records: &[UsageRecord], now: Time) -> String {
    let mut head = vec![
        "RUNTIME", "ACCOUNT", "LABEL", "HOST", "PLAN", "SCOPE", "WINDOW", "USED", "RESET", "AGE",
    ];
    let states: Vec<Option<Stale>> = records.iter().map(|r| stale(r, now)).collect();
    let show_state = states.iter().any(Option::is_some);
    if show_state {
        head.push("STATE");
    }
    let mut rows: Vec<Vec<String>> = vec![head.iter().map(|s| s.to_string()).collect()];
    let mut notes = Vec::new();
    for (r, state) in records.iter().zip(&states) {
        let age = parse_stamp(&r.observed_at).map_or("?".into(), |t| age((now - t).num_seconds()));
        let base = |scope: String, window: String, used: String, reset: String| {
            let mut row = vec![
                r.runtime.to_string(),
                sanitize(&r.account),
                r.label.as_deref().map_or_else(|| "-".into(), sanitize),
                sanitize(&r.host),
                r.plan.as_deref().map_or_else(|| "-".into(), sanitize),
                sanitize(&scope),
                sanitize(&window),
                used,
                reset,
                age.clone(),
            ];
            if show_state {
                row.push(state.as_ref().map_or("-", Stale::word).to_string());
            }
            row
        };
        if r.buckets.is_empty() {
            rows.push(base("-".into(), "-".into(), "-".into(), "-".into()));
        }
        for b in &r.buckets {
            let reset = reset_cell(b.resets_at.as_deref(), now);
            rows.push(base(
                b.scope.clone(),
                b.window.clone(),
                format!("{:.0}%", b.used_pct),
                reset,
            ));
        }
        let key = r.key();
        if let Some(op) = &r.operator {
            for w in &op.windows {
                notes.push(format!(
                    "{key}: operator hold: {} {} until {} ({})",
                    sanitize(&w.scope),
                    sanitize(&w.window),
                    sanitize(&w.until),
                    sanitize(&w.request)
                ));
            }
        }
        if let Some(l) = &r.limit_reached {
            notes.push(format!("{key}: limit reached: {}", sanitize(l)));
        }
        let spent = spent(r, now);
        for window in &spent {
            notes.push(format!("{key}: spent: {}", sanitize(window)));
        }
        if r.replaced_by.is_none() && (r.limit_reached.is_some() || !spent.is_empty()) {
            notes.push(format!(
                "{key}: if it is not spent: {}",
                way::rewrite_command(&key)
            ));
        }
        if parse_stamp(&r.observed_at).is_some_and(|seen| now < seen) {
            notes.push(format!(
                "{key}: observed ahead of the clock, so another login's reading of it does \
                 not count: `hgl-ai usage forget {}`",
                r.account
            ));
        }
        for u in &r.unparsed {
            notes.push(format!("{key}: unparsed: {}", sanitize(u)));
        }
    }
    let mut out = render_rows(&rows);
    for n in notes {
        out.push_str(&n);
        out.push('\n');
    }
    out
}

/// Token and optional monetary cost view of `figure.v1`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct FigureView {
    pub input_tokens: u64,
    pub output_tokens: u64,
    #[serde(default)]
    pub cost: Option<f64>,
    #[serde(default)]
    pub currency: Option<String>,
}

fn format_cost(cost: Option<f64>, currency: Option<&str>) -> String {
    match (cost, currency) {
        (Some(amount), Some(currency)) if amount.is_finite() => {
            format!("{amount:.2} {}", sanitize(currency))
        }
        _ => "-".to_owned(),
    }
}

/// Last-turn summary from `doc.usage.seat.v1`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct SeatLastView {
    pub id: String,
    pub seat: String,
    #[serde(default)]
    pub started_at: Option<String>,
    #[serde(default)]
    pub ended_at: Option<String>,
    pub outcome: String,
}

/// One per-day row of `doc.usage.seat.v1`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct SeatDayView {
    pub day: String,
    #[serde(rename = "for")]
    pub cause: String,
    #[serde(default)]
    pub model: Option<String>,
    pub turns: u64,
    #[serde(default)]
    pub cost: Option<FigureView>,
    #[serde(default)]
    pub unknown: Option<u64>,
}

/// Display view of `doc.usage.seat.v1`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct SeatSummary {
    pub seat: String,
    #[serde(default)]
    pub turns: Option<u64>,
    #[serde(default)]
    pub outcomes: Option<BTreeMap<String, u64>>,
    #[serde(default)]
    pub input_tokens: Option<u64>,
    #[serde(default)]
    pub output_tokens: Option<u64>,
    #[serde(default)]
    pub last: Option<SeatLastView>,
    #[serde(default)]
    pub days: Vec<SeatDayView>,
}

impl SeatSummary {
    /// Sum of `outcomes` when present; `Err` on `u64` overflow.
    pub fn outcomes_sum(&self) -> Result<Option<u64>, &'static str> {
        let Some(outcomes) = &self.outcomes else {
            return Ok(None);
        };
        let mut sum = 0u64;
        for &count in outcomes.values() {
            sum = sum.checked_add(count).ok_or("seat outcomes overflow")?;
        }
        Ok(Some(sum))
    }

    /// Total turns when stated via `turns` or `outcomes`; `Err` on `u64` overflow.
    pub fn total_turns(&self) -> Result<Option<u64>, &'static str> {
        let outcomes = self.outcomes_sum()?;
        Ok(self.turns.or(outcomes))
    }
}

fn seat_days_cost(s: &SeatSummary) -> String {
    let mut by_currency = BTreeMap::<String, f64>::new();
    let mut min_day: Option<&str> = None;
    let mut max_day: Option<&str> = None;
    let mut unpriced_in_days = false;
    let mut days_turns = Some(0u64);
    let mut days_in = Some(0u64);
    let mut days_out = Some(0u64);
    for day in &s.days {
        let d = day.day.as_str();
        min_day = Some(min_day.map_or(d, |cur| cur.min(d)));
        max_day = Some(max_day.map_or(d, |cur| cur.max(d)));
        days_turns = days_turns.and_then(|acc| acc.checked_add(day.turns));
        if day.unknown.unwrap_or(0) > 0 {
            unpriced_in_days = true;
        }
        match &day.cost {
            Some(fig) => {
                days_in = days_in.and_then(|acc| acc.checked_add(fig.input_tokens));
                days_out = days_out.and_then(|acc| acc.checked_add(fig.output_tokens));
                if let (Some(amount), Some(currency)) = (fig.cost, fig.currency.as_deref())
                    && amount.is_finite()
                {
                    *by_currency.entry(sanitize(currency)).or_default() += amount;
                } else if day.turns > 0 || fig.input_tokens > 0 || fig.output_tokens > 0 {
                    unpriced_in_days = true;
                }
            }
            None if day.turns > 0 => unpriced_in_days = true,
            None => {}
        }
    }
    if by_currency.is_empty() {
        return "-".to_owned();
    }
    let amounts = by_currency
        .into_iter()
        .map(|(currency, total)| format!("{total:.2} {currency}"))
        .collect::<Vec<_>>()
        .join(", ");
    let total_turns = s.total_turns().ok().flatten();
    let complete = !unpriced_in_days
        && total_turns.is_some()
        && total_turns == days_turns
        && s.input_tokens.is_some()
        && s.input_tokens == days_in
        && s.output_tokens.is_some()
        && s.output_tokens == days_out;
    let period = match (min_day, max_day) {
        (Some(lo), Some(hi)) if lo == hi => sanitize(lo),
        (Some(lo), Some(hi)) => format!("{}..{}", sanitize(lo), sanitize(hi)),
        _ => String::new(),
    };
    match (complete, period.is_empty()) {
        (true, true) => amounts,
        (true, false) => format!("{amounts} ({period})"),
        (false, true) => format!("{amounts} (partial)"),
        (false, false) => format!("{amounts} (partial, {period})"),
    }
}

fn seat_last_stamp(last: &SeatLastView) -> Option<&str> {
    last.ended_at
        .as_deref()
        .or(last.started_at.as_deref())
        .or_else(|| last.id.get(..16).filter(|s| parse_stamp(s).is_some()))
}

fn opt_text(s: Option<&str>) -> String {
    s.map_or_else(|| "-".to_owned(), sanitize)
}

fn seat_days_table(days: &[SeatDayView]) -> String {
    let show_unknown = days.iter().any(|d| d.unknown.is_some());
    let mut head = vec!["DAY", "FOR", "MODEL", "TURNS"];
    head.extend(["INPUT", "OUTPUT", "COST"]);
    if show_unknown {
        head.push("UNKNOWN");
    }
    let mut rows: Vec<Vec<String>> = vec![head.into_iter().map(str::to_owned).collect()];
    for d in days {
        let (input, output, cost) = match &d.cost {
            Some(c) => (
                c.input_tokens.to_string(),
                c.output_tokens.to_string(),
                format_cost(c.cost, c.currency.as_deref()),
            ),
            None => ("-".to_owned(), "-".to_owned(), "-".to_owned()),
        };
        let mut row = vec![
            sanitize(&d.day),
            sanitize(&d.cause),
            opt_text(d.model.as_deref()),
            d.turns.to_string(),
            input,
            output,
            cost,
        ];
        if show_unknown {
            let unknown = match d.unknown {
                Some(n) => n.to_string(),
                None => "-".to_owned(),
            };
            row.push(unknown);
        }
        rows.push(row);
    }
    render_rows(&rows)
}

/// The `usage seats` table: one row per seat, and a daily breakdown when showing one named
/// seat with per-day rows. `DAYS_COST` sums only priced entries retained in `days`, labelled
/// with its period and `partial` whenever history or unpriced rows are excluded.
pub fn seats_table(seats: &[SeatSummary], now: Time, show_days: bool) -> String {
    let mut head = vec!["SEAT", "TURNS", "INPUT", "OUTPUT", "DAYS_COST"];
    head.extend(["OUTCOME", "LAST", "AGE"]);
    let mut rows: Vec<Vec<String>> = vec![head.into_iter().map(str::to_owned).collect()];
    for s in seats {
        let turns = match s.total_turns() {
            Ok(Some(n)) => n.to_string(),
            Ok(None) => "-".to_owned(),
            Err(_) => "?".to_owned(),
        };
        let input = match s.input_tokens {
            Some(n) => n.to_string(),
            None => "-".to_owned(),
        };
        let output = match s.output_tokens {
            Some(n) => n.to_string(),
            None => "-".to_owned(),
        };
        let (outcome, last_at, last_age) = match &s.last {
            Some(last) => {
                let stamp = seat_last_stamp(last);
                let last_at = opt_text(stamp);
                let last_age = match stamp.and_then(parse_stamp) {
                    Some(t) => age((now - t).num_seconds()),
                    None => "-".to_owned(),
                };
                (sanitize(&last.outcome), last_at, last_age)
            }
            None => {
                let day = opt_text(s.days.first().map(|d| d.day.as_str()));
                ("-".to_owned(), day, "-".to_owned())
            }
        };
        rows.push(vec![
            sanitize(&s.seat),
            turns,
            input,
            output,
            seat_days_cost(s),
            outcome,
            last_at,
            last_age,
        ]);
    }
    let mut out = render_rows(&rows);
    if show_days
        && let [one] = seats
        && !one.days.is_empty()
    {
        out.push('\n');
        out.push_str(&seat_days_table(&one.days));
    }
    out
}

/// Display view of a task's cost statement (`evt.usage.cost.v1`).
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct TaskStatementView {
    pub cost: FigureView,
    #[serde(default)]
    pub workers: Vec<TaskWorkerView>,
    #[serde(default)]
    pub control: Vec<TaskControlView>,
}

/// One worker's totals and bindings in [`TaskStatementView`].
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct TaskWorkerView {
    pub worker: TaskWorkerSeatView,
    pub cost: FigureView,
    #[serde(default)]
    pub bindings: Vec<TaskBindingView>,
}

/// The worker seat's role.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct TaskWorkerSeatView {
    pub role: String,
}

/// One binding's metadata and totals in [`TaskWorkerView`].
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct TaskBindingView {
    pub number: u64,
    pub host: String,
    #[serde(default)]
    pub account: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
    pub cost: FigureView,
}

/// One control topic's totals in [`TaskStatementView`].
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct TaskControlView {
    pub seat: TaskControlSeatView,
    pub cost: FigureView,
}

/// The control topic's seat name.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct TaskControlSeatView {
    pub name: String,
}

struct TaskRow<'a> {
    role: String,
    binding: String,
    host: String,
    account: String,
    model: String,
    effort: String,
    fig: &'a FigureView,
}

/// The `usage task` table: per-worker/binding totals, control topics, and task total.
pub fn task_table(stmt: &TaskStatementView) -> String {
    let show_effort = stmt
        .workers
        .iter()
        .any(|w| w.bindings.iter().any(|b| b.effort.is_some()));
    let mut head = vec!["ROLE", "BINDING", "HOST", "ACCOUNT", "MODEL"];
    if show_effort {
        head.push("EFFORT");
    }
    head.extend(["INPUT", "OUTPUT", "COST"]);
    let mut rows: Vec<Vec<String>> = vec![head.into_iter().map(str::to_owned).collect()];
    let mut push_row = |entry: TaskRow<'_>| {
        let mut row = vec![
            entry.role,
            entry.binding,
            entry.host,
            entry.account,
            entry.model,
        ];
        if show_effort {
            row.push(entry.effort);
        }
        let fig = entry.fig;
        row.push(fig.input_tokens.to_string());
        row.push(fig.output_tokens.to_string());
        row.push(format_cost(fig.cost, fig.currency.as_deref()));
        rows.push(row);
    };
    let dash = || "-".to_owned();
    for w in &stmt.workers {
        let role = sanitize(&w.worker.role);
        for b in &w.bindings {
            push_row(TaskRow {
                role: role.clone(),
                binding: b.number.to_string(),
                host: sanitize(&b.host),
                account: b.account.as_deref().map_or_else(dash, sanitize),
                model: b.model.as_deref().map_or_else(dash, sanitize),
                effort: b.effort.as_deref().map_or_else(dash, sanitize),
                fig: &b.cost,
            });
        }
        if w.bindings.len() > 1 {
            push_row(TaskRow {
                role,
                binding: "total".to_owned(),
                host: dash(),
                account: dash(),
                model: dash(),
                effort: dash(),
                fig: &w.cost,
            });
        }
    }
    for c in &stmt.control {
        push_row(TaskRow {
            role: format!("control:{}", sanitize(&c.seat.name)),
            binding: dash(),
            host: dash(),
            account: dash(),
            model: dash(),
            effort: dash(),
            fig: &c.cost,
        });
    }
    push_row(TaskRow {
        role: "total".to_owned(),
        binding: dash(),
        host: dash(),
        account: dash(),
        model: dash(),
        effort: dash(),
        fig: &stmt.cost,
    });
    render_rows(&rows)
}

/// Linked task reference in `doc.usage.cost.v1`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct PrCostTaskView {
    pub repo: String,
    pub issue: u64,
}

/// Landing metadata in `doc.usage.cost.v1`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct PrCostLandedView {
    pub merge_commit: String,
    #[serde(default)]
    pub at: Option<String>,
}

/// Fold cursor in `doc.usage.cost.v1`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct PrCostFoldedView {
    pub place: u64,
    pub id: String,
}

/// One turn entry in `doc.usage.cost.v1`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct PrCostTurnView {
    pub id: String,
    pub seat: String,
    #[serde(default)]
    pub role: Option<String>,
    #[serde(default)]
    pub runtime: Option<String>,
    #[serde(default)]
    pub family: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub account: Option<String>,
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub started_at: Option<String>,
    #[serde(default)]
    pub ended_at: Option<String>,
    #[serde(default)]
    pub duration_ms: Option<u64>,
    pub outcome: String,
    #[serde(default)]
    pub input_tokens: Option<u64>,
    #[serde(default)]
    pub output_tokens: Option<u64>,
}

/// Display view of `doc.usage.cost.v1`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct PrCostView {
    pub repo: String,
    pub pr: u64,
    #[serde(default)]
    pub task: Option<PrCostTaskView>,
    #[serde(default)]
    pub turns: Vec<PrCostTurnView>,
    #[serde(default)]
    pub review_rounds: Option<u64>,
    #[serde(default)]
    pub escaped: Option<u64>,
    #[serde(default)]
    pub landed: Option<PrCostLandedView>,
    pub folded: PrCostFoldedView,
}

/// Aggregated turn and token totals for a PR or `(role, model)` group.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PrCostTotals {
    pub turns: usize,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub unknown_turns: usize,
}

impl PrCostTotals {
    fn add_turn(&mut self, turn: &PrCostTurnView) -> Result<(), &'static str> {
        self.turns += 1;
        if let Some(n) = turn.input_tokens {
            let prev = self.input_tokens.unwrap_or(0);
            let sum = prev.checked_add(n).ok_or("cost input_tokens overflow")?;
            self.input_tokens = Some(sum);
        }
        if let Some(n) = turn.output_tokens {
            let prev = self.output_tokens.unwrap_or(0);
            let sum = prev.checked_add(n).ok_or("cost output_tokens overflow")?;
            self.output_tokens = Some(sum);
        }
        if turn.input_tokens.is_none() || turn.output_tokens.is_none() {
            self.unknown_turns += 1;
        }
        Ok(())
    }

    fn format_tokens(&self) -> (String, String) {
        if self.turns == 0 {
            return ("0".to_owned(), "0".to_owned());
        }
        let fmt = |v: Option<u64>| match v {
            Some(n) => n.to_string(),
            None => "-".to_owned(),
        };
        (fmt(self.input_tokens), fmt(self.output_tokens))
    }
}

impl PrCostView {
    /// Sum known tokens across all turns; returns `Err` on `u64` overflow.
    pub fn totals(&self) -> Result<PrCostTotals, &'static str> {
        let mut out = PrCostTotals::default();
        for turn in &self.turns {
            out.add_turn(turn)?;
        }
        Ok(out)
    }
}

fn count_unknown_turns(turns: &[PrCostTurnView]) -> usize {
    turns
        .iter()
        .filter(|t| t.input_tokens.is_none() || t.output_tokens.is_none())
        .count()
}

fn escape_label(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if c == '\\' {
            out.push_str("\\\\");
        } else if c.is_control() {
            out.extend(c.escape_default());
        } else {
            out.push(c);
        }
    }
    out
}

fn format_pr_status(landed: Option<&PrCostLandedView>) -> String {
    match landed {
        Some(l) => match &l.at {
            Some(at) => format!("landed ({}, {})", sanitize(at), sanitize(&l.merge_commit)),
            None => format!("landed ({})", sanitize(&l.merge_commit)),
        },
        None => "not landed".to_owned(),
    }
}

fn short_commit(commit: &str) -> String {
    sanitize(commit).chars().take(12).collect()
}

/// The `usage pr` summary: PR status/landing info, review rounds, escaped defects,
/// total turns/tokens, and a breakdown table by `(role, model)`.
pub fn pr_cost_summary(view: &PrCostView) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "PR:            {}#{}\n",
        sanitize(&view.repo),
        view.pr
    ));
    if let Some(task) = &view.task {
        out.push_str(&format!(
            "Task:          {}#{}\n",
            sanitize(&task.repo),
            task.issue
        ));
    }
    out.push_str(&format!(
        "Status:        {}\n",
        format_pr_status(view.landed.as_ref())
    ));
    out.push_str(&format!(
        "Review rounds: {}\n",
        view.review_rounds.unwrap_or(0)
    ));
    out.push_str(&format!("Escaped:       {}\n", view.escaped.unwrap_or(0)));
    out.push_str(&format!("Turns:         {}\n", view.turns.len()));

    let (total_in, total_out, total_unknown) = match view.totals() {
        Ok(t) => {
            let (i, o) = t.format_tokens();
            (i, o, t.unknown_turns)
        }
        Err(_) => (
            "?".to_owned(),
            "?".to_owned(),
            count_unknown_turns(&view.turns),
        ),
    };
    if total_unknown > 0 {
        out.push_str(&format!(
            "Tokens:        {total_in} in, {total_out} out ({total_unknown} unknown)\n"
        ));
    } else {
        out.push_str(&format!("Tokens:        {total_in} in, {total_out} out\n"));
    }

    if view.turns.is_empty() {
        return out;
    }

    let mut by_group: BTreeMap<_, Result<PrCostTotals, &'static str>> = BTreeMap::new();
    for turn in &view.turns {
        let key = (
            turn.role.is_none(),
            turn.role.as_deref().unwrap_or(""),
            turn.model.is_none(),
            turn.model.as_deref().unwrap_or(""),
        );
        let entry = by_group
            .entry(key)
            .or_insert_with(|| Ok(PrCostTotals::default()));
        if let Ok(acc) = entry
            && let Err(why) = acc.add_turn(turn)
        {
            *entry = Err(why);
        }
    }

    let show_unknown = total_unknown > 0;
    let mut head = vec!["ROLE", "MODEL", "TURNS", "INPUT", "OUTPUT"];
    if show_unknown {
        head.push("UNKNOWN");
    }
    let mut rows: Vec<Vec<String>> = vec![head.into_iter().map(str::to_owned).collect()];
    for ((role_missing, role_raw, model_missing, model_raw), group) in by_group {
        let role = if role_missing {
            "-".to_owned()
        } else {
            escape_label(role_raw)
        };
        let model = if model_missing {
            "-".to_owned()
        } else {
            escape_label(model_raw)
        };
        let (turns, input, output, unknown) = match group {
            Ok(g) => {
                let (i, o) = g.format_tokens();
                let u = if g.unknown_turns > 0 {
                    g.unknown_turns.to_string()
                } else {
                    "-".to_owned()
                };
                (g.turns.to_string(), i, o, u)
            }
            Err(_) => (
                "?".to_owned(),
                "?".to_owned(),
                "?".to_owned(),
                "?".to_owned(),
            ),
        };
        let mut row = vec![role, model, turns, input, output];
        if show_unknown {
            row.push(unknown);
        }
        rows.push(row);
    }
    let mut total_row = vec![
        "total".to_owned(),
        "-".to_owned(),
        view.turns.len().to_string(),
        total_in,
        total_out,
    ];
    if show_unknown {
        total_row.push(total_unknown.to_string());
    }
    rows.push(total_row);

    out.push('\n');
    out.push_str(&render_rows(&rows));
    out
}

/// The `usage costs` table: one row per PR with task, status, turns, tokens, review rounds,
/// escaped defects, and landing timestamp or short merge commit.
pub fn pr_costs_table(costs: &[PrCostView]) -> String {
    let totals: Vec<_> = costs.iter().map(PrCostView::totals).collect();
    let show_unknown = costs.iter().any(|c| count_unknown_turns(&c.turns) > 0);
    let mut head = vec!["PR", "TASK", "STATUS", "TURNS", "INPUT", "OUTPUT"];
    if show_unknown {
        head.push("UNKNOWN");
    }
    head.extend(["REVIEWS", "ESCAPED", "LANDED"]);
    let mut rows: Vec<Vec<String>> = vec![head.into_iter().map(str::to_owned).collect()];
    for (view, tot) in costs.iter().zip(&totals) {
        let pr_cell = format!("{}#{}", sanitize(&view.repo), view.pr);
        let task_cell = match &view.task {
            Some(t) => format!("{}#{}", sanitize(&t.repo), t.issue),
            None => "-".to_owned(),
        };
        let (status_cell, landed_cell) = match &view.landed {
            Some(l) => {
                let at = match l.at.as_deref() {
                    Some(at) => sanitize(at),
                    None => short_commit(&l.merge_commit),
                };
                ("landed".to_owned(), at)
            }
            None => ("not landed".to_owned(), "-".to_owned()),
        };
        let (input_cell, output_cell, unknown_cell) = match tot {
            Ok(t) => {
                let (i, o) = t.format_tokens();
                let u = if t.unknown_turns > 0 {
                    t.unknown_turns.to_string()
                } else {
                    "-".to_owned()
                };
                (i, o, u)
            }
            Err(_) => ("?".to_owned(), "?".to_owned(), "?".to_owned()),
        };
        let mut row = vec![
            pr_cell,
            task_cell,
            status_cell,
            view.turns.len().to_string(),
            input_cell,
            output_cell,
        ];
        if show_unknown {
            row.push(unknown_cell);
        }
        row.push(view.review_rounds.unwrap_or(0).to_string());
        row.push(view.escaped.unwrap_or(0).to_string());
        row.push(landed_cell);
        rows.push(row);
    }
    render_rows(&rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::{Runtime, UsageBucket};

    fn record_with(windows: &[&str], observed_at: &str) -> UsageRecord {
        UsageRecord {
            profile: None,
            runtime: Runtime::Claude,
            account: "0123456789ab".into(),
            label: None,
            host: "build-1".into(),
            plan: None,
            observed_at: observed_at.into(),
            collected_at: observed_at.into(),
            source_age_s: 0,
            buckets: windows
                .iter()
                .map(|w| UsageBucket {
                    scope: "all".into(),
                    window: (*w).into(),
                    used_pct: 10.0,
                    resets_at: None,
                })
                .collect(),
            exhaustion: vec![],
            limit_reached: None,
            unparsed: Vec::new(),
            replaced_by: None,
            forecast: vec![],
            operator: None,
            place: 1,
            login: None,
            user: None,
        }
    }

    #[test]
    fn show_table() {
        let now = parse_stamp("20261127T180000Z").unwrap();
        let r = UsageRecord {
            profile: None,
            runtime: Runtime::Codex,
            account: "0123456789ab".into(),
            label: Some("team".into()),
            host: "build-1".into(),
            plan: Some("pro".into()),
            observed_at: "20261127T171650Z".into(),
            collected_at: "20261127T180000Z".into(),
            source_age_s: 2590,
            buckets: vec![
                UsageBucket {
                    scope: "all".into(),
                    window: "5h".into(),
                    used_pct: 41.5,
                    resets_at: Some("20261127T193000Z".into()),
                },
                UsageBucket {
                    scope: "all".into(),
                    window: "week".into(),
                    used_pct: 7.0,
                    resets_at: None,
                },
            ],
            exhaustion: vec![],
            limit_reached: Some("primary".into()),
            unparsed: vec!["odd line".into()],
            replaced_by: None,
            forecast: vec![],
            operator: None,
            place: 1,
            login: None,
            user: None,
        };
        let mut empty = r.clone();
        empty.runtime = Runtime::Agy;
        empty.label = None;
        empty.plan = None;
        empty.buckets.clear();
        empty.limit_reached = None;
        empty.unparsed.clear();
        empty.observed_at = "20261125T180000Z".into();
        assert_eq!(
            table(&[r, empty], now),
            "\
RUNTIME  ACCOUNT       LABEL  HOST     PLAN  SCOPE  WINDOW  USED  RESET  AGE
codex    0123456789ab  team   build-1  pro   all    5h      42%   1.5h   43m
codex    0123456789ab  team   build-1  pro   all    week    7%    -      43m
agy      0123456789ab  -      build-1  -     -      -       -     -      2d
codex.0123456789ab: limit reached: primary
codex.0123456789ab: if it is not spent: `hgl-ai usage override rewrite codex.0123456789ab \
--bucket SCOPE WINDOW USED_PCT RESETS_AT --reason REASON`
codex.0123456789ab: unparsed: odd line
"
        );
        assert_eq!(hours_to(Some("20261127T173000Z"), now), Some(-0.5));
        assert_eq!(hours_to(None, now), None);
    }

    #[test]
    fn a_reset_just_passed() {
        let now = parse_stamp("20261127T180000Z").unwrap();
        assert_eq!(reset_cell(Some("20261127T175900Z"), now), "passed");
        assert_eq!(reset_cell(Some("20261127T180000Z"), now), "passed");
        assert_eq!(reset_cell(Some("20261127T180300Z"), now), "0.1h");
        assert_eq!(reset_cell(None, now), "-");
        let h = hours_to(Some("20261127T175900Z"), now).unwrap();
        assert!(h.is_sign_negative() && h < 0.0, "{h}");
    }

    #[test]
    fn window_lengths() {
        for (w, m) in [
            ("5h", Some(300)),
            ("week", Some(10_080)),
            ("month", Some(43_200)),
            ("90m", Some(90)),
            ("2d", Some(2_880)),
            ("", None),
            ("m", None),
            ("fast", None),
            ("5x", None),
        ] {
            assert_eq!(window_minutes(w), m, "{w:?}");
        }
    }

    #[test]
    fn stale_records() {
        let now = parse_stamp("20261206T120000Z").unwrap();
        let fresh = record_with(&["5h", "week"], "20261206T100000Z");
        assert_eq!(stale(&fresh, now), None);
        let old = record_with(&["5h", "week"], "20261206T060000Z");
        assert_eq!(stale(&old, now), Some(Stale::NotSeen));
        assert_eq!(stale(&record_with(&["5h"], "20261206T070000Z"), now), None);
        assert_eq!(
            stale(&record_with(&["week"], "20261201T000000Z"), now),
            None
        );
        assert_eq!(
            stale(&record_with(&["week"], "20261120T000000Z"), now),
            Some(Stale::NotSeen)
        );
        assert_eq!(stale(&record_with(&[], "20250101T000000Z"), now), None);
        assert_eq!(stale(&record_with(&["odd"], "20250101T000000Z"), now), None);
        let mut replaced = fresh;
        replaced.replaced_by = Some("ba9876543210".into());
        assert_eq!(
            stale(&replaced, now),
            Some(Stale::Replaced("ba9876543210".into()))
        );
        assert_eq!(Stale::Replaced(String::new()).word(), "replaced");
        assert_eq!(Stale::NotSeen.word(), "not seen");
    }

    #[test]
    fn show_table_names_stale_states_only_when_there_are_any() {
        let now = parse_stamp("20261206T120000Z").unwrap();
        let fresh = record_with(&["5h"], "20261206T115000Z");
        assert!(!table(std::slice::from_ref(&fresh), now).contains("STATE"));
        let mut replaced = record_with(&["5h"], "20261206T115000Z");
        replaced.account = "ba9876543210".into();
        replaced.replaced_by = Some("0123456789ab".into());
        let unseen = record_with(&["5h"], "20261201T000000Z");
        let out = table(&[fresh, replaced, unseen], now);
        let states: Vec<&str> = out
            .lines()
            .take(4)
            .map(|l| l.split_whitespace().last().unwrap())
            .collect();
        assert_eq!(states, ["STATE", "-", "replaced", "seen"], "{out}");
        assert!(out.contains("not seen"), "{out}");
    }

    #[test]
    fn seats_table_summary_and_days() {
        let now = parse_stamp("20261223T170000Z").unwrap();
        let deputy: SeatSummary = serde_json::from_value(serde_json::json!({
            "seat": "deputy",
            "turns": 9,
            "outcomes": {"clean": 8, "cannot-start": 1},
            "input_tokens": 310_000_000,
            "output_tokens": 9_100_000,
            "last": {
                "id": "20261223T160000Z-host-a-deputy-1-1",
                "seat": "deputy",
                "outcome": "clean"
            },
            "days": [
                {
                    "day": "2026-12-24",
                    "for": "said",
                    "model": "claude-opus-5-5",
                    "turns": 3,
                    "cost": {
                        "input_tokens": 410_000,
                        "output_tokens": 9_200,
                        "cost": 1.84,
                        "currency": "USD"
                    }
                },
                {
                    "day": "2026-12-24",
                    "for": "wake",
                    "turns": 1,
                    "unknown": 1
                }
            ]
        }))
        .unwrap();
        let summary = seats_table(std::slice::from_ref(&deputy), now, false);
        assert_eq!(
            summary,
            "\
SEAT    TURNS  INPUT      OUTPUT   DAYS_COST                       OUTCOME  LAST              AGE
deputy  9      310000000  9100000  1.84 USD (partial, 2026-12-24)  clean    20261223T160000Z  60m
"
        );
        let detailed = seats_table(std::slice::from_ref(&deputy), now, true);
        assert_eq!(
            detailed,
            "\
SEAT    TURNS  INPUT      OUTPUT   DAYS_COST                       OUTCOME  LAST              AGE
deputy  9      310000000  9100000  1.84 USD (partial, 2026-12-24)  clean    20261223T160000Z  60m

DAY         FOR   MODEL            TURNS  INPUT   OUTPUT  COST      UNKNOWN
2026-12-24  said  claude-opus-5-5  3      410000  9200    1.84 USD  -
2026-12-24  wake  -                1      -       -       -         1
"
        );

        // Complete days coverage omits "partial"; missing turns/outcomes stays "-".
        let complete: SeatSummary = serde_json::from_value(serde_json::json!({
            "seat": "full",
            "turns": 2,
            "input_tokens": 1000,
            "output_tokens": 200,
            "days": [{
                "day": "2026-12-24",
                "for": "said",
                "turns": 2,
                "cost": {
                    "input_tokens": 1000,
                    "output_tokens": 200,
                    "cost": 0.5,
                    "currency": "USD"
                }
            }]
        }))
        .unwrap();
        let sparse: SeatSummary = serde_json::from_value(serde_json::json!({
            "seat": "empty"
        }))
        .unwrap();
        let pair = seats_table(&[complete, sparse], now, false);
        assert_eq!(
            pair,
            "\
SEAT   TURNS  INPUT  OUTPUT  DAYS_COST              OUTCOME  LAST        AGE
full   2      1000   200     0.50 USD (2026-12-24)  -        2026-12-24  -
empty  -      -      -       -                      -        -           -
"
        );
    }

    #[test]
    fn task_table_renders_workers_bindings_control_and_total() {
        let fig = |input: u64, output: u64, cost: f64| {
            serde_json::json!({
                "input_tokens": input,
                "output_tokens": output,
                "cost": cost,
                "currency": "USD"
            })
        };
        let stmt: TaskStatementView = serde_json::from_value(serde_json::json!({
            "cost": fig(231_100, 30_400, 5.51),
            "workers": [
                {
                    "worker": {"role": "impl"},
                    "cost": fig(182_000, 24_100, 4.82),
                    "bindings": [
                        {
                            "number": 1,
                            "host": "host-a",
                            "account": "claude-a",
                            "model": "claude-opus-5-5",
                            "cost": fig(120_000, 16_000, 3.2)
                        },
                        {
                            "number": 2,
                            "host": "host-a",
                            "account": "claude-b",
                            "model": "claude-opus-5-5",
                            "cost": fig(62_000, 8_100, 1.62)
                        }
                    ]
                },
                {
                    "worker": {"role": "review-final"},
                    "cost": fig(40_100, 5_100, 0.49),
                    "bindings": [
                        {
                            "number": 1,
                            "host": "host-b",
                            "account": "codex-b",
                            "model": "gpt-6.2-sol",
                            "cost": fig(40_100, 5_100, 0.49)
                        }
                    ]
                }
            ],
            "control": [
                {
                    "seat": {"name": "designer"},
                    "cost": fig(9_000, 1_200, 0.2)
                }
            ]
        }))
        .unwrap();
        assert_eq!(
            task_table(&stmt),
            "\
ROLE              BINDING  HOST    ACCOUNT   MODEL            INPUT   OUTPUT  COST
impl              1        host-a  claude-a  claude-opus-5-5  120000  16000   3.20 USD
impl              2        host-a  claude-b  claude-opus-5-5  62000   8100    1.62 USD
impl              total    -       -         -                182000  24100   4.82 USD
review-final      1        host-b  codex-b   gpt-6.2-sol      40100   5100    0.49 USD
control:designer  -        -       -         -                9000    1200    0.20 USD
total             -        -       -         -                231100  30400   5.51 USD
"
        );
    }

    #[test]
    fn pr_cost_summary_renders_open_landed_and_empty() {
        let open: PrCostView = serde_json::from_value(serde_json::json!({
            "repo": "hgl-ai",
            "pr": 2410,
            "task": { "repo": "hgl-ai", "issue": 2385 },
            "turns": [
                {
                    "id": "20261218T163400Z-impl-1-1",
                    "seat": "impl-1",
                    "role": "implementor",
                    "model": "claude-opus-5-5",
                    "outcome": "clean",
                    "input_tokens": 1_800_000,
                    "output_tokens": 95_000
                },
                {
                    "id": "20261218T170000Z-impl-1-2",
                    "seat": "impl-1",
                    "role": "implementor",
                    "model": "claude-opus-5-5",
                    "outcome": "clean",
                    "input_tokens": 200_000,
                    "output_tokens": 5_000
                },
                {
                    "id": "20261218T190000Z-rev-1-1",
                    "seat": "rev-1",
                    "role": "reviewer",
                    "outcome": "clean",
                    "input_tokens": null,
                    "output_tokens": null
                }
            ],
            "review_rounds": 1,
            "folded": { "place": 88_800, "id": "evt-1" }
        }))
        .unwrap();
        assert_eq!(
            pr_cost_summary(&open),
            "\
PR:            hgl-ai#2410
Task:          hgl-ai#2385
Status:        not landed
Review rounds: 1
Escaped:       0
Turns:         3
Tokens:        2000000 in, 100000 out (1 unknown)

ROLE         MODEL            TURNS  INPUT    OUTPUT  UNKNOWN
implementor  claude-opus-5-5  2      2000000  100000  -
reviewer     -                1      -        -       1
total        -                3      2000000  100000  1
"
        );

        let landed: PrCostView = serde_json::from_value(serde_json::json!({
            "repo": "demo",
            "pr": 12,
            "turns": [
                {
                    "id": "20261218T163400Z-impl-1-1",
                    "seat": "impl-1",
                    "role": "implementor",
                    "model": "gpt-6.2-sol",
                    "outcome": "clean",
                    "input_tokens": 50_000,
                    "output_tokens": 3_000
                }
            ],
            "review_rounds": 2,
            "escaped": 1,
            "landed": {
                "merge_commit": "0123456789abcdef0123456789abcdef01234567",
                "at": "20261224T120000Z"
            },
            "folded": { "place": 90_000, "id": "evt-2" }
        }))
        .unwrap();
        assert_eq!(
            pr_cost_summary(&landed),
            "\
PR:            demo#12
Status:        landed (20261224T120000Z, 0123456789abcdef0123456789abcdef01234567)
Review rounds: 2
Escaped:       1
Turns:         1
Tokens:        50000 in, 3000 out

ROLE         MODEL        TURNS  INPUT  OUTPUT
implementor  gpt-6.2-sol  1      50000  3000
total        -            1      50000  3000
"
        );

        let empty: PrCostView = serde_json::from_value(serde_json::json!({
            "repo": "demo",
            "pr": 13,
            "turns": [],
            "landed": {
                "merge_commit": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
            },
            "folded": { "place": 91_000, "id": "evt-3" }
        }))
        .unwrap();
        assert_eq!(
            pr_cost_summary(&empty),
            "\
PR:            demo#13
Status:        landed (aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa)
Review rounds: 0
Escaped:       0
Turns:         0
Tokens:        0 in, 0 out
"
        );
    }

    #[test]
    fn pr_costs_table_renders_rows_and_optional_unknown_column() {
        let landed: PrCostView = serde_json::from_value(serde_json::json!({
            "repo": "demo",
            "pr": 12,
            "task": { "repo": "demo", "issue": 4 },
            "turns": [{
                "id": "20261218T163400Z-impl-1-1",
                "seat": "impl-1",
                "role": "implementor",
                "outcome": "clean",
                "input_tokens": 50_000,
                "output_tokens": 3_000
            }],
            "review_rounds": 2,
            "escaped": 1,
            "landed": {
                "merge_commit": "0123456789abcdef0123456789abcdef01234567",
                "at": "20261224T120000Z"
            },
            "folded": { "place": 90_000, "id": "evt-2" }
        }))
        .unwrap();
        assert_eq!(
            pr_costs_table(std::slice::from_ref(&landed)),
            "\
PR       TASK    STATUS  TURNS  INPUT  OUTPUT  REVIEWS  ESCAPED  LANDED
demo#12  demo#4  landed  1      50000  3000    2        1        20261224T120000Z
"
        );

        let landed_no_at: PrCostView = serde_json::from_value(serde_json::json!({
            "repo": "hgl-ai",
            "pr": 2410,
            "turns": [{
                "id": "20261218T190000Z-rev-1-1",
                "seat": "rev-1",
                "role": "reviewer",
                "outcome": "clean",
                "input_tokens": null,
                "output_tokens": null
            }],
            "landed": {
                "merge_commit": "abcdef0123456789abcdef0123456789abcdef01"
            },
            "folded": { "place": 88_800, "id": "evt-1" }
        }))
        .unwrap();
        let unlanded: PrCostView = serde_json::from_value(serde_json::json!({
            "repo": "demo",
            "pr": 15,
            "turns": [],
            "folded": { "place": 88_000, "id": "evt-0" }
        }))
        .unwrap();
        assert_eq!(
            pr_costs_table(&[landed, landed_no_at, unlanded]),
            "\
PR           TASK    STATUS      TURNS  INPUT  OUTPUT  UNKNOWN  REVIEWS  ESCAPED  LANDED
demo#12      demo#4  landed      1      50000  3000    -        2        1        20261224T120000Z
hgl-ai#2410  -       landed      1      -      -       1        0        0        abcdef012345
demo#15      -       not landed  0      0      0       -        0        0        -
"
        );
    }

    #[test]
    fn pr_cost_summary_keeps_distinct_models_with_control_chars_separate() {
        let view: PrCostView = serde_json::from_value(serde_json::json!({
            "repo": "demo",
            "pr": 20,
            "turns": [
                {
                    "id": "20261218T163400Z-impl-1-1",
                    "seat": "impl-1",
                    "role": "implementor",
                    "model": "a\tb",
                    "outcome": "clean",
                    "input_tokens": 1_000,
                    "output_tokens": 100
                },
                {
                    "id": "20261218T163500Z-impl-1-2",
                    "seat": "impl-1",
                    "role": "implementor",
                    "model": "a?b",
                    "outcome": "clean",
                    "input_tokens": 2_000,
                    "output_tokens": 200
                },
                {
                    "id": "20261218T163600Z-impl-1-3",
                    "seat": "impl-1",
                    "role": "implementor",
                    "model": "a\\tb",
                    "outcome": "clean",
                    "input_tokens": 3_000,
                    "output_tokens": 300
                }
            ],
            "folded": { "place": 95_000, "id": "evt-ctrl" }
        }))
        .unwrap();
        assert_eq!(
            pr_cost_summary(&view),
            "\
PR:            demo#20
Status:        not landed
Review rounds: 0
Escaped:       0
Turns:         3
Tokens:        6000 in, 600 out

ROLE         MODEL  TURNS  INPUT  OUTPUT
implementor  a\\tb   1      1000   100
implementor  a?b    1      2000   200
implementor  a\\\\tb  1      3000   300
total        -      3      6000   600
"
        );
    }
}
