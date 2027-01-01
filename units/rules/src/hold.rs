use crate::{
    Seat,
    dispatch_hold::{self, Hold, Holds, check_host},
    redact::{self, single_line},
};
use anyhow::bail;
#[derive(clap::Subcommand)]
pub enum Cmd {
    /// Hold seats: their bridges deliver no notes and start no turns until the hold
    /// clears. A running turn may finish. Prints the hold's id.
    Set {
        /// Only seats served on this host; with no --seat, every seat there.
        #[arg(long, value_name = "HOST")]
        host: Option<String>,
        /// Hold this seat (repeatable). The controller is held only when named.
        #[arg(long = "seat", value_name = "SEAT")]
        seats: Vec<Seat>,
        /// Every seat of the fleet but the controller.
        #[arg(long, conflicts_with_all = ["host", "seats"])]
        all: bool,
        #[arg(long)]
        reason: String,
        /// Who sets it.
        #[arg(
            long,
            value_name = "NAME",
            env = "HGL_AI_SEAT",
            default_value = "operator"
        )]
        by: String,
        #[arg(long)]
        until: Option<String>,
        /// A v3 scope object, e.g. '{"kind":"role","role":"impl"}'.
        #[arg(long, conflicts_with_all=["all","host","seats"])]
        covers: Option<String>,
    },
    /// Clear holds by id, by their exact --host and --seat scope, or all of them. The
    /// notes they kept are delivered.
    Clear {
        /// Who clears it.
        #[arg(
            long,
            value_name = "NAME",
            env = "HGL_AI_SEAT",
            default_value = "operator"
        )]
        by: String,
        #[arg(long, default_value = "hold cleared")]
        reason: String,
        #[arg(value_name = "ID")]
        ids: Vec<u64>,
        #[arg(long, value_name = "HOST", conflicts_with = "ids")]
        host: Option<String>,
        #[arg(long = "seat", value_name = "SEAT", conflicts_with = "ids")]
        seats: Vec<Seat>,
        #[arg(long, conflicts_with_all = ["ids", "host", "seats"])]
        all: bool,
    },
    /// List the holds in force.
    List {
        /// Only holds scoped to or covering this host.
        #[arg(long, value_name = "HOST")]
        host: Option<String>,
        /// Only holds naming this seat (control or written worker/topic name).
        #[arg(long, value_name = "SEAT", value_parser = parse_seat_filter)]
        seat: Option<String>,
        /// Only holds whose `covers` scope targets this role.
        #[arg(long, value_name = "ROLE")]
        role: Option<String>,
        /// Exclude holds whose `until` timestamp has passed.
        #[arg(long)]
        active: bool,
        /// Print only the count of matching holds.
        #[arg(long)]
        count: bool,
    },
}

const TABLE_MAX_SCOPE: usize = 96;
const TABLE_MAX_UNTIL: usize = 32;
const TABLE_MAX_BY: usize = dispatch_hold::MAX_BY;
const TABLE_MAX_REASON: usize = 80;

/// Unicode EastAsianWidth `W` and `F` ranges (Unicode 17.0.0).
const WIDE_RANGES: &[(u32, u32)] = &[
    (0x1100, 0x115F),
    (0x231A, 0x231B),
    (0x2329, 0x232A),
    (0x23E9, 0x23EC),
    (0x23F0, 0x23F0),
    (0x23F3, 0x23F3),
    (0x25FD, 0x25FE),
    (0x2614, 0x2615),
    (0x2630, 0x2637),
    (0x2648, 0x2653),
    (0x267F, 0x267F),
    (0x268A, 0x268F),
    (0x2693, 0x2693),
    (0x26A1, 0x26A1),
    (0x26AA, 0x26AB),
    (0x26BD, 0x26BE),
    (0x26C4, 0x26C5),
    (0x26CE, 0x26CE),
    (0x26D4, 0x26D4),
    (0x26EA, 0x26EA),
    (0x26F2, 0x26F3),
    (0x26F5, 0x26F5),
    (0x26FA, 0x26FA),
    (0x26FD, 0x26FD),
    (0x2705, 0x2705),
    (0x270A, 0x270B),
    (0x2728, 0x2728),
    (0x274C, 0x274C),
    (0x274E, 0x274E),
    (0x2753, 0x2755),
    (0x2757, 0x2757),
    (0x2795, 0x2797),
    (0x27B0, 0x27B0),
    (0x27BF, 0x27BF),
    (0x2B1B, 0x2B1C),
    (0x2B50, 0x2B50),
    (0x2B55, 0x2B55),
    (0x2E80, 0x2E99),
    (0x2E9B, 0x2EF3),
    (0x2F00, 0x2FD5),
    (0x2FF0, 0x303E),
    (0x3041, 0x3096),
    (0x3099, 0x30FF),
    (0x3105, 0x312F),
    (0x3131, 0x318E),
    (0x3190, 0x31E5),
    (0x31EF, 0x321E),
    (0x3220, 0x3247),
    (0x3250, 0xA48C),
    (0xA490, 0xA4C6),
    (0xA960, 0xA97C),
    (0xAC00, 0xD7A3),
    (0xF900, 0xFAFF),
    (0xFE10, 0xFE19),
    (0xFE30, 0xFE52),
    (0xFE54, 0xFE66),
    (0xFE68, 0xFE6B),
    (0xFF01, 0xFF60),
    (0xFFE0, 0xFFE6),
    (0x16FE0, 0x16FE4),
    (0x16FF0, 0x16FF1),
    (0x17000, 0x187F7),
    (0x18800, 0x18CD5),
    (0x18CFF, 0x18D08),
    (0x1AFF0, 0x1AFF3),
    (0x1AFF5, 0x1AFFB),
    (0x1AFFD, 0x1AFFE),
    (0x1B000, 0x1B122),
    (0x1B132, 0x1B132),
    (0x1B150, 0x1B152),
    (0x1B155, 0x1B155),
    (0x1B164, 0x1B167),
    (0x1B170, 0x1B2FB),
    (0x1D300, 0x1D356),
    (0x1D360, 0x1D376),
    (0x1F004, 0x1F004),
    (0x1F0CF, 0x1F0CF),
    (0x1F18E, 0x1F18E),
    (0x1F191, 0x1F19A),
    (0x1F200, 0x1F202),
    (0x1F210, 0x1F23B),
    (0x1F240, 0x1F248),
    (0x1F250, 0x1F251),
    (0x1F260, 0x1F265),
    (0x1F300, 0x1F320),
    (0x1F32D, 0x1F335),
    (0x1F337, 0x1F37C),
    (0x1F37E, 0x1F393),
    (0x1F3A0, 0x1F3CA),
    (0x1F3CF, 0x1F3D3),
    (0x1F3E0, 0x1F3F0),
    (0x1F3F4, 0x1F3F4),
    (0x1F3F8, 0x1F43E),
    (0x1F440, 0x1F440),
    (0x1F442, 0x1F4FC),
    (0x1F4FF, 0x1F53D),
    (0x1F54B, 0x1F54E),
    (0x1F550, 0x1F567),
    (0x1F57A, 0x1F57A),
    (0x1F595, 0x1F596),
    (0x1F5A4, 0x1F5A4),
    (0x1F5FB, 0x1F64F),
    (0x1F680, 0x1F6C5),
    (0x1F6CC, 0x1F6CC),
    (0x1F6D0, 0x1F6D2),
    (0x1F6D5, 0x1F6D8),
    (0x1F6DC, 0x1F6DF),
    (0x1F6EB, 0x1F6EC),
    (0x1F6F4, 0x1F6FC),
    (0x1F7E0, 0x1F7EB),
    (0x1F7F0, 0x1F7F0),
    (0x1F90C, 0x1F93A),
    (0x1F93C, 0x1F945),
    (0x1F947, 0x1F9FF),
    (0x1FA70, 0x1FA7C),
    (0x1FA80, 0x1FA8A),
    (0x1FA8E, 0x1FAC6),
    (0x1FAC8, 0x1FAC8),
    (0x1FACD, 0x1FADC),
    (0x1FADF, 0x1FAEA),
    (0x1FAEF, 0x1FAF8),
    (0x20000, 0x2FFFD),
    (0x30000, 0x3FFFD),
];

