//! `doc.notifier.report`: the owner's report, and `hgl-ai report post` and `list` (v2's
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
use serde_json::to_value;

use crate::{
    gate_speed,
    item::{Asked, QUESTION, shown},
    schema,
    service::{ANSWER, OVERRIDES, contract, is_override},
};

pub const NAME: &str = "doc.notifier.report";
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
    serde_json::from_value(value)
        .map_err(|e| HubError::Invalid(format!("{NAME} is not readable: {e}")))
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
            let known = contract(&m.env.kind)
                .is_some_and(|(id, v)| m.env.v == v && schema::accepts(&id, &m.body));
            if known && seen.insert(m.env.id.clone()) {
                window.take(&m);
            }
        }
    }
    for aside in &mut window.aside {
        // The hub refuses this unit what it does not consume, and each note.
        match hub.fetch(&aside.id).await {
            Ok(Some(m)) => aside.kind = m.env.kind,
            Err(e @ HubError::Unreachable { .. }) => return Err(e),
            Ok(None) | Err(_) => {}
        }
    }
    Ok(window)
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

impl Report {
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

    /// The document as `list` prints it: its reports since `from`, at most `max`, the newest
    /// first, without what is the unit's own.
    fn listed(mut self, from: Time, max: usize) -> Self {
        self.reports.reverse();
        self.reports
            .retain(|r| parse_stamp(&r.at).is_some_and(|at| at >= from));
        self.reports.truncate(max);
        self.questions.iter_mut().for_each(|q| q.seat = None);
        self.read = None;
        self
    }

    fn text(&self) -> String {
        let mut out = String::new();
        let mut line = |text: String| {
            out.push_str(&text);
            out.push('\n');
        };
        for (n, r) in self.reports.iter().enumerate() {
            let from = match (&self.sender, n) {
                (Some(sender), 0) => format!(" from {sender}"),
                _ => String::new(),
            };
            let body = r.body.trim_end();
            line(format!("--- {}{from} (seq {}) ---\n{body}", r.at, r.seq));
        }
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
       hgl-ai report list [--days N] [--max N]
       hgl-ai report list --periodic YYYYMMDDTHHMMSSZ
       hgl-ai report list --gate-speed
FILE can be - for standard input. SEAT is HGL_AI_SEAT where --from is not given.";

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
    Post { from: String, body: Body },
    List { days: u32, max: u32 },
    Periodic(Time),
    GateSpeed,
}

/// Read the arguments after `report`. `seat` is the caller's own, for `--from`.
pub fn parse(args: &[&str], seat: Option<&str>) -> anyhow::Result<Cmd> {
    let [verb, options @ ..] = args else {
        return Err(usage("report needs post or list"));
    };
    let known: &[&str] = match *verb {
        "post" => &["--from", "--body", "--body-file"],
        "list" => &["--days", "--max", "--periodic", "--gate-speed"],
        _ => return Err(usage(format!("{verb:?} is neither post nor list"))),
    };
    let mut given = BTreeMap::new();
    let mut rest = options;
    while let [flag, tail @ ..] = rest {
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
    })
}

/// `hgl-ai report list`, in each of its forms.
pub async fn list(hub: &dyn Hub, cmd: &Cmd) -> anyhow::Result<Done> {
    match cmd {
        Cmd::Post { .. } => Err(usage("post is not list")),
        Cmd::List { days, max } => {
            let from = hub.clock().now() - Duration::days((*days).into());
            let listed = read(hub).await?.listed(from, *max as usize);
            Ok(Done::new(to_value(&listed)?, listed.text()))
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
            body: body.into(),
        }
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
        assert_eq!(ok(&["list"], None), Cmd::List { days: 7, max: 20 });
        assert_eq!(
            ok(&["list", "--max", "1", "--days", "2"], None),
            Cmd::List { days: 2, max: 1 }
        );
        assert_eq!(
            ok(&["list", "--periodic", "20261202T030000Z"], None),
            Cmd::Periodic(at("20261202T030000Z"))
        );
        assert_eq!(ok(&["list", "--gate-speed"], None), Cmd::GateSpeed);
        for bad in [
            &["show"][..],
            &[],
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
