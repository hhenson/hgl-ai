//! Display and staleness helpers moved from v2 `crates/usage/src/lib.rs`.

use hgl_ai_kit::{Time, clock::parse_stamp};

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
    let widths: Vec<usize> = (0..head.len())
        .map(|i| rows.iter().map(|r| r[i].chars().count()).max().unwrap_or(0))
        .collect();
    let mut out = String::new();
    for r in &rows {
        let cells: Vec<String> = r
            .iter()
            .zip(&widths)
            .map(|(c, w)| format!("{c:<w$}"))
            .collect();
        out.push_str(cells.join("  ").trim_end());
        out.push('\n');
    }
    for n in notes {
        out.push_str(&n);
        out.push('\n');
    }
    out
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
}