/// Terminal column width of one already-escaped cell character (`\p{C}`, `\p{M}`,
/// and non-space `\p{Z}` are escaped to ASCII by `redact`).
fn char_width(c: char) -> usize {
    if c.is_ascii() {
        return 1;
    }
    let u = c as u32;
    let wide = WIDE_RANGES
        .binary_search_by(|&(lo, hi)| {
            if u < lo {
                std::cmp::Ordering::Greater
            } else if u > hi {
                std::cmp::Ordering::Less
            } else {
                std::cmp::Ordering::Equal
            }
        })
        .is_ok();
    if wide { 2 } else { 1 }
}

fn display_width(s: &str) -> usize {
    s.chars().map(char_width).sum()
}

fn pad_cell(s: &str, width: usize) -> String {
    let pad = " ".repeat(width.saturating_sub(display_width(s)));
    format!("{s}{pad}")
}

fn parse_seat_filter(s: &str) -> Result<String, String> {
    check_seat_filter(s)?;
    Ok(s.to_owned())
}

/// A seat filter accepts a control seat name (`hub::is_seat`) or a valid written
/// worker/topic seat name (`{role|name}-{repo}#{issue}`).
fn check_seat_filter(s: &str) -> Result<(), String> {
    if hub::is_seat(s) {
        return Ok(());
    }
    if let Some((lhs, issue_str)) = s.split_once('#')
        && !issue_str.starts_with(['0', '+'])
        && let Ok(issue) = issue_str.parse::<u64>()
        && issue > 0
    {
        for (i, _) in lhs.match_indices('-') {
            let head = &lhs[..i];
            let repo = &lhs[i + 1..];
            let worker = hub::Seat::Worker {
                role: head.into(),
                repo: repo.into(),
                issue,
            };
            let topic = hub::Seat::Topic {
                name: head.into(),
                repo: repo.into(),
                issue,
            };
            if worker.check().is_ok() || topic.check().is_ok() {
                return Ok(());
            }
        }
    }
    Err(format!("invalid seat {s:?}"))
}

