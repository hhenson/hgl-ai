//! `doc.notifier.report`: the owner's report, and `hgl-ai report post`, `list` and `show` (v2's
//! `status_post`, `statuses` and `periodic_status` of `crates/owner/src/lib.rs`, and the
//! digest's shape of `crates/owner/src/digest.rs`).
//!
//! A report covers what happened since the one before it. The events of that time are read
//! by their places on the hub, so nothing is counted twice, and nothing is lost to a restart
//! or to a service that was down.

use std::collections::{BTreeMap, HashSet};

use chrono::Duration;
use hgl_ai_kit::{
    EventStep, Hub, HubError, Message, Place, Time,
    clock::{parse_stamp, utc_stamp},
    command::{Done, Usage},
    hub::{self, EVENTS, is_seat},
    way::{SKIP, UNSKIP},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, to_value};

use crate::{
    gate_speed,
    item::{Asked, QUESTION, shown},
    redact, schema,
    service::{ANSWER, OVERRIDES, contract, is_override},
    stall,
};

pub const NAME: &str = "doc.notifier.report";
const TASKS: &str = "doc.state.task.";
const HOSTS: &str = "doc.state.host.";
const HOST_VERSIONS: [&str; 2] = ["doc.state.host.v1", "doc.state.host.v2"];
const DAYS: &str = "doc.state.day.";
const RULES: &str = "doc.rules.rules";
const HELD_ASSIGN: &str = r#"an "assign" waits behind an unanswered ask"#;
/// v2's digest version.
const VERSION: u32 = 2;
/// The most bytes of one report's body.
pub const BODY_BYTES: usize = 64 << 10;
/// How many reports are kept, and how many bytes their bodies have together. The hub takes
/// a document of 1 MiB.
const REPORTS: usize = 20;
const REPORT_BYTES: usize = 512 << 10;
const DECISIONS: usize = 50;
const QUESTIONS: usize = 50;
/// v2's length of a decision's preview, in characters.
const PREVIEW: usize = 360;
const TITLE: usize = 200;
/// The kind of a message set aside that this unit may not read, as each note.
const UNKNOWN: &str = "unknown";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    pub seq: u64,
    pub at: String,
    /// The unit's own: the seat that posted it. A report from before this was kept has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender: Option<String>,
    pub body: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Decision {
    pub thread: String,
    pub preview: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Question {
    pub id: String,
    pub title: String,
    /// The unit's own: who asked, since no other seat can withdraw it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    seat: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Count {
    pub unit: String,
    pub way: String,
    /// The refused ones too.
    pub count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refused: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Aside {
    pub unit: String,
    pub id: String,
    pub kind: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Checkpoint {
    pub controller: String,
    pub through: String,
}

/// The document. `reports` has the newest last.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Report {
    pub v: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<i64>,
    pub through: i64,
    pub reports: Vec<Entry>,
    pub decisions: Vec<Decision>,
    pub questions: Vec<Question>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub train: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conflicts: Option<(u64, u64)>,
    /// Earlier reports that the document no longer holds.
    pub more_reports: u64,
    pub more_decisions: u64,
    pub more_questions: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub overrides: Vec<Count>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aside: Vec<Aside>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_checkpoint: Option<Checkpoint>,
    /// The unit's own: the place of the last event that the report covers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    read: Option<u64>,
}

/// At the service's first start on a hub: the first report covers what comes from here on.
pub(crate) async fn begin(hub: &dyn Hub) -> hub::Result<()> {
    if hub.doc_get(NAME).await?.is_some() {
        return Ok(());
    }
    let empty = Report {
        v: VERSION,
        through: hub.clock().now().timestamp(),
        read: Some(hub.events_tail().await?.seq),
        ..Report::default()
    };
    let value = to_value(empty).expect("a report is JSON");
    match hub.doc_create(NAME, value).await {
        Ok(_) | Err(HubError::Conflict { .. }) => Ok(()),
        Err(e) => Err(e),
    }
}

fn absent() -> HubError {
    HubError::Invalid(format!(
        "{NAME} is not there: the notifier has not started on this hub"
    ))
}

fn parsed(value: serde_json::Value) -> hub::Result<Report> {
    let mut report: Report = serde_json::from_value(value)
        .map_err(|e| HubError::Invalid(format!("{NAME} is not readable: {e}")))?;
    report.name_newest();
    Ok(report)
}

pub async fn read(hub: &dyn Hub) -> hub::Result<Report> {
    parsed(hub.doc_get(NAME).await?.ok_or_else(absent)?.value)
}

/// What the events since the last report say.
#[derive(Default)]
struct Window {
    decisions: Vec<Decision>,
    questions: Vec<Question>,
    /// By unit and way: all, and the refused.
    overrides: BTreeMap<(String, String), (u64, u64)>,
    aside: Vec<Aside>,
}

impl Window {
    fn take(&mut self, m: &Message) {
        let text = |field: &str| m.body[field].as_str().unwrap_or_default();
        match m.env.kind.as_str() {
            QUESTION => {
                let Some(Asked { ask, seat }) = Asked::of(m) else {
                    return;
                };
                match text("type") {
                    "ask" if self.questions.iter().all(|q| q.id != ask) => {
                        self.questions.push(Question {
                            id: ask,
                            title: shown(text("title"), TITLE),
                            seat: Some(seat),
                        });
                    }
                    "withdraw" => self.questions.retain(|q| {
                        q.id != ask || q.seat.as_ref().is_some_and(|asker| *asker != seat)
                    }),
                    _ => {}
                }
            }
            ANSWER => {
                let id = text("id");
                self.questions.retain(|q| q.id != id);
                let choice = [text("choice"), text("option")].join(" ");
                let words: Vec<_> = [text("text"), text("note")]
                    .into_iter()
                    .filter(|s| !s.is_empty())
                    .collect();
                let line = match words.is_empty() {
                    true => choice,
                    false => format!("{}: {}", choice.trim_end(), words.join("; ")),
                };
                self.decisions.push(Decision {
                    thread: id.to_owned(),
                    preview: shown(&line, PREVIEW),
                });
            }
            kind if is_override(kind) => {
                let unit = kind.split('.').nth(1).unwrap_or_default();
                let way = text("way");
                let refused = text("outcome") == "refused";
                let key = (unit.to_owned(), way.to_owned());
                let (count, of_them) = self.overrides.entry(key).or_default();
                *count += 1;
                *of_them += u64::from(refused);
                let Some(id) = m.body["item"]["id"].as_str().filter(|_| !refused) else {
                    return;
                };
                match way {
                    SKIP | UNSKIP => {
                        self.aside
                            .retain(|a| (a.unit.as_str(), a.id.as_str()) != (unit, id));
                        if way == SKIP {
                            self.aside.push(Aside {
                                unit: unit.to_owned(),
                                id: id.to_owned(),
                                kind: UNKNOWN.to_owned(),
                            });
                        }
                    }
                    // The operator closed the thread without an answer.
                    "close" if unit == "owner" => self.questions.retain(|q| q.id != id),
                    _ => {}
                }
            }
            _ => {}
        }
    }
}

/// The events after the place `read`, up to `tail`. The questions that were open go on.
async fn window(hub: &dyn Hub, prior: &Report, tail: &Place) -> hub::Result<Window> {
    let mut window = Window {
        questions: prior.questions.clone(),
        ..Window::default()
    };
    let filters = [QUESTION, ANSWER, OVERRIDES].map(str::to_owned);
    // A stream that was made anew counts from one again.
    let read = prior.read.filter(|read| *read <= tail.seq).unwrap_or(0);
    let mut at = Place::new(EVENTS, read);
    let mut seen = HashSet::new();
    loop {
        let step = hub.event_next(&filters, &at, tail).await?;
        let Some(place) = step.place() else {
            break;
        };
        at = place.clone();
        if let EventStep::Event(m) = step {
            // An event can be stored twice under its id.
            if accepts_event(&m) && seen.insert(m.env.id.clone()) {
                window.take(&m);
            }
        }
    }
    for aside in &mut window.aside {
        // The hub refuses this unit what it does not consume, and each note.
        match hub.fetch(&aside.id).await {
            Ok(Some(m)) if m.env.kind != stall::KIND || accepts_event(&m) => {
                aside.kind = m.env.kind;
            }
            Err(e @ HubError::Unreachable { .. }) => return Err(e),
            Ok(_) | Err(_) => {}
        }
    }
    Ok(window)
}

pub(crate) fn accepts_event(m: &Message) -> bool {
    contract(&m.env.kind, m.env.v)
        .is_some_and(|(id, v)| m.env.v == v && schema::accepts(&id, &m.body))
        && (m.env.kind != stall::KIND || stall::reader_check(m).is_ok())
}

/// Keep the newest `most` of `list`. How many went.
fn newest<T>(list: &mut Vec<T>, most: usize) -> u64 {
    let over = list.len().saturating_sub(most);
    list.drain(..over);
    over as u64
}

/// How many of the `reports` stay: the newest always, whatever its size.
fn kept(reports: &[Entry]) -> usize {
    let mut bytes = 0;
    let fits = reports.iter().rev().take(REPORTS).take_while(|r| {
        // As the document has it: a line's end takes two bytes there.
        bytes += serde_json::to_string(&r.body).map_or(0, |s| s.len());
        bytes <= REPORT_BYTES
    });
    fits.count().max(1)
}

/// Post `body` as the status report of `sender`, with what happened since the last one. The
/// checkpoint of the last review report stays, as in v2.
pub async fn post(hub: &dyn Hub, sender: &str, body: &str) -> hub::Result<Report> {
    if !is_seat(sender) {
        return Err(HubError::Invalid(format!("{sender:?} is not a seat")));
    }
    if body.trim().is_empty() {
        return Err(HubError::Invalid("an empty status report".into()));
    }
    if body.len() > BODY_BYTES {
        let why = format!("a status report has at most {BODY_BYTES} bytes");
        return Err(HubError::Invalid(why));
    }
    loop {
        let doc = hub.doc_get(NAME).await?.ok_or_else(absent)?;
        let prior = parsed(doc.value)?;
        let tail = hub.events_tail().await?;
        let mut window = window(hub, &prior, &tail).await?;
        let now = hub.clock().now();
        let at = utc_stamp(now);
        let mut reports = prior.reports;
        reports.push(Entry {
            seq: reports.last().map_or(1, |r| r.seq + 1),
            at: at.clone(),
            sender: Some(sender.to_owned()),
            body: body.to_owned(),
        });
        let most = kept(&reports);
        let overrides = window.overrides.into_iter();
        let next = Report {
            v: VERSION,
            since: Some(prior.through),
            through: now.timestamp(),
            more_reports: prior.more_reports + newest(&mut reports, most),
            more_decisions: newest(&mut window.decisions, DECISIONS),
            more_questions: newest(&mut window.questions, QUESTIONS),
            reports,
            decisions: window.decisions,
            questions: window.questions,
            train: Vec::new(),
            conflicts: None,
            overrides: overrides
                .map(|((unit, way), (count, refused))| Count {
                    unit,
                    way,
                    count,
                    refused: Some(refused).filter(|n| *n > 0),
                })
                .collect(),
            aside: window.aside,
            sender: Some(sender.to_owned()),
            at: Some(at),
            body: Some(body.to_owned()),
            review_checkpoint: prior.review_checkpoint,
            read: Some(tail.seq),
        };
        let value = to_value(&next).expect("a report is JSON");
        match hub.doc_update(NAME, value, doc.revision).await {
            Ok(_) => return Ok(next),
            // Another report went first: this one covers what came after it.
            Err(HubError::Conflict { .. }) => {}
            Err(e) => return Err(e),
        }
    }
}

/// v2's `is_periodic_for`: the first line marks the periodic report for `interval`.
fn is_periodic_for(body: &str, interval: &str) -> bool {
    body.lines()
        .next()
        .is_some_and(|line| line.trim() == format!("Periodic status for {interval}"))
}

impl Entry {
    fn is_from(&self, seat: Option<&str>) -> bool {
        seat.is_none_or(|seat| self.sender.as_deref() == Some(seat))
    }

    fn text(&self) -> String {
        let from = self.sender.as_ref().map(|s| format!(" from {s}"));
        let from = from.unwrap_or_default();
        let body = self.body.trim_end();
        format!("--- {}{from} (seq {}) ---\n{body}\n", self.at, self.seq)
    }
}

impl Report {
    /// A document from before each report had its sender names that of the newest only.
    fn name_newest(&mut self) {
        if let Some(newest) = self.reports.last_mut()
            && newest.sender.is_none()
            && self.at.as_ref() == Some(&newest.at)
        {
            newest.sender.clone_from(&self.sender);
        }
    }

    /// What a search by sender has to add: the reports that it could not judge.
    fn unnamed(&self) -> String {
        match self.reports.iter().filter(|r| r.sender.is_none()).count() {
            0 => String::new(),
            n => format!(" ({n} held without a sender)"),
        }
    }

    /// The `n`th newest of the reports held, counted from 1, or of those from `seat`.
    fn nth_newest(&self, n: u32, seat: Option<&str>) -> Result<&Entry, String> {
        let mut of = self.reports.iter().rev().filter(|r| r.is_from(seat));
        if let Some(found) = of.nth(n.saturating_sub(1) as usize) {
            return Ok(found);
        }
        let held = self.reports.iter().filter(|r| r.is_from(seat)).count();
        let (from, unnamed) = match seat {
            Some(seat) => (format!(" from {seat}"), self.unnamed()),
            None => Default::default(),
        };
        Err(match held {
            0 => format!("no report{from} is held{unnamed}"),
            _ => format!("no report {n}{from}: {held} held{unnamed}"),
        })
    }

    /// The periodic report for the interval that began at `start`. `Ok(None)` says that
    /// there is none, and only where the document still holds every report since then, less a
    /// minute for clocks that differ: no second one is posted on a guess.
    pub fn periodic(&self, start: Time) -> Result<Option<&Entry>, String> {
        let interval = utc_stamp(start);
        let of = |r: &&Entry| is_periodic_for(&r.body, &interval);
        if let Some(found) = self.reports.iter().rfind(of) {
            return Ok(Some(found));
        }
        let oldest = self.reports.first().and_then(|r| parse_stamp(&r.at));
        let whole = oldest.is_some_and(|at| at < start - Duration::minutes(1));
        match self.more_reports == 0 || whole {
            true => Ok(None),
            false => Err(format!(
                "reports since {interval} are no longer held; one may be its periodic status"
            )),
        }
    }

    /// The document as `list` prints it: its reports since `since`, of `seat` where one is
    /// given, at most `max`, the newest first, without the unit's own parts but the senders.
    fn listed(mut self, since: Time, seat: Option<&str>, max: usize) -> Self {
        self.reports.reverse();
        self.reports
            .retain(|r| r.is_from(seat) && parse_stamp(&r.at).is_some_and(|at| at >= since));
        self.reports.truncate(max);
        self.questions.iter_mut().for_each(|q| q.seat = None);
        self.read = None;
        self
    }

    fn text(&self) -> String {
        let mut out: String = self.reports.iter().map(Entry::text).collect();
        let mut line = |text: String| {
            out.push_str(&text);
            out.push('\n');
        };
        let more = |n: u64| match n {
            0 => String::new(),
            n => format!(", and {n} more"),
        };
        line("--- in the time of the newest report ---".into());
        line(format!(
            "decisions: {}{}",
            self.decisions.len(),
            more(self.more_decisions)
        ));
        for d in &self.decisions {
            line(format!("  {} {}", d.thread, d.preview));
        }
        line(format!(
            "open questions: {}{}",
            self.questions.len(),
            more(self.more_questions)
        ));
        for q in &self.questions {
            line(format!("  {} {}", q.id, q.title));
        }
        for o in &self.overrides {
            let refused = o.refused.map(|n| format!(", {n} refused"));
            let refused = refused.unwrap_or_default();
            line(format!(
                "override {} {}: {}{refused}",
                o.unit, o.way, o.count
            ));
        }
        for a in &self.aside {
            line(format!("set aside by {}: {} ({})", a.unit, a.id, a.kind));
        }
        out
    }
}

const TEXT: &str = "usage: hgl-ai report post --from SEAT (--body TEXT | --body-file FILE)
       hgl-ai report list [--days N] [--max N] [--from SEAT]
       hgl-ai report list --periodic YYYYMMDDTHHMMSSZ
       hgl-ai report list --gate-speed
       hgl-ai report show [N] [--from SEAT]
FILE can be - for standard input. For post, SEAT is HGL_AI_SEAT where --from is not given.
N of show counts from the newest report, which is 1 and the default.";

fn usage(why: impl std::fmt::Display) -> anyhow::Error {
    Usage(format!("{why}\n{TEXT}")).into()
}

#[derive(Clone, Debug, PartialEq)]
pub enum Body {
    Text(String),
    File(String),
}

/// One command as it was typed, checked and not run.
#[derive(Clone, Debug, PartialEq)]
pub enum Cmd {
    Post {
        from: String,
        body: Body,
    },
    List {
        days: u32,
        max: u32,
        from: Option<String>,
    },
    Show {
        /// From 1, the newest.
        n: u32,
        from: Option<String>,
    },
    Periodic(Time),
    GateSpeed,
}

/// Read the arguments after `report`. `seat` is the caller's own, for `post`
/// without `--from`.
pub fn parse(args: &[&str], seat: Option<&str>) -> anyhow::Result<Cmd> {
    let [verb, options @ ..] = args else {
        return Err(usage("report needs post, list or show"));
    };
    let known: &[&str] = match *verb {
        "post" => &["--from", "--body", "--body-file"],
        "list" => &["--days", "--max", "--from", "--periodic", "--gate-speed"],
        "show" => &["--from"],
        _ => return Err(usage(format!("{verb:?} is none of post, list and show"))),
    };
    let mut given = BTreeMap::new();
    let mut index = None;
    let mut rest = options;
    while let [flag, tail @ ..] = rest {
        if *verb == "show" && !flag.starts_with('-') {
            let n = flag.parse::<u32>().ok().filter(|n| *n > 0);
            let n = n.ok_or_else(|| usage(format!("{flag:?} is not a number from 1")))?;
            if index.replace(n).is_some() {
                return Err(usage("show takes one number"));
            }
            rest = tail;
            continue;
        }
        if !known.contains(flag) {
            return Err(usage(format!("unexpected argument {flag:?}")));
        }
        let (value, tail) = match tail {
            _ if *flag == "--gate-speed" => ("", tail),
            [value, tail @ ..] => (*value, tail),
            [] => return Err(usage(format!("{flag} needs a value"))),
        };
        if given.insert(*flag, value).is_some() {
            return Err(usage(format!("{flag} is given twice")));
        }
        rest = tail;
    }
    let get = |flag: &str| given.get(flag).map(|v| (*v).to_owned());
    if *verb == "post" {
        let from = get("--from").or(seat.map(str::to_owned));
        let from = from
            .filter(|s| is_seat(s))
            .ok_or_else(|| usage("a report needs --from with a seat"))?;
        let body = match (get("--body"), get("--body-file")) {
            (Some(text), None) => Body::Text(text),
            (None, Some(file)) => Body::File(file),
            _ => return Err(usage("a report needs one of --body and --body-file")),
        };
        return Ok(Cmd::Post { from, body });
    }
    if given.len() > 1 && (given.contains_key("--periodic") || given.contains_key("--gate-speed")) {
        return Err(usage("--periodic and --gate-speed each go alone"));
    }
    let from = get("--from");
    if let Some(from) = from.as_ref().filter(|s| !is_seat(s)) {
        return Err(usage(format!("--from: {from:?} is not a seat")));
    }
    if *verb == "show" {
        let n = index.unwrap_or(1);
        return Ok(Cmd::Show { n, from });
    }
    if given.contains_key("--gate-speed") {
        return Ok(Cmd::GateSpeed);
    }
    if let Some(stamp) = get("--periodic") {
        let start = parse_stamp(&stamp);
        let why = "--periodic: use a UTC stamp, YYYYMMDDTHHMMSSZ";
        return Ok(Cmd::Periodic(start.ok_or_else(|| usage(why))?));
    }
    let number = |flag: &str, default: u32| match get(flag) {
        None => Ok(default),
        Some(n) => match n.parse::<u32>() {
            Ok(n) if (1..=3650).contains(&n) => Ok(n),
            _ => Err(usage(format!("{flag} is a number from 1 to 3650"))),
        },
    };
    Ok(Cmd::List {
        days: number("--days", 7)?,
        max: number("--max", 20)?,
        from,
    })
}

/// One report for `show`: the object itself, or its heading and its body.
fn one(report: &Report, n: u32, seat: Option<&str>) -> anyhow::Result<Done> {
    let found = report.nth_newest(n, seat).map_err(anyhow::Error::msg)?;
    Ok(Done::new(to_value(found)?, found.text()))
}

/// `hgl-ai report list`, in each of its forms, and `report show`.
pub async fn list(hub: &dyn Hub, cmd: &Cmd) -> anyhow::Result<Done> {
    match cmd {
        Cmd::Post { .. } => Err(usage("post is neither list nor show")),
        Cmd::Show { n, from } => one(&read(hub).await?, *n, from.as_deref()),
        Cmd::List { days, max, from } => {
            let since = hub.clock().now() - Duration::days((*days).into());
            let report = read(hub).await?;
            let unnamed = report.unnamed();
            let listed = report.listed(since, from.as_deref(), *max as usize);
            let mut text = match from {
                Some(seat) if listed.reports.is_empty() => {
                    format!("no report from {seat} in {days} day(s){unnamed}\n")
                }
                _ => String::new(),
            };
            text.push_str(&listed.text());
            text.push_str(&appended(hub).await);
            Ok(Done::new(to_value(&listed)?, text))
        }
        Cmd::Periodic(start) => {
            let report = read(hub).await?;
            let found = report.periodic(*start).map_err(anyhow::Error::msg)?;
            let periodic = utc_stamp(*start);
            Ok(match found {
                Some(r) => Done::new(
                    serde_json::json!({ "found": true, "periodic": periodic, "report": r }),
                    format!("found: seq {} at {}\n", r.seq, r.at),
                ),
                None => Done::new(
                    serde_json::json!({ "found": false, "periodic": periodic }),
                    format!("absent: no periodic status for {periodic}\n"),
                ),
            })
        }
        Cmd::GateSpeed => {
            let mut hours = match gate_speed::state(hub).await? {
                Some(state) => state.reports,
                None => Vec::new(),
            };
            hours.reverse();
            let text: String = match hours.is_empty() {
                true => "no gate-speed report yet\n".into(),
                false => hours.iter().map(|h| h.body.clone() + "\n").collect(),
            };
            Ok(Done::new(serde_json::json!({ "hours": hours }), text))
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
struct TaskRow {
    repo: String,
    issue: u64,
    state: Option<String>,
    since: Option<String>,
    wait: Option<String>,
    pr: Option<u64>,
    workers: String,
    headline: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
struct TaskSection {
    rows: Vec<TaskRow>,
    unreadable: usize,
    error: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
struct PausedHost {
    host: String,
    reasons: Vec<String>,
}

enum HostDoc {
    Active,
    Paused(PausedHost),
    Unreadable,
}

#[derive(Clone, Debug, PartialEq)]
struct ActiveHold {
    id: u64,
    target: String,
    reason: String,
    by: String,
    until: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
struct HostsSection {
    paused: Vec<PausedHost>,
    holds: Vec<ActiveHold>,
    unreadable_hosts: usize,
    hosts_error: Option<String>,
    rules_error: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
struct LandingLine {
    at: String,
    repo: Option<String>,
    pr: Option<u64>,
    issue: Option<u64>,
    text: String,
}

#[derive(Clone, Debug, PartialEq)]
enum DayState {
    Present {
        landings: Vec<LandingLine>,
        cut: Option<u64>,
    },
    Missing,
    Unavailable(String),
}

#[derive(Clone, Debug, PartialEq)]
struct LandingsSection {
    day: String,
    state: DayState,
}

fn push_line(out: &mut String, line: &str) {
    out.push_str(line);
    out.push('\n');
}

fn field_str<'a>(map: &'a serde_json::Map<String, Value>, key: &str) -> &'a str {
    map.get(key).and_then(Value::as_str).unwrap_or("")
}

fn parse_task(v: &Value) -> Option<TaskRow> {
    if !schema::accepts("doc.state.task.v1", v) {
        return None;
    }
    let repo = v["repo"].as_str()?;
    let issue = v["issue"].as_u64()?;
    let state = v["state"]["name"].as_str().map(str::to_owned);
    let since = v["state"]["since"].as_str().map(str::to_owned);
    let wait = task_wait(v);
    let pr = v["pr"]["number"].as_u64();
    let workers = task_workers(v);
    let headline = v["headline"].as_str();
    let headline = headline.map(|s| redact::single_line(s, 160));
    Some(TaskRow {
        repo: redact::single_line(repo, 100),
        issue,
        state,
        since,
        wait,
        pr,
        workers,
        headline,
    })
}

fn task_wait(v: &Value) -> Option<String> {
    let held = v["waits"]["detail"].as_str() == Some(HELD_ASSIGN);
    let (reason, detail, suffix) = if let Some(why) = v["state"]["for"].as_str() {
        let suffix = if held { " (assign waits)" } else { "" };
        (why, v["state"]["detail"].as_str(), suffix)
    } else {
        let on = v["waits"]["on"].as_str()?;
        (on, v["waits"]["detail"].as_str(), "")
    };
    let reason = redact::single_line(reason, 64);
    Some(match detail {
        Some(detail) => {
            let detail = redact::single_line(detail, 120);
            format!("{reason} ({detail}){suffix}")
        }
        None => format!("{reason}{suffix}"),
    })
}

fn task_workers(v: &Value) -> String {
    let Some(list) = v["workers"].as_array() else {
        return String::new();
    };
    let rendered: Vec<String> = list
        .iter()
        .filter_map(|w| {
            let role = w["worker"]["role"].as_str()?;
            let host = w["host"].as_str()?;
            let host = redact::single_line(host, 64);
            if role == "pin" {
                return Some(format!("pin ({host})"));
            }
            let role = redact::single_line(role, 40);
            let model = w["model"].as_str().unwrap_or_default();
            let model = redact::single_line(model, 128);
            let account = w["account"].as_str().unwrap_or_default();
            let account = redact::single_line(account, 64);
            Some(format!("{role} {model}@{account} ({host})"))
        })
        .collect();
    rendered.join(", ")
}

async fn read_tasks(hub: &dyn Hub) -> TaskSection {
    let keys = match hub.doc_keys(TASKS).await {
        Ok(keys) => keys,
        Err(e) => {
            return TaskSection {
                error: Some(redact::single_line(&e.to_string(), 200)),
                ..TaskSection::default()
            };
        }
    };
    let mut section = TaskSection::default();
    for name in keys {
        let doc = match hub.doc_get(&name).await {
            Ok(Some(doc)) => doc,
            Ok(None) => continue,
            Err(_) => {
                section.unreadable += 1;
                continue;
            }
        };
        if doc.value["withdrawn"] == true {
            continue;
        }
        match parse_task(&doc.value) {
            Some(row) => section.rows.push(row),
            None => section.unreadable += 1,
        }
    }
    let rows = &mut section.rows;
    rows.sort_by(|a, b| a.repo.cmp(&b.repo).then_with(|| a.issue.cmp(&b.issue)));
    section
}

impl TaskSection {
    fn render(&self, out: &mut String) {
        push_line(out, "--- tasks ---");
        if let Some(err) = &self.error {
            push_line(out, &format!("unavailable: {err}"));
            return;
        }
        if self.rows.is_empty() {
            push_line(out, "none");
        } else {
            push_line(out, "TASK STATE SINCE WAIT PR WORKERS");
            for r in &self.rows {
                let task = format!("{}#{}", r.repo, r.issue);
                let state = r.state.as_deref().unwrap_or("-");
                let since = r.since.as_deref().unwrap_or("-");
                let wait = r.wait.as_deref().unwrap_or("-");
                let pr = match r.pr {
                    Some(n) => format!("#{n}"),
                    None => "-".into(),
                };
                let workers = if r.workers.is_empty() {
                    "-"
                } else {
                    r.workers.as_str()
                };
                let tail = match &r.headline {
                    Some(h) => format!(" — {h}"),
                    None => String::new(),
                };
                let row = format!("{task} {state} {since} {wait} {pr} {workers}{tail}");
                push_line(out, &row);
            }
        }
        if self.unreadable > 0 {
            let n = self.unreadable;
            let msg = format!("({n} unreadable task document(s) skipped)");
            push_line(out, &msg);
        }
    }
}

fn parse_paused_host(v: &Value) -> HostDoc {
    // State writes either version under the same key, and what is read here is in both.
    if !HOST_VERSIONS.iter().any(|id| schema::accepts(id, v)) {
        return HostDoc::Unreadable;
    }
    let Some(host) = v["host"].as_str() else {
        return HostDoc::Unreadable;
    };
    let mut reasons = Vec::new();
    if let Some(state) = v["power"]["state"].as_str().filter(|s| *s != "awake") {
        reasons.push(redact::single_line(state, 64));
    }
    if let Some(drain) = v["drain"].as_object() {
        let drain_boot = drain.get("boot").and_then(Value::as_str);
        let same_boot = match (v["boot"].as_str(), drain_boot) {
            (Some(boot), Some(drain_boot)) => boot == drain_boot,
            _ => true,
        };
        let stopped = drain.get("outcome").and_then(Value::as_str) == Some("stopped");
        if same_boot && stopped {
            if let Some(since) = v["bridge"]["draining_since"].as_str() {
                let since = redact::single_line(since, 32);
                reasons.push(format!("draining since {since}"));
            }
            let hold = drain
                .get("hold")
                .and_then(Value::as_u64)
                .map(|id| format!(" (hold #{id})"))
                .unwrap_or_default();
            reasons.push(format!("drained{hold}"));
        }
    }
    if let Some(seats) = v["seats"].as_array() {
        for s in seats {
            let Some(held) = s.get("held").and_then(Value::as_object) else {
                continue;
            };
            let seat = s["seat"].as_str().unwrap_or("seat");
            let seat = redact::single_line(seat, 64);
            let id = held
                .get("id")
                .and_then(Value::as_u64)
                .map(|n| format!(" #{n}"))
                .unwrap_or_default();
            let reason = redact::single_line(field_str(held, "reason"), 200);
            reasons.push(format!("seat {seat} held{id}: {reason}"));
        }
    }
    if reasons.is_empty() {
        return HostDoc::Active;
    }
    HostDoc::Paused(PausedHost {
        host: redact::single_line(host, 64),
        reasons,
    })
}

fn seat_parts_label(v: &Value) -> String {
    match v["kind"].as_str().unwrap_or_default() {
        "control" => {
            let name = v["name"].as_str().unwrap_or_default();
            redact::single_line(name, 64)
        }
        "worker" => {
            let role = v["role"].as_str().unwrap_or_default();
            let role = redact::single_line(role, 40);
            let repo = v["repo"].as_str().unwrap_or_default();
            let repo = redact::single_line(repo, 100);
            let issue = v["issue"].as_u64().unwrap_or_default();
            format!("{role}-{repo}#{issue}")
        }
        "topic" => {
            let name = v["name"].as_str().unwrap_or_default();
            let name = redact::single_line(name, 64);
            let repo = v["repo"].as_str().unwrap_or_default();
            let repo = redact::single_line(repo, 100);
            let issue = v["issue"].as_u64().unwrap_or_default();
            format!("{name}-{repo}#{issue}")
        }
        other => redact::single_line(other, 64),
    }
}

fn hold_target(h: &Value) -> String {
    let restart = h["restart"].as_bool() == Some(true);
    if !restart && let Some(covers) = h["covers"].as_object() {
        let field = |k: &str| redact::single_line(field_str(covers, k), 64);
        return match field_str(covers, "kind") {
            "fleet" => "fleet".into(),
            "host" => format!("host {}", field("host")),
            "account" => format!("account {}", field("account")),
            "role" => format!("role {}", field("role")),
            "task" => {
                let task = covers.get("task").unwrap_or(&Value::Null);
                let repo = task["repo"].as_str().unwrap_or_default();
                let repo = redact::single_line(repo, 100);
                let issue = task["issue"].as_u64().unwrap_or_default();
                format!("task {repo}#{issue}")
            }
            "seat" => {
                let seat = covers.get("seat").unwrap_or(&Value::Null);
                format!("seat {}", seat_parts_label(seat))
            }
            other => redact::single_line(other, 64),
        };
    }
    let host = h["host"].as_str().map(|s| redact::single_line(s, 64));
    let seats: Vec<String> = h["seats"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(|s| redact::single_line(s, 64))
        .collect();
    match (host.as_deref(), seats.is_empty(), restart) {
        (None, true, true) => "every seat (restart, including controller and deputy)".into(),
        (Some(h), true, true) => {
            format!("every seat on {h} (restart, including controller and deputy)")
        }
        (None, true, false) => "every seat (except controller and deputy)".into(),
        (Some(h), true, false) => format!("every seat on {h} (except controller and deputy)"),
        (Some(h), false, false) => format!("seats {} on {h}", seats.join(", ")),
        (Some(h), false, true) => format!("seats {} on {h} (restart)", seats.join(", ")),
        (None, false, false) => format!("seats {}", seats.join(", ")),
        (None, false, true) => format!("seats {} (restart)", seats.join(", ")),
    }
}

fn parse_rules_holds(v: &Value, now: Time) -> Option<Vec<ActiveHold>> {
    if !v.is_object() {
        return None;
    }
    let Some(section) = v.get("dispatch_hold") else {
        return Some(Vec::new());
    };
    let wrapped = serde_json::json!({ "dispatch_hold": section });
    if !schema::accepts("doc.rules.v2", &wrapped) {
        return None;
    }
    let Some(holds) = section["holds"].as_array() else {
        return Some(Vec::new());
    };
    let mut active = Vec::new();
    for h in holds {
        let until = h["until"].as_str().map(str::to_owned);
        let end = until.as_deref().and_then(parse_stamp);
        if end.is_some_and(|end| end <= now) {
            continue;
        }
        let Some(id) = h["id"].as_u64() else {
            continue;
        };
        let reason = h["reason"].as_str().unwrap_or_default();
        let reason = redact::single_line(reason, 200);
        let by = h["by"].as_str().unwrap_or_default();
        let by = redact::single_line(by, 64);
        active.push(ActiveHold {
            id,
            target: hold_target(h),
            reason,
            by,
            until,
        });
    }
    active.sort_by_key(|h| h.id);
    Some(active)
}

async fn read_hosts_and_holds(hub: &dyn Hub) -> HostsSection {
    let mut section = HostsSection::default();
    match hub.doc_keys(HOSTS).await {
        Ok(keys) => {
            for name in keys {
                let doc = match hub.doc_get(&name).await {
                    Ok(Some(doc)) => doc,
                    Ok(None) => continue,
                    Err(_) => {
                        section.unreadable_hosts += 1;
                        continue;
                    }
                };
                if doc.value["withdrawn"] == true {
                    continue;
                }
                match parse_paused_host(&doc.value) {
                    HostDoc::Paused(paused) => section.paused.push(paused),
                    HostDoc::Active => {}
                    HostDoc::Unreadable => section.unreadable_hosts += 1,
                }
            }
            section.paused.sort_by(|a, b| a.host.cmp(&b.host));
        }
        Err(e) => {
            section.hosts_error = Some(redact::single_line(&e.to_string(), 200));
        }
    }
    let now = hub.clock().now();
    match hub.doc_get(RULES).await {
        Ok(None) => section.rules_error = Some(format!("{RULES} is not there")),
        Ok(Some(doc)) => match parse_rules_holds(&doc.value, now) {
            Some(holds) => section.holds = holds,
            None => section.rules_error = Some(format!("{RULES} is not readable")),
        },
        Err(e) => {
            section.rules_error = Some(redact::single_line(&e.to_string(), 200));
        }
    }
    section
}

impl HostsSection {
    fn render(&self, out: &mut String) {
        push_line(out, "--- paused hosts and holds ---");
        if self.paused.is_empty()
            && self.holds.is_empty()
            && self.hosts_error.is_none()
            && self.rules_error.is_none()
            && self.unreadable_hosts == 0
        {
            push_line(out, "none");
            return;
        }
        for host in &self.paused {
            let reasons = host.reasons.join("; ");
            let line = format!("host {}: {reasons}", host.host);
            push_line(out, &line);
        }
        for hold in &self.holds {
            let until = match &hold.until {
                Some(stamp) => format!(", until {stamp}"),
                None => String::new(),
            };
            let line = format!(
                "hold #{} ({}): {} (by {}{until})",
                hold.id, hold.target, hold.reason, hold.by
            );
            push_line(out, &line);
        }
        if let Some(err) = &self.hosts_error {
            let msg = format!("hosts unavailable: {err}");
            push_line(out, &msg);
        }
        if self.unreadable_hosts > 0 {
            let n = self.unreadable_hosts;
            let msg = format!("({n} unreadable host document(s) skipped)");
            push_line(out, &msg);
        }
        if let Some(err) = &self.rules_error {
            let msg = format!("rules holds unavailable: {err}");
            push_line(out, &msg);
        }
    }
}

fn parse_day_landings(v: &Value, expected_day: &str) -> Option<(Vec<LandingLine>, Option<u64>)> {
    if !schema::accepts("doc.state.day.v1", v) || v["day"].as_str() != Some(expected_day) {
        return None;
    }
    let lines = v["lines"].as_array()?;
    let landings = lines
        .iter()
        .filter(|l| l["kind"].as_str() == Some("landing"))
        .filter_map(|l| {
            let at = l["at"].as_str()?.to_owned();
            let text = redact::single_line(l["text"].as_str()?, 200);
            let repo = l["repo"].as_str();
            let repo = repo.map(|s| redact::single_line(s, 100));
            let pr = l["pr"].as_u64();
            let issue = l["issue"].as_u64();
            Some(LandingLine {
                at,
                repo,
                pr,
                issue,
                text,
            })
        })
        .collect();
    let cut = v["cut"].as_u64();
    Some((landings, cut))
}

async fn read_yesterday_landings(hub: &dyn Hub) -> LandingsSection {
    let yesterday = hub.clock().now() - Duration::days(1);
    let yesterday = yesterday.format("%Y-%m-%d").to_string();
    let key = format!("{DAYS}{yesterday}");
    let state = match hub.doc_get(&key).await {
        Ok(None) => DayState::Missing,
        Ok(Some(doc)) if doc.value["withdrawn"] == true => DayState::Missing,
        Ok(Some(doc)) => match parse_day_landings(&doc.value, &yesterday) {
            Some((landings, cut)) => DayState::Present { landings, cut },
            None => DayState::Unavailable(format!("{key} is not readable")),
        },
        Err(e) => DayState::Unavailable(redact::single_line(&e.to_string(), 200)),
    };
    LandingsSection {
        day: yesterday,
        state,
    }
}

impl LandingsSection {
    fn render(&self, out: &mut String) {
        let day = &self.day;
        let heading = format!("--- yesterday's landings ({day}) ---");
        push_line(out, &heading);
        match &self.state {
            DayState::Missing => push_line(out, "no day record"),
            DayState::Unavailable(why) => push_line(out, &format!("unavailable: {why}")),
            DayState::Present { landings, cut } => {
                let cut_note = match cut {
                    Some(n) => format!(" ({n} day line(s) omitted)"),
                    None => String::new(),
                };
                let count = landings.len();
                push_line(out, &format!("landings: {count}{cut_note}"));
                for l in landings {
                    let target = match (l.repo.as_deref(), l.pr, l.issue) {
                        (Some(repo), Some(pr), Some(issue)) => {
                            format!("{repo} PR #{pr} (#{issue}): ")
                        }
                        (Some(repo), Some(pr), None) => format!("{repo} PR #{pr}: "),
                        (Some(repo), None, Some(issue)) => format!("{repo}#{issue}: "),
                        (Some(repo), None, None) => format!("{repo}: "),
                        (None, Some(pr), _) => format!("PR #{pr}: "),
                        (None, None, _) => String::new(),
                    };
                    let (at, text) = (&l.at, &l.text);
                    push_line(out, &format!("  {at} {target}{text}"));
                }
            }
        }
    }
}

/// The state and rules sections appended to the human-readable report view.
/// Missing or unreadable documents degrade their own section without failing `report list`.
async fn appended(hub: &dyn Hub) -> String {
    let tasks = read_tasks(hub).await;
    let hosts = read_hosts_and_holds(hub).await;
    let landings = read_yesterday_landings(hub).await;
    let mut out = String::new();
    tasks.render(&mut out);
    hosts.render(&mut out);
    landings.render(&mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(stamp: &str) -> Time {
        parse_stamp(stamp).unwrap()
    }

    fn entry(seq: u64, at: &str, body: &str) -> Entry {
        Entry {
            seq,
            at: at.into(),
            sender: None,
            body: body.into(),
        }
    }

    /// Four reports, the newest last. The first is from before each had its sender.
    fn held() -> Report {
        let of = |seq, day: &str, seat: &str, body| Entry {
            sender: Some(seat.into()),
            ..entry(seq, &format!("202612{day}T000000Z"), body)
        };
        Report {
            v: VERSION,
            reports: vec![
                entry(1, "20261201T000000Z", "One."),
                of(2, "02", "seat-a", "Two."),
                of(3, "03", "seat-b", "Three."),
                of(4, "04", "seat-a", "## Four\n\nWhole.\n"),
            ],
            ..Report::default()
        }
    }

    #[test]
    fn a_list_by_sender_is_filtered_before_it_is_cut() {
        let seqs = |since: &str, seat, max| -> Vec<u64> {
            let listed = held().listed(at(since), seat, max);
            listed.reports.iter().map(|r| r.seq).collect()
        };
        let all = "20261201T000000Z";
        assert_eq!(seqs(all, None, 20), [4, 3, 2, 1]);
        assert_eq!(seqs(all, Some("seat-a"), 20), [4, 2]);
        assert_eq!(seqs(all, Some("seat-b"), 1), [3]);
        assert_eq!(seqs("20261203T000000Z", Some("seat-a"), 20), [4]);
        assert!(seqs(all, Some("seat-c"), 20).is_empty());
        let text = held().listed(at(all), Some("seat-b"), 20).text();
        let first = "--- 20261203T000000Z from seat-b (seq 3) ---\nThree.\n";
        assert!(text.starts_with(first), "{text}");
    }

    #[test]
    fn show_gives_one_report_whole() {
        let newest = one(&held(), 1, None).unwrap();
        assert_eq!(
            newest.text,
            "--- 20261204T000000Z from seat-a (seq 4) ---\n## Four\n\nWhole.\n"
        );
        assert_eq!(
            newest.value,
            serde_json::json!({
                "seq": 4,
                "at": "20261204T000000Z",
                "sender": "seat-a",
                "body": "## Four\n\nWhole.\n",
            })
        );
        let seq = |n, seat| one(&held(), n, seat).unwrap().value["seq"].clone();
        assert_eq!(seq(2, None), 3);
        assert_eq!(seq(4, None), 1);
        assert_eq!(seq(1, Some("seat-b")), 3);
        assert_eq!(seq(2, Some("seat-a")), 2);
        let unnamed = one(&held(), 4, None).unwrap();
        assert_eq!(unnamed.text, "--- 20261201T000000Z (seq 1) ---\nOne.\n");
        assert_eq!(unnamed.value.get("sender"), None);
    }

    #[test]
    fn show_says_what_is_not_held() {
        let why = |report: &Report, n, seat| one(report, n, seat).unwrap_err().to_string();
        assert_eq!(why(&held(), 5, None), "no report 5: 4 held");
        assert_eq!(
            why(&held(), 3, Some("seat-a")),
            "no report 3 from seat-a: 2 held (1 held without a sender)"
        );
        assert_eq!(
            why(&held(), 1, Some("seat-c")),
            "no report from seat-c is held (1 held without a sender)"
        );
        let empty = Report::default();
        assert_eq!(why(&empty, 1, None), "no report is held");
        assert_eq!(
            why(&empty, 1, Some("seat-a")),
            "no report from seat-a is held"
        );
    }

    /// The document of an earlier version has only the sender of its newest report.
    #[test]
    fn an_earlier_document_names_the_sender_of_its_newest_report() {
        let old = |at: &str| {
            let report = Report {
                reports: vec![
                    entry(1, "20261201T000000Z", "One."),
                    entry(2, "20261202T000000Z", "Two."),
                ],
                sender: Some("seat-a".into()),
                at: Some(at.into()),
                ..Report::default()
            };
            let read = parsed(to_value(report).unwrap()).unwrap();
            let senders = read.reports.into_iter().map(|r| r.sender);
            senders.map(Option::unwrap_or_default).collect::<Vec<_>>()
        };
        assert_eq!(old("20261202T000000Z"), ["", "seat-a"]);
        assert_eq!(old("20261203T000000Z"), ["", ""]);
    }

    /// v2's test of this name (`crates/proto/src/runbook.rs`).
    #[test]
    fn only_the_first_line_marks_a_periodic_report() {
        let i = "20261202T030000Z";
        let is = |body: &str| is_periodic_for(body, i);
        assert!(is("Periodic status for 20261202T030000Z\n## Landed"));
        assert!(is("  Periodic status for 20261202T030000Z  "));
        assert!(!is("## Landed\nPeriodic status for 20261202T030000Z"));
        assert!(!is("Periodic status for 20261202T000000Z"));
        assert!(!is(""));
    }

    /// After v2's `an_unreadable_periodic_report_is_a_failed_read_not_an_absence`.
    #[test]
    fn an_absence_is_said_only_where_every_report_is_held() {
        let start = at("20261202T030000Z");
        let mut report = Report {
            reports: vec![entry(4, "20261202T030500Z", "## Landed")],
            ..Report::default()
        };
        assert_eq!(report.periodic(start), Ok(None));
        report.more_reports = 3;
        assert!(report.periodic(start).is_err());
        report
            .reports
            .insert(0, entry(3, "20261202T025800Z", "earlier"));
        assert_eq!(report.periodic(start), Ok(None));
        let own = entry(
            5,
            "20261202T030600Z",
            "Periodic status for 20261202T030000Z",
        );
        report.reports.push(own.clone());
        assert_eq!(report.periodic(start), Ok(Some(&own)));
    }

    #[test]
    fn the_reports_stay_within_their_number_and_size() {
        let of = |n: usize, size: usize| vec![entry(1, "", &"x".repeat(size)); n];
        assert_eq!(kept(&of(3, 10)), 3);
        assert_eq!(kept(&of(REPORTS + 1, 10)), REPORTS);
        assert_eq!(
            kept(&of(REPORTS, BODY_BYTES - 2)),
            REPORT_BYTES / BODY_BYTES
        );
        assert_eq!(kept(&of(2, REPORT_BYTES + 1)), 1);
    }

    #[test]
    fn the_commands_are_read_whole() {
        let ok = |args: &[&str], seat| parse(args, seat).unwrap();
        let post = |from: &str, body| Cmd::Post {
            from: from.into(),
            body,
        };
        assert_eq!(
            ok(&["post", "--from", "seat-a", "--body", "Done."], None),
            post("seat-a", Body::Text("Done.".into()))
        );
        assert_eq!(
            ok(&["post", "--body-file", "-"], Some("controller")),
            post("controller", Body::File("-".into()))
        );
        let list = |days, max, from: Option<&str>| Cmd::List {
            days,
            max,
            from: from.map(str::to_owned),
        };
        // The caller's own seat is for `post` alone.
        assert_eq!(ok(&["list"], Some("seat-a")), list(7, 20, None));
        assert_eq!(
            ok(&["list", "--max", "1", "--days", "2"], None),
            list(2, 1, None)
        );
        assert_eq!(
            ok(&["list", "--from", "seat-a", "--max", "1"], None),
            list(7, 1, Some("seat-a"))
        );
        let show = |n, from: Option<&str>| Cmd::Show {
            n,
            from: from.map(str::to_owned),
        };
        assert_eq!(ok(&["show"], Some("seat-a")), show(1, None));
        assert_eq!(ok(&["show", "3"], None), show(3, None));
        for args in [
            ["show", "2", "--from", "seat-a"],
            ["show", "--from", "seat-a", "2"],
        ] {
            assert_eq!(ok(&args, None), show(2, Some("seat-a")));
        }
        assert_eq!(
            ok(&["list", "--periodic", "20261202T030000Z"], None),
            Cmd::Periodic(at("20261202T030000Z"))
        );
        assert_eq!(ok(&["list", "--gate-speed"], None), Cmd::GateSpeed);
        for bad in [
            &["print"][..],
            &[],
            &["show", "0"],
            &["show", "-1"],
            &["show", "last"],
            &["show", "1", "2"],
            &["show", "--from"],
            &["show", "--from", "Seat A"],
            &["show", "--from", "a", "--from", "a"],
            &["show", "--max", "1"],
            &["list", "1"],
            &["list", "--from", "Seat A"],
            &["list", "--from", "a", "--from", "b"],
            &["list", "--from", "a", "--periodic", "20261202T030000Z"],
            &["list", "--gate-speed", "--from", "a"],
            &["post", "--body", "b"],
            &["post", "--from", "Seat A", "--body", "b"],
            &["post", "--from", "a"],
            &["post", "--from", "a", "--body", "b", "--body-file", "f"],
            &["post", "--from", "a", "--body"],
            &["post", "--from", "a", "--body", "b", "--body", "b"],
            &["post", "--from", "a", "--body", "b", "--max", "1"],
            &["list", "--days", "0"],
            &["list", "--max", "many"],
            &["list", "--periodic", "today"],
            &["list", "--gate-speed", "--max", "1"],
        ] {
            let error = parse(bad, None).unwrap_err();
            assert!(error.is::<Usage>(), "{bad:?}: {error}");
        }
    }
}