/// A role name as `doc.rules.v2` allows it in `covers.role`: `^[a-z][a-z0-9-]{0,31}$`.
fn check_role(r: &str) -> Result<(), String> {
    let mut chars = r.chars();
    let ok = !r.is_empty()
        && r.len() <= 32
        && chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
    if ok {
        Ok(())
    } else {
        Err(format!("role {r:?}: use [a-z][a-z0-9-], at most 32"))
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
struct ListFilter {
    host: Option<String>,
    seat: Option<String>,
    role: Option<String>,
    active: bool,
}

impl ListFilter {
    fn new(
        host: Option<String>,
        seat: Option<String>,
        role: Option<String>,
        active: bool,
    ) -> anyhow::Result<Self> {
        if let Some(h) = &host {
            check_host(h).map_err(anyhow::Error::msg)?;
        }
        if let Some(s) = &seat {
            check_seat_filter(s).map_err(anyhow::Error::msg)?;
        }
        if let Some(r) = &role {
            check_role(r).map_err(anyhow::Error::msg)?;
        }
        Ok(Self {
            host,
            seat,
            role,
            active,
        })
    }

    fn is_filtered(&self) -> bool {
        self.host.is_some() || self.seat.is_some() || self.role.is_some() || self.active
    }

    fn matches(&self, hold: &Hold, now: Time) -> bool {
        self.host.as_deref().is_none_or(|h| matches_host(hold, h))
            && self.seat.as_deref().is_none_or(|s| matches_seat(hold, s))
            && self.role.as_deref().is_none_or(|r| matches_role(hold, r))
            && (!self.active || is_active(hold, now))
    }
}

fn matches_host(hold: &Hold, host: &str) -> bool {
    let restart = hold.restart == Some(true);
    if !restart && let Some(scope) = &hold.covers {
        return match scope["kind"].as_str() {
            Some("fleet") => true,
            Some("host") => scope["host"] == host,
            _ => false,
        };
    }
    hold.host.as_deref().is_none_or(|h| h == host)
}

fn matches_seat(hold: &Hold, seat: &str) -> bool {
    let restart = hold.restart == Some(true);
    if !restart && let Some(scope) = &hold.covers {
        return scope["kind"] == "seat"
            && serde_json::from_value::<hub::Seat>(scope["seat"].clone())
                .is_ok_and(|s| s.written() == seat);
    }
    hold.seats.iter().any(|s| s.as_str() == seat)
}

fn matches_role(hold: &Hold, role: &str) -> bool {
    hold.restart != Some(true)
        && hold
            .covers
            .as_ref()
            .is_some_and(|scope| scope["kind"] == "role" && scope["role"] == role)
}

fn is_active(hold: &Hold, now: Time) -> bool {
    match hold.until.as_deref() {
        None => true,
        Some(until) => match parse_stamp(until) {
            Some(t) => t > now,
            None => until > utc_stamp(now).as_str(),
        },
    }
}

fn filter_holds(holds: &[Hold], filter: &ListFilter, now: Time) -> Vec<Hold> {
    holds
        .iter()
        .filter(|h| filter.matches(h, now))
        .cloned()
        .collect()
}

fn bound_str(mut s: String, max_bytes: usize) -> String {
    if s.len() > max_bytes {
        let suffix = if max_bytes >= 3 { "…" } else { "" };
        let mut end = max_bytes - suffix.len();
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        s.truncate(end);
        s.push_str(suffix);
    }
    s
}

fn scope_cell(hold: &Hold) -> String {
    let restart = hold.restart == Some(true);
    if !restart && let Some(covers) = &hold.covers {
        let raw = match covers["kind"].as_str() {
            Some("fleet") => Some("fleet".to_owned()),
            Some("host") => covers["host"].as_str().map(|h| format!("host {h}")),
            Some("account") => covers["account"].as_str().map(|a| format!("account {a}")),
            Some("role") => covers["role"].as_str().map(|r| format!("role {r}")),
            Some("task") => covers["task"]["repo"]
                .as_str()
                .zip(covers["task"]["issue"].as_u64())
                .map(|(repo, issue)| format!("task {repo}#{issue}")),
            Some("seat") => serde_json::from_value::<hub::Seat>(covers["seat"].clone())
                .ok()
                .map(|s| format!("seat {}", s.written())),
            _ => None,
        };
        if let Some(text) = raw {
            return single_line(&text, TABLE_MAX_SCOPE);
        }
        let redacted = redact::value(covers);
        let raw = serde_json::to_string(&redacted).unwrap_or_default();
        return bound_str(redact::escape_unplain(&raw), TABLE_MAX_SCOPE);
    }
    let scope = match (&hold.host, hold.seats.is_empty(), restart) {
        (None, true, true) => "every seat (restart, including controller and deputy)".to_owned(),
        (Some(h), true, true) => {
            format!("every seat on {h} (restart, including controller and deputy)")
        }
        (None, true, false) => "every seat (except controller and deputy)".to_owned(),
        (Some(h), true, false) => format!("every seat on {h} (except controller and deputy)"),
        (h, false, _) => {
            let names: Vec<&str> = hold.seats.iter().map(Seat::as_str).collect();
            let mut s = format!("seats {}", names.join(" "));
            if let Some(h) = h {
                s.push_str(&format!(" on {h}"));
            }
            if restart {
                s.push_str(" (restart)");
            }
            s
        }
    };
    single_line(&scope, TABLE_MAX_SCOPE)
}

fn format_row<S: AsRef<str>>(cells: &[S; 5], widths: &[usize; 4]) -> String {
    let [c0, c1, c2, c3, c4] = cells.each_ref().map(AsRef::as_ref);
    let [w0, w1, w2, w3] = *widths;
    let p0 = pad_cell(c0, w0);
    let p1 = pad_cell(c1, w1);
    let p2 = pad_cell(c2, w2);
    let p3 = pad_cell(c3, w3);
    format!("{p0}  {p1}  {p2}  {p3}  {c4}")
}

fn format_table(holds: &[Hold], filtered: bool) -> String {
    if holds.is_empty() {
        if filtered {
            return "no matching dispatch hold".into();
        }
        return "no dispatch hold".into();
    }
    let header = ["ID", "SCOPE", "UNTIL", "BY", "REASON"];
    let rows: Vec<[String; 5]> = holds
        .iter()
        .map(|h| {
            let until = match h.until.as_deref() {
                Some(u) => single_line(u, TABLE_MAX_UNTIL),
                None => "-".to_owned(),
            };
            [
                format!("#{}", h.id),
                scope_cell(h),
                until,
                single_line(&h.by, TABLE_MAX_BY),
                single_line(&h.reason, TABLE_MAX_REASON),
            ]
        })
        .collect();
    let mut widths = std::array::from_fn(|i| display_width(header[i]));
    for row in &rows {
        for (w, cell) in widths.iter_mut().zip(row) {
            *w = (*w).max(display_width(cell));
        }
    }
    let mut out = Vec::with_capacity(rows.len() + 1);
    out.push(format_row(&header, &widths));
    for row in &rows {
        out.push(format_row(row, &widths));
    }
    out.join("\n")
}

/// Which holds a clear removes.
#[derive(Debug, PartialEq, Eq)]
enum Pick {
    All,
    Ids(Vec<u64>),
    Scope(Option<String>, Vec<Seat>),
}

/// The reason and the actor of a change, each on one bounded line.
fn attribution(reason: &str, by: &str) -> anyhow::Result<(String, String)> {
    let reason = reason.trim();
    if reason.is_empty() {
        bail!("--reason is empty");
    }
    let by = by.trim();
    if by.is_empty() {
        bail!("--by is empty");
    }
    Ok((
        single_line(reason, dispatch_hold::MAX_REASON),
        single_line(by, dispatch_hold::MAX_BY),
    ))
}

fn hold_of(
    host: Option<String>,
    seats: Vec<Seat>,
    all: bool,
    reason: &str,
    by: &str,
) -> anyhow::Result<Hold> {
    if !all && host.is_none() && seats.is_empty() {
        bail!("name the seats to hold: --host, --seat or --all");
    }
    if let Some(h) = &host {
        check_host(h).map_err(anyhow::Error::msg)?;
    }
    let (reason, by) = attribution(reason, by)?;
    let mut seats = seats;
    seats.sort();
    seats.dedup();
    Ok(Hold {
        id: 0,
        host,
        seats,
        reason,
        by,
        at: String::new(),
        until: None,
        restart: None,
        covers: None,
        extra: Default::default(),
    })
}

fn pick_of(
    ids: Vec<u64>,
    host: Option<String>,
    seats: Vec<Seat>,
    all: bool,
) -> anyhow::Result<Pick> {
    if all {
        return Ok(Pick::All);
    }
    if !ids.is_empty() {
        return Ok(Pick::Ids(ids));
    }
    if host.is_none() && seats.is_empty() {
        bail!("name the holds to clear: their ids, --host and --seat, or --all");
    }
    if let Some(h) = &host {
        check_host(h).map_err(anyhow::Error::msg)?;
    }
    Ok(Pick::Scope(host, seats))
}

/// The holds that `pick` names; an id or scope that matches nothing is an error.
fn select(holds: &Holds, pick: &Pick) -> anyhow::Result<Vec<Hold>> {
    let of = |want: &dyn Fn(&Hold) -> bool| -> Vec<Hold> {
        holds.holds.iter().filter(|h| want(h)).cloned().collect()
    };
    Ok(match pick {
        Pick::All => holds.holds.clone(),
        Pick::Ids(ids) => {
            if let Some(id) = ids
                .iter()
                .find(|id| !holds.holds.iter().any(|h| h.id == **id))
            {
                bail!("no hold #{id}");
            }
            of(&|h| ids.contains(&h.id))
        }
        Pick::Scope(host, seats) => {
            let found = of(&|h| h.scoped(host.as_deref(), seats));
            if found.is_empty() {
                bail!("no hold has exactly that --host and --seat scope; clear it by id");
            }
            found
        }
    })
}

use crate::{RULES, command::ask, edit, operating};
use anyhow::Context;
use hgl_ai_kit::{
    Doc, Hub, Time,
    clock::{parse_stamp, utc_stamp},
    command::Done,
    hub::{self, Revision},
};
use serde_json::{Value, json};

const BUSY: &str = "rules kept changing, run the command again";

async fn rules(h: &dyn Hub) -> anyhow::Result<Doc> {
    h.doc_get(RULES).await?.context("missing rules")
}

/// The hold `id` as rules recorded it at `revision`: its author can differ from the
/// request's.
async fn stored(h: &dyn Hub, id: u64, revision: &Value) -> anyhow::Result<Hold> {
    let revision = Revision(revision.as_u64().context("missing revision")?);
    let doc = h.doc_get_at(RULES, revision).await?;
    let held = edit::holds(&doc.context("missing rules revision")?.value)?.holds;
    let hold = held.into_iter().find(|h| h.id == id);
    hold.with_context(|| format!("no hold #{id}"))
}

/// Unset `key`. The result names the revision after it, changed or not.
async fn unset(
    h: &dyn Hub,
    key: &str,
    revision: &Value,
    (reason, by): &(String, String),
) -> anyhow::Result<Value> {
    ask(
        h,
        json!({"key":key,"value":null,"if_revision":revision,"by":by,"reason":reason}),
    )
    .await
}

/// Unset one hold; false where another change had already removed it. An id is never
/// given to another hold, so a stale answer needs only its newer revision.
async fn clear_one(
    h: &dyn Hub,
    id: u64,
    revision: &mut Value,
    said: &(String, String),
) -> anyhow::Result<bool> {
    let key = format!("{}.{id}", dispatch_hold::KEY);
    for _ in 0..operating::attempts(h).await? {
        let result = unset(h, &key, revision, said).await?;
        if let Some(stale) = result.get("stale") {
            *revision = stale["current"].clone();
            continue;
        }
        *revision = result["revision"].clone();
        return Ok(result["state"] == "changed");
    }
    bail!(BUSY)
}

/// Clear what `pick` names; returns the holds that this removed. Each named hold has its
/// own unset and so its own event. All of them are one unset of the section.
async fn clear(h: &dyn Hub, pick: &Pick, said: &(String, String)) -> anyhow::Result<Vec<Hold>> {
    if *pick == Pick::All {
        for _ in 0..operating::attempts(h).await? {
            let doc = rules(h).await?;
            let held = select(&edit::holds(&doc.value)?, pick)?;
            let result = unset(h, dispatch_hold::KEY, &json!(doc.revision), said).await?;
            if result.get("stale").is_none() {
                let changed = result["state"] == "changed";
                return Ok(if changed { held } else { vec![] });
            }
        }
        bail!(BUSY)
    }
    let doc = rules(h).await?;
    let mut revision = json!(doc.revision);
    let mut gone: Vec<Hold> = Vec::new();
    for hold in select(&edit::holds(&doc.value)?, pick)? {
        let cleared = clear_one(h, hold.id, &mut revision, said)
            .await
            .with_context(|| {
                let done: Vec<_> = gone.iter().map(|h| format!("#{}", h.id)).collect();
                let done = if done.is_empty() {
                    "none".to_string()
                } else {
                    done.join(" ")
                };
                format!("clearing hold #{} (cleared before it: {done})", hold.id)
            })?;
        if cleared {
            gone.push(hold);
        }
    }
    Ok(gone)
}

fn lines(holds: &[Hold], say: impl Fn(&Hold) -> String, none: &str) -> String {
    if holds.is_empty() {
        return none.into();
    }
    holds.iter().map(say).collect::<Vec<_>>().join("\n")
}

pub async fn run(h: &dyn Hub, cmd: Cmd) -> anyhow::Result<Done> {
    match cmd {
        Cmd::Set {
            host,
            seats,
            all,
            by,
            reason,
            until,
            covers,
        } => {
            let mut hold = hold_of(host, seats, all || covers.is_some(), &reason, &by)?;
            hold.covers = covers.as_deref().map(serde_json::from_str).transpose()?;
            hold.until = until;
            for _ in 0..operating::attempts(h).await? {
                let doc = rules(h).await?;
                let mut hs = edit::holds(&doc.value)?;
                hold.at = utc_stamp(h.clock().now());
                hold.id = hs.add(hold.clone()).map_err(anyhow::Error::msg)?;
                let body = json!({"key":format!("{}.{}", dispatch_hold::KEY, hold.id),"value":hold,
                    "if_revision":doc.revision,"by":hold.by,"reason":hold.reason});
                let result = ask(h, body).await?;
                if result.get("stale").is_none() {
                    let hold = stored(h, hold.id, &result["revision"])
                        .await
                        .with_context(|| format!("hold #{} is set, but not read back", hold.id))?;
                    return Ok(Done::new(json!(hold), format!("held {}", hold.describe())));
                }
            }
            bail!(BUSY)
        }
        Cmd::Clear {
            ids,
            host,
            seats,
            all,
            by,
            reason,
        } => {
            let pick = pick_of(ids, host, seats, all)?;
            let gone = clear(h, &pick, &attribution(&reason, &by)?).await?;
            let text = lines(
                &gone,
                |x| format!("cleared {}", x.describe()),
                "unchanged: no hold to clear",
            );
            Ok(Done::new(json!(gone), text))
        }
        Cmd::List {
            host,
            seat,
            role,
            active,
            count,
        } => {
            let filter = ListFilter::new(host, seat, role, active)?;
            let hs = edit::holds(&rules(h).await?.value)?;
            let holds = filter_holds(&hs.holds, &filter, h.clock().now());
            if count {
                let n = holds.len();
                return Ok(Done::new(json!({"count": n}), n.to_string()));
            }
            let text = format_table(&holds, filter.is_filtered());
            Ok(Done::new(json!({"holds": holds}), text))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seat(s: &str) -> Seat {
        Seat::new(s).unwrap()
    }

    #[test]
    fn a_hold_names_its_seats_and_bounds_its_text() {
        assert!(hold_of(None, vec![], false, "r", "op").is_err());
        assert!(hold_of(Some("Bad.Host".into()), vec![], false, "r", "op").is_err());
        assert!(hold_of(None, vec![seat("w1")], false, "  ", "op").is_err());
        let h = hold_of(
            Some("build-1".into()),
            vec![seat("w2"), seat("w1"), seat("w2")],
            false,
            &format!("cutover\n{}", "x".repeat(500)),
            "controller",
        )
        .unwrap();
        assert_eq!(h.seats, [seat("w1"), seat("w2")]);
        assert!(!h.reason.contains('\n'));
        assert!(
            h.reason.len() <= dispatch_hold::MAX_REASON,
            "{}",
            h.reason.len()
        );
        let all = hold_of(None, vec![], true, "fleet", "op").unwrap();
        assert!(all.host.is_none() && all.seats.is_empty());
    }

    #[test]
    fn a_clear_has_the_actor_and_reason_of_a_set() {
        assert!(attribution(" ", "op").is_err());
        assert!(attribution("r", " ").is_err());
        let (reason, by) = attribution(" done\nnow ", &"y".repeat(99)).unwrap();
        assert!(!reason.contains('\n') && reason.starts_with("done"));
        assert!(by.len() <= dispatch_hold::MAX_BY);
        // The same default and variable. The test does not touch the process's own.
        use clap::Subcommand;
        let cli = Cmd::augment_subcommands(clap::Command::new("hold"));
        let by = |name: &str| {
            let cmd = cli.find_subcommand(name).unwrap();
            let arg = cmd.get_arguments().find(|a| a.get_id() == "by").unwrap();
            (
                arg.get_env().map(|s| s.to_owned()),
                arg.get_default_values().to_vec(),
            )
        };
        assert_eq!(by("set"), by("clear"));
        assert_eq!(by("clear").0, Some("HGL_AI_SEAT".into()));
    }

    #[test]
    fn selects_by_id_scope_or_all() {
        let mut hs = Holds::default();
        for (host, seats) in [(Some("h1"), vec![]), (None, vec![seat("w1"), seat("w2")])] {
            hs.add(hold_of(host.map(String::from), seats, false, "r", "op").unwrap())
                .unwrap();
        }
        hs.add(hold_of(None, vec![], true, "r", "op").unwrap())
            .unwrap();
        let ids =
            |pick: &Pick| -> Vec<u64> { select(&hs, pick).unwrap().iter().map(|h| h.id).collect() };
        assert!(select(&hs, &Pick::Ids(vec![1, 9])).is_err());
        let scope = pick_of(vec![], None, vec![seat("w2"), seat("w1")], false).unwrap();
        assert_eq!(ids(&scope), [2]);
        assert_eq!(ids(&Pick::Ids(vec![3, 1, 3])), [1, 3]);
        assert_eq!(ids(&Pick::All), [1, 2, 3]);
        assert!(select(&Holds::default(), &scope).is_err());
        assert!(select(&Holds::default(), &Pick::All).unwrap().is_empty());
        assert!(pick_of(vec![], None, vec![], false).is_err());
        assert_eq!(pick_of(vec![], None, vec![], true).unwrap(), Pick::All);
    }

    fn mk_hold(host: Option<&str>, seats: &[&str], reason: &str) -> Hold {
        Hold {
            id: 0,
            host: host.map(String::from),
            seats: seats.iter().map(|s| seat(s)).collect(),
            reason: reason.into(),
            by: "op".into(),
            at: "20261218T000000Z".into(),
            until: None,
            restart: None,
            covers: None,
            extra: Default::default(),
        }
    }

    fn covers_hold(covers: Value, reason: &str) -> Hold {
        let mut h = mk_hold(None, &[], reason);
        h.covers = Some(covers);
        h
    }

    fn until_hold(mut h: Hold, until: &str) -> Hold {
        h.until = Some(until.into());
        h
    }

    fn restart_hold(host: &str, reason: &str) -> Hold {
        let mut h = mk_hold(Some(host), &[], reason);
        h.restart = Some(true);
        h.by = "deploy".into();
        h
    }

    async fn list_cmd(h: &dyn Hub, args: &[&str]) -> anyhow::Result<Done> {
        let mut full = vec!["hold".to_owned(), "list".to_owned()];
        full.extend(args.iter().map(|a| (*a).to_owned()));
        crate::command::run(h, &full, None).await
    }

    fn hold_ids(done: &Done) -> Vec<u64> {
        done.value["holds"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| h["id"].as_u64().unwrap())
            .collect()
    }

    #[tokio::test]
    async fn hold_list_filters_by_host_seat_role_and_combinations() {
        let (bus, _) = hub::memory::MemoryHub::scripted();
        let rules_hub = bus.connect("rules");
        let op = bus.connect("operator");

        let host_scope = json!({"kind": "host", "host": "build-1"});
        let role_impl = json!({"kind": "role", "role": "impl"});
        let role_rev = json!({"kind": "role", "role": "review-final"});
        let worker_seat = json!({
            "kind": "seat",
            "seat": {"kind": "worker", "role": "impl", "repo": "hgl-ai", "issue": 7}
        });
        let topic_seat = json!({
            "kind": "seat",
            "seat": {"kind": "topic", "name": "desk", "repo": "hgl-ai", "issue": 7}
        });
        let control_seat = json!({"kind": "seat", "seat": {"kind": "control", "name": "w1"}});
        let task_scope = json!({"kind": "task", "task": {"repo": "hgl-ai", "issue": 7}});
        let acct_scope = json!({"kind": "account", "account": "claude-a"});
        let cases = [
            mk_hold(Some("build-1"), &[], "host 1"),
            mk_hold(Some("build-1"), &["w1"], "h1 w1"),
            mk_hold(None, &["w1", "w2"], "seats only"),
            mk_hold(None, &[], "legacy all"),
            restart_hold("build-2", "reboot"),
            covers_hold(json!({"kind": "fleet"}), "fleet"),
            covers_hold(host_scope, "typed host"),
            covers_hold(role_impl, "pause impl"),
            covers_hold(role_rev, "pause review"),
            covers_hold(control_seat, "typed seat"),
            covers_hold(worker_seat, "worker seat"),
            covers_hold(topic_seat, "topic seat"),
            covers_hold(task_scope, "task hold"),
            covers_hold(acct_scope, "account hold"),
        ];
        let mut hs = Holds::default();
        for h in cases {
            hs.add(h).unwrap();
        }
        let doc = json!({"dispatch_hold": hs});
        rules_hub.doc_create(RULES, doc).await.unwrap();

        let all = list_cmd(&op, &[]).await.unwrap();
        assert_eq!(all.value, json!({"holds": hs.holds}));
        assert_eq!(hold_ids(&all), (1..=14).collect::<Vec<_>>());

        let h1 = list_cmd(&op, &["--host", "build-1"]).await.unwrap();
        assert_eq!(hold_ids(&h1), [1, 2, 3, 4, 6, 7]);

        let h2 = list_cmd(&op, &["--host", "build-2"]).await.unwrap();
        assert_eq!(hold_ids(&h2), [3, 4, 5, 6]);

        let s1 = list_cmd(&op, &["--seat", "w1"]).await.unwrap();
        assert_eq!(hold_ids(&s1), [2, 3, 10]);

        let s2 = list_cmd(&op, &["--seat", "w2"]).await.unwrap();
        assert_eq!(hold_ids(&s2), [3]);

        let args = ["--seat", "impl-hgl-ai#7"];
        let sw = list_cmd(&op, &args).await.unwrap();
        assert_eq!(hold_ids(&sw), [11]);

        let args = ["--seat", "desk-hgl-ai#7"];
        let st = list_cmd(&op, &args).await.unwrap();
        assert_eq!(hold_ids(&st), [12]);

        let r_impl = list_cmd(&op, &["--role", "impl"]).await.unwrap();
        assert_eq!(hold_ids(&r_impl), [8]);

        let args = ["--role", "review-final"];
        let r_rev = list_cmd(&op, &args).await.unwrap();
        assert_eq!(hold_ids(&r_rev), [9]);

        let args = ["--host", "build-1", "--seat", "w1"];
        let combo = list_cmd(&op, &args).await.unwrap();
        assert_eq!(hold_ids(&combo), [2, 3]);
        let expected = json!({"holds": [&hs.holds[1], &hs.holds[2]]});
        assert_eq!(combo.value, expected);

        let args = ["--host", "build-2", "--seat", "w1"];
        let combo_h2 = list_cmd(&op, &args).await.unwrap();
        assert_eq!(hold_ids(&combo_h2), [3]);

        for args in [
            ["--host", "build-2", "--seat", "w3"],
            ["--host", "build-1", "--role", "impl"],
            ["--seat", "w1", "--role", "impl"],
        ] {
            let empty = list_cmd(&op, &args).await.unwrap();
            assert_eq!(empty.value, json!({"holds": []}));
            assert_eq!(empty.text, "no matching dispatch hold");
        }
    }

    #[tokio::test]
    async fn hold_list_active_filter_uses_virtual_clock() {
        let (bus, clock) = hub::memory::MemoryHub::scripted();
        let rules_hub = bus.connect("rules");
        let op = bus.connect("operator");

        // Epoch is 2026-12-18T00:00:00Z.
        let h1 = mk_hold(Some("build-1"), &[], "past");
        let h2 = mk_hold(Some("build-1"), &[], "at now");
        let h3 = mk_hold(Some("build-1"), &[], "one sec left");
        let h4 = mk_hold(None, &[], "no expiry");
        let role_impl = json!({"kind": "role", "role": "impl"});
        let h5 = covers_hold(role_impl, "five min");
        let cases = [
            until_hold(h1, "20261217T235959Z"),
            until_hold(h2, "20261218T000000Z"),
            until_hold(h3, "20261218T000001Z"),
            h4,
            until_hold(h5, "20261218T000500Z"),
        ];
        let mut hs = Holds::default();
        for h in cases {
            hs.add(h).unwrap();
        }
        let doc = json!({"dispatch_hold": hs});
        rules_hub.doc_create(RULES, doc).await.unwrap();

        let all = list_cmd(&op, &[]).await.unwrap();
        assert_eq!(hold_ids(&all), [1, 2, 3, 4, 5]);

        let active = list_cmd(&op, &["--active"]).await.unwrap();
        assert_eq!(hold_ids(&active), [3, 4, 5]);

        let args = ["--host", "build-1", "--active"];
        let h1_active = list_cmd(&op, &args).await.unwrap();
        assert_eq!(hold_ids(&h1_active), [3, 4]);

        clock.advance(chrono::Duration::seconds(1));
        let after_1s = list_cmd(&op, &["--active"]).await.unwrap();
        assert_eq!(hold_ids(&after_1s), [4, 5]);

        let args = ["--role", "impl", "--active"];
        let role_active = list_cmd(&op, &args).await.unwrap();
        assert_eq!(hold_ids(&role_active), [5]);

        clock.advance(chrono::Duration::minutes(5));
        let role_expired = list_cmd(&op, &args).await.unwrap();
        assert_eq!(role_expired.value, json!({"holds": []}));
        assert_eq!(role_expired.text, "no matching dispatch hold");

        let still_active = list_cmd(&op, &["--active"]).await.unwrap();
        assert_eq!(hold_ids(&still_active), [4]);
    }

    #[tokio::test]
    async fn hold_list_empty_and_invalid_inputs() {
        let (bus, _) = hub::memory::MemoryHub::scripted();
        let rules_hub = bus.connect("rules");
        let op = bus.connect("operator");

        // Invalid inputs fail before reading doc.rules.rules.
        let long = "a".repeat(33);
        for bad in ["", "-a", "Bad.Host", long.as_str()] {
            let res = list_cmd(&op, &["--host", bad]).await;
            assert!(res.is_err(), "host {bad:?}");
        }
        for bad in ["", "-w1", "Bad.Seat", long.as_str()] {
            let err = list_cmd(&op, &["--seat", bad]).await.unwrap_err();
            assert!(err.is::<hgl_ai_kit::command::Usage>(), "{bad:?}");
        }
        for bad in [
            "impl-hgl-ai#0",
            "impl-hgl-ai#01",
            "impl-hgl-ai#+1",
            "impl-hgl-ai#abc",
            "impl#7",
            "Bad-hgl-ai#7",
            "impl-.repo#7",
        ] {
            let err = list_cmd(&op, &["--seat", bad]).await.unwrap_err();
            assert!(err.is::<hgl_ai_kit::command::Usage>(), "{bad:?}");
        }
        for bad in ["", "-impl", "1impl", "Impl", "im_pl", long.as_str()] {
            let res = list_cmd(&op, &["--role", bad]).await;
            assert!(res.is_err(), "role {bad:?}");
        }

        rules_hub.doc_create(RULES, json!({})).await.unwrap();
        let empty = list_cmd(&op, &[]).await.unwrap();
        assert_eq!(empty.value, json!({"holds": []}));
        assert_eq!(empty.text, "no dispatch hold");

        let filtered = list_cmd(&op, &["--active"]).await.unwrap();
        assert_eq!(filtered.value, json!({"holds": []}));
        assert_eq!(filtered.text, "no matching dispatch hold");
    }

    #[tokio::test]
    async fn hold_list_table_is_aligned_redacted_and_bounded() {
        let (bus, _) = hub::memory::MemoryHub::scripted();
        let rules_hub = bus.connect("rules");
        let op = bus.connect("operator");

        // Independent Unicode EastAsianWidth expectations (narrow/neutral vs wide).
        for (ch, want) in [
            ('a', 1),
            ('…', 1),
            ('\u{1F321}', 1),
            ('\u{1F336}', 1),
            ('李', 2),
            ('한', 2),
            ('Ａ', 2),
            ('\u{1F300}', 2),
            ('\u{1F680}', 2),
        ] {
            assert_eq!(char_width(ch), want, "U+{:04X}", ch as u32);
        }

        let mut h1 = mk_hold(Some("build-1"), &[], "maintenance");
        h1.by = "operator".into();
        let role_impl = json!({"kind": "role", "role": "impl"});
        let mut h2 = covers_hold(role_impl, "cutover");
        h2.by = "controller".into();
        h2.until = Some("20261218T170000Z".into());
        let mut h3 = mk_hold(None, &[], "fleet pause");
        h3.by = "李".into();
        let mut h4 = mk_hold(None, &[], "thermal");
        h4.by = "\u{1F321}".into();
        let mut exact = Holds::default();
        exact.add(h1).unwrap();
        exact.add(h2).unwrap();
        exact.add(h3).unwrap();
        exact.add(h4).unwrap();
        let doc = json!({"dispatch_hold": exact});
        rules_hub.doc_create(RULES, doc).await.unwrap();

        let done = list_cmd(&op, &[]).await.unwrap();
        assert_eq!(
            done.text,
            concat!(
                "ID  SCOPE                                                 UNTIL             BY          REASON\n",
                "#1  every seat on build-1 (except controller and deputy)  -                 operator    maintenance\n",
                "#2  role impl                                             20261218T170000Z  controller  cutover\n",
                "#3  every seat (except controller and deputy)             -                 李          fleet pause\n",
                "#4  every seat (except controller and deputy)             -                 \u{1F321}           thermal"
            )
        );
        assert_eq!(done.value, json!({"holds": exact.holds}));

        let home = ["/", "home", "/alice/cred.pem"].concat();
        let pad = "x".repeat(200);
        let long_reason = format!("token=secret123 {home}\n\x1b[31m {pad}");
        let names: Vec<String> = (1..=12).map(|i| format!("seat-{i:02}")).collect();
        let refs: Vec<&str> = names.iter().map(String::as_str).collect();
        let mut messy = mk_hold(Some("build-1"), &refs, &long_reason);
        messy.by = format!("lead-{}", "b".repeat(90));
        let future = json!({
            "kind": "future",
            "api_key": "raw-secret",
            "note": "token=abc123\x1b[2J"
        });
        let worker = json!({
            "kind": "seat",
            "seat": {"kind": "worker", "role": "impl", "repo": "hgl-ai", "issue": 5449}
        });
        let task = json!({"kind": "task", "task": {"repo": "hgl-ai", "issue": 5449}});
        let acct = json!({"kind": "account", "account": "claude-a"});
        let max_host = "a".repeat(32);
        let mut wide_row = mk_hold(None, &[], "中文");
        wide_row.by = "李四".into();
        let mut neutral_row = mk_hold(None, &[], "temp");
        neutral_row.by = "\u{1F321}a".into();
        let cases = [
            messy,
            covers_hold(future, "unknown scope"),
            restart_hold(&max_host, "kernel update"),
            covers_hold(task, "task pause"),
            covers_hold(acct, "account pause"),
            covers_hold(worker, "worker pause"),
            wide_row,
            neutral_row,
        ];
        let mut rich = Holds::default();
        for h in cases {
            rich.add(h).unwrap();
        }

        let table = format_table(&rich.holds, false);
        let rows: Vec<&str> = table.lines().collect();
        assert_eq!(rows.len(), rich.holds.len() + 1, "{table}");
        for leak in ["secret123", "raw-secret", "abc123", "alice", "\x1b"] {
            assert!(!table.contains(leak), "leaked {leak:?}:\n{table}");
        }
        assert!(rows[1].contains("[redacted]"), "{}", rows[1]);
        assert!(rows[1].contains(r"\u{1b}[31m"), "{}", rows[1]);
        assert!(rows[1].ends_with('…'), "{}", rows[1]);
        assert!(rows[2].contains("[redacted]"), "{}", rows[2]);
        let r3 = rows[3];
        let want = format!("every seat on {max_host} (restart, including controller and deputy)");
        assert!(r3.contains(&want), "{r3}");
        let r4 = rows[4];
        assert!(r4.contains("task hgl-ai#5449"), "{r4}");
        let r5 = rows[5];
        assert!(r5.contains("account claude-a"), "{r5}");
        let r6 = rows[6];
        assert!(r6.contains("seat impl-hgl-ai#5449"), "{r6}");
        let r7 = rows[7];
        let fleet = "every seat (except controller and deputy)";
        assert!(r7.contains(fleet), "{r7}");
        for row in &rows {
            assert_eq!(*row, row.trim_end(), "trailing: {row:?}");
        }
        // Check column alignment with independent expected widths (not `char_width`).
        let expected_width = |c: char| match c {
            '李' | '四' | '中' | '文' => 2,
            _ => 1,
        };
        let header = rows[0];
        let cols = ["ID", "SCOPE", "UNTIL", "BY", "REASON"];
        let starts: Vec<usize> = cols.iter().map(|h| header.find(h).unwrap()).collect();
        for row in &rows[1..] {
            let mut col_of = Vec::new();
            let mut width = 0;
            for c in row.chars() {
                col_of.push((width, c));
                width += expected_width(c);
            }
            for &start in &starts[1..] {
                assert!(col_of.contains(&(start - 2, ' ')), "col {start}");
                assert!(col_of.contains(&(start - 1, ' ')), "col {start}");
                let at = col_of.iter().find(|&&(w, _)| w == start);
                assert!(at.is_some_and(|&(_, c)| c != ' '), "col {start}");
            }
        }
    }

    #[test]
    fn hold_list_json_flag_goes_through_command_entrypoint() {
        use hgl_ai_kit::command::{Command, Ctx, EXIT_OK, EXIT_USAGE, run as run_cli};

        struct RulesCmd(std::sync::Arc<dyn Hub>);
        impl Command for RulesCmd {
            fn unit(&self) -> &str {
                "rules"
            }
            fn version(&self) -> &str {
                "0.1.0"
            }
            fn run(&self, ctx: &Ctx) -> anyhow::Result<Done> {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()?;
                let hub = self.0.as_ref();
                let req = ctx.request.as_ref();
                rt.block_on(crate::command::run(hub, &ctx.args, req))
            }
        }

        let (bus, _) = hub::memory::MemoryHub::scripted();
        let rules_hub = bus.connect("rules");
        let op = std::sync::Arc::new(bus.connect("operator"));

        let h1 = mk_hold(Some("h1"), &[], "expired");
        let h1 = until_hold(h1, "20261217T235959Z");
        let h2 = mk_hold(Some("h1"), &[], "active");
        let h2 = until_hold(h2, "20261218T000500Z");
        let worker = json!({
            "kind": "seat",
            "seat": {"kind": "worker", "role": "impl", "repo": "hgl-ai", "issue": 7}
        });
        let h3 = covers_hold(worker, "worker hold");
        let mut hs = Holds::default();
        for h in [h1, h2, h3] {
            hs.add(h).unwrap();
        }
        let doc = json!({"dispatch_hold": hs});
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(rules_hub.doc_create(RULES, doc)).unwrap();

        let cmd = RulesCmd(op);
        let invoke = |args: &[&str]| -> (i32, String, String) {
            let args: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
            let mut stdin = std::io::empty();
            let mut out = Vec::new();
            let mut err = Vec::new();
            let code = run_cli(&cmd, &args, &mut stdin, &mut out, &mut err);
            let out = String::from_utf8(out).unwrap();
            let err = String::from_utf8(err).unwrap();
            (code, out, err)
        };

        let args = ["hold", "list", "--host", "h1", "--active", "--json"];
        let (code, out, err) = invoke(&args);
        assert_eq!(code, EXIT_OK);
        assert!(err.is_empty(), "{err}");
        let parsed: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(parsed, json!({"holds": [hs.holds[1]]}));

        let args = ["--json", "hold", "list", "--seat", "impl-hgl-ai#7"];
        let (code, out, err) = invoke(&args);
        assert_eq!(code, EXIT_OK);
        assert!(err.is_empty(), "{err}");
        let parsed: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(parsed, json!({"holds": [hs.holds[2]]}));

        let args = ["hold", "list", "--role", "triage", "--json"];
        let (code, out, err) = invoke(&args);
        assert_eq!(code, EXIT_OK);
        assert!(err.is_empty(), "{err}");
        let parsed: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(parsed, json!({"holds": []}));

        let args = ["hold", "list", "--host", "h1", "--active"];
        let (code, out, err) = invoke(&args);
        assert_eq!(code, EXIT_OK);
        assert!(err.is_empty(), "{err}");
        assert!(out.starts_with("ID  SCOPE"), "{out}");
        assert!(out.contains("#2"), "{out}");
        assert!(!out.contains("#1"), "{out}");

        let args = ["hold", "list", "--seat", "Bad.Seat", "--json"];
        let (code, out, err) = invoke(&args);
        assert_eq!(code, EXIT_USAGE);
        assert!(out.is_empty(), "{out}");
        assert!(!err.is_empty());

        let (code, out, err) = invoke(&["hold", "list", "--count"]);
        assert_eq!(code, EXIT_OK);
        assert!(err.is_empty(), "{err}");
        assert_eq!(out, "3\n");

        let (code, out, err) = invoke(&["hold", "list", "--count", "--json"]);
        assert_eq!(code, EXIT_OK);
        assert!(err.is_empty(), "{err}");
        let parsed: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(parsed, json!({"count": 3}));

        let args = ["hold", "list", "--host", "h1", "--active", "--count"];
        let (code, out, err) = invoke(&args);
        assert_eq!(code, EXIT_OK);
        assert!(err.is_empty(), "{err}");
        assert_eq!(out, "1\n");

        let args = [
            "hold", "list", "--host", "h1", "--active", "--count", "--json",
        ];
        let (code, out, err) = invoke(&args);
        assert_eq!(code, EXIT_OK);
        assert!(err.is_empty(), "{err}");
        let parsed: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(parsed, json!({"count": 1}));

        let args = ["hold", "list", "--role", "triage", "--count"];
        let (code, out, err) = invoke(&args);
        assert_eq!(code, EXIT_OK);
        assert!(err.is_empty(), "{err}");
        assert_eq!(out, "0\n");

        let args = ["hold", "list", "--role", "triage", "--count", "--json"];
        let (code, out, err) = invoke(&args);
        assert_eq!(code, EXIT_OK);
        assert!(err.is_empty(), "{err}");
        let parsed: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(parsed, json!({"count": 0}));

        let (code, out, err) = invoke(&["hold", "list", "--count", "--count"]);
        assert_eq!(code, EXIT_USAGE);
        assert!(out.is_empty(), "{out}");
        assert!(!err.is_empty());
    }

    #[tokio::test]
    async fn hold_list_count_applies_all_filters_and_handles_empty() {
        let (bus, clock) = hub::memory::MemoryHub::scripted();
        let rules_hub = bus.connect("rules");
        let op = bus.connect("operator");

        rules_hub.doc_create(RULES, json!({})).await.unwrap();
        for args in [&["--count"][..], &["--count", "--active"]] {
            let done = list_cmd(&op, args).await.unwrap();
            assert_eq!(done.text, "0", "{args:?}");
            assert_eq!(done.value, json!({"count": 0}), "{args:?}");
        }

        let worker = json!({
            "kind": "seat",
            "seat": {"kind": "worker", "role": "impl", "repo": "hgl-ai", "issue": 7}
        });
        let h1 = mk_hold(Some("h1"), &[], "expired");
        let h1 = until_hold(h1, "20261217T235959Z");
        let h2 = mk_hold(Some("h1"), &["w1"], "h1 w1");
        let h2 = until_hold(h2, "20261218T000500Z");
        let h3 = mk_hold(None, &["w1"], "seat only");
        let role_impl = json!({"kind": "role", "role": "impl"});
        let h4 = covers_hold(role_impl, "pause impl");
        let h4 = until_hold(h4, "20261218T000100Z");
        let h5 = covers_hold(json!({"kind": "fleet"}), "fleet");
        let h6 = covers_hold(worker, "worker seat");
        let mut hs = Holds::default();
        for h in [h1, h2, h3, h4, h5, h6] {
            hs.add(h).unwrap();
        }
        let doc = rules_hub.doc_get(RULES).await.unwrap().unwrap();
        rules_hub
            .doc_update(RULES, json!({"dispatch_hold": hs}), doc.revision)
            .await
            .unwrap();

        let combo = ["--count", "--host", "h1", "--seat", "w1", "--active"];
        let checks: [(&[&str], usize); 11] = [
            (&["--count"], 6),
            (&["--count", "--active"], 5),
            (&["--count", "--host", "h1"], 4),
            (&["--count", "--host", "h1", "--active"], 3),
            (&["--count", "--host", "h2"], 2),
            (&["--count", "--seat", "w1"], 2),
            (&["--count", "--seat", "impl-hgl-ai#7"], 1),
            (&combo, 2),
            (&["--count", "--role", "impl"], 1),
            (&["--count", "--role", "impl", "--active"], 1),
            (&["--count", "--role", "triage"], 0),
        ];
        for (args, want) in checks {
            let done = list_cmd(&op, args).await.unwrap();
            assert_eq!(done.text, want.to_string(), "{args:?}");
            assert_eq!(done.value, json!({"count": want}), "{args:?}");
        }

        clock.advance(chrono::Duration::minutes(2));
        let active = list_cmd(&op, &["--count", "--active"]).await.unwrap();
        assert_eq!(active.text, "4");
        assert_eq!(active.value, json!({"count": 4}));

        let args = ["--count", "--role", "impl", "--active"];
        let role_active = list_cmd(&op, &args).await.unwrap();
        assert_eq!(role_active.text, "0");
        assert_eq!(role_active.value, json!({"count": 0}));

        let args = ["--count", "--role", "impl"];
        let role_all = list_cmd(&op, &args).await.unwrap();
        assert_eq!(role_all.text, "1");
        assert_eq!(role_all.value, json!({"count": 1}));

        let args = ["--count", "--seat", "Bad.Seat"];
        let bad = list_cmd(&op, &args).await.unwrap_err();
        assert!(bad.is::<hgl_ai_kit::command::Usage>());
    }
}
