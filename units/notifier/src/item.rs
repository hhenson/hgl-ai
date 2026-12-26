//! `doc.notifier.item.<id>`, one notification to the owner, and how an event becomes one:
//! the rules' `urgent` rows and the title (v2's `on_new_question` and `on_status_from`,
//! `crates/console/src/service.rs`).

use std::{collections::BTreeMap, fmt};

use hgl_ai_kit::{
    About, EventStep, Hub, Message, Place, Time,
    adaptor::stamp::sha256_hex,
    hub::{self, EVENTS},
    redact::redact,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    notify::{Notification, Priority},
    redact::bound,
    release, schema,
    settings::Settings,
};

pub const PREFIX: &str = "doc.notifier.item.";
pub(crate) const QUESTION: &str = "evt.roles.question";
pub(crate) const ANSWER: &str = "evt.owner.answer";
pub(crate) const THREAD_PREFIX: &str = "doc.owner.thread.";
/// The most bytes of the deputy's message that go out. All of it is in its thread.
const SAID_BYTES: usize = 1500;
/// A message is not cut to fewer bytes than this: it is left out.
const SAID_LEAST: usize = 100;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ItemState {
    Pending,
    Sent,
    Unsent,
    Dropped,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Source {
    pub kind: String,
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<u64>,
}

/// The thread of a question, and the seat that wrote there, as the owner unit writes it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Asked {
    pub ask: String,
    pub seat: String,
}

impl Asked {
    /// `None` where `msg` lacks one of them: the owner unit refuses such a message.
    pub fn of(msg: &Message) -> Option<Self> {
        Some(Self {
            ask: msg.env.about.as_ref()?.ask.clone()?,
            seat: msg.env.from_seat()?.written(),
        })
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Failed {
    pub kind: String,
    pub reason: String,
}

/// The deputy's message that goes out above the title and the link.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Said {
    /// The id of its `evt.roles.question`.
    pub id: String,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Item {
    pub id: String,
    pub title: String,
    pub priority: Priority,
    pub link: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<Source>,
    /// Of a question: kept here, since its event can expire before a channel takes the item.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asked: Option<Asked>,
    pub state: ItemState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failures: Vec<Failed>,
    #[serde(default, with = "stamp", skip_serializing_if = "Option::is_none")]
    pub created_at: Option<Time>,
    #[serde(default, with = "stamp", skip_serializing_if = "Option::is_none")]
    pub sent_at: Option<Time>,
    #[serde(default, with = "stamp", skip_serializing_if = "Option::is_none")]
    pub next_at: Option<Time>,
    /// The `wake` note that the deputy got for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wake: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub said: Option<Said>,
    /// Window and bounded summary of a scheduled digest item (distinguishes it from an
    /// ordinary urgent `evt.scheduler.tick` and keeps retry pruning atomic with the item).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest: Option<crate::digest::DigestItem>,
}

use hgl_ai_kit::clock::compact::option as stamp;

impl Item {
    /// The item of `msg`, to be sent now. Written so before the first attempt, it shows as
    /// not delivered until a channel took it (PROTO-26, rule 12). A release that is out is
    /// news and no alarm; every other event here is one that a row makes urgent.
    pub fn new(msg: &Message, settings: &Settings, now: Time) -> Self {
        let (title, priority, link) = if msg.env.kind == release::KIND {
            let (text, link) = release::message(msg, settings);
            (text, Priority::Normal, link)
        } else {
            let title = title(msg, settings.tuning.title_chars as usize);
            let link = settings.link(msg.env.about.as_ref());
            (title, Priority::Urgent, link)
        };
        let ask = msg.env.kind == QUESTION && msg.body["type"] == "ask";
        Self {
            id: msg.env.id.clone(),
            title,
            priority,
            link,
            source: Some(Source {
                kind: msg.env.kind.clone(),
                id: msg.env.id.clone(),
                seq: Some(msg.place.seq),
            }),
            asked: Asked::of(msg).filter(|_| ask),
            state: ItemState::Unsent,
            channel: None,
            failures: Vec::new(),
            created_at: Some(now),
            sent_at: None,
            next_at: Some(now),
            wake: None,
            said: None,
            digest: None,
        }
    }

    /// The item of a scheduled digest tick, to be sent now.
    pub fn digest_at(
        id: &str,
        digest: crate::digest::DigestItem,
        title: String,
        priority: Priority,
        link: String,
        now: Time,
    ) -> Self {
        let seq = digest.through;
        Self {
            id: id.to_owned(),
            title,
            priority,
            link,
            source: Some(Source {
                kind: crate::digest::TICK.into(),
                id: id.to_owned(),
                seq: Some(seq),
            }),
            asked: None,
            state: ItemState::Unsent,
            channel: None,
            failures: Vec::new(),
            created_at: Some(now),
            sent_at: None,
            next_at: Some(now),
            wake: None,
            said: None,
            digest: Some(digest),
        }
    }

    /// One of the unit's own making, which no event says: the page of `gate_speed.rs`.
    pub(crate) fn own(id: &str, text: &str, settings: &Settings, now: Time) -> Self {
        Self {
            id: id.to_owned(),
            title: shown(text, settings.tuning.title_chars as usize),
            priority: Priority::Urgent,
            link: settings.link(None),
            source: None,
            asked: None,
            state: ItemState::Unsent,
            channel: None,
            failures: Vec::new(),
            created_at: Some(now),
            sent_at: None,
            next_at: Some(now),
            wake: None,
            said: None,
            digest: None,
        }
    }

    pub fn name(&self) -> String {
        format!("{PREFIX}{}", self.id)
    }

    pub fn notification(&self) -> Notification {
        Notification {
            title: self.title.clone(),
            priority: self.priority,
            link: self.link.clone(),
            said: self.said.as_ref().map(|said| said.text.clone()),
        }
    }

    /// Whether it still waits for its first attempt at `until`, unanswered. One that was tried
    /// can be due at the same second.
    pub(crate) fn untried(&self, until: Time) -> bool {
        self.state == ItemState::Unsent
            && self.said.is_none()
            && self.failures.is_empty()
            && self.next_at == Some(until)
    }

    /// The deputy's `text` as it goes out above this item: masked, without blank lines, and
    /// cut so that the title and the link stay whole. `None` where nothing of it is left.
    pub(crate) fn above(&self, text: &str) -> Option<String> {
        let masked = redact(text);
        let lines = masked.lines().map(|line| shown(line, usize::MAX));
        let lines: Vec<_> = lines.filter(|line| !line.is_empty()).collect();
        let text = lines.join("\n");
        // With the blank line between the two.
        let taken = self.title.len() + self.link.len() + 2;
        let room = release::MOST_BYTES.saturating_sub(taken).min(SAID_BYTES);
        let fits = text.len() <= room || room >= SAID_LEAST;
        Some(bound(text, room)).filter(|text| fits && !text.is_empty())
    }
}

/// A row of the rules' `urgent`, and what names the events in one of `wakes`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Row {
    pub event: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    when: BTreeMap<String, Vec<String>>,
}

/// The longest text, or row as JSON, that the record of wakes keeps as it is, in bytes.
const LONG: usize = 1024;

/// `text`, or its digest where it is long: the same text always gives the same.
pub(crate) fn short(text: String) -> String {
    match text.len() <= LONG {
        true => text,
        false => format!("sha256:{}", sha256_hex(text.as_bytes())),
    }
}

impl Row {
    /// The row as the record of wakes names it: itself, or its event and a digest where it
    /// is long, since the rules can give one row nearly a whole document.
    pub(crate) fn kept(&self) -> Self {
        let whole = serde_json::to_string(self).expect("a row is JSON");
        match whole.len() <= LONG {
            true => self.clone(),
            false => Self::named(&self.event, "(row)", short(whole)),
        }
    }

    /// What stands for several rows of `event` that are counted together.
    pub(crate) fn others(event: &str) -> Self {
        Self::named(event, "(rows)", "others".into())
    }

    fn named(event: &str, field: &str, value: String) -> Self {
        Self {
            event: event.to_owned(),
            when: BTreeMap::from([(field.to_owned(), vec![value])]),
        }
    }

    /// Whether the row names this event: each field that it names has one of its
    /// values.
    pub fn matches(&self, kind: &str, body: &Value) -> bool {
        let has = |(field, values): (&String, &Vec<String>)| {
            let given = match &body[field] {
                Value::String(s) => s.clone(),
                v @ (Value::Bool(_) | Value::Number(_)) => v.to_string(),
                _ => return false,
            };
            values.contains(&given)
        };
        self.event == kind && self.when.iter().all(has)
    }
}

/// `evt.x.y field=a|b`.
impl fmt::Display for Row {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.event)?;
        for (field, values) in &self.when {
            write!(f, " {field}={}", values.join("|"))?;
        }
        Ok(())
    }
}

/// The rows of `doc.rules`. One without `urgent` has none.
pub fn rows(rules: &Value) -> Result<Vec<Row>, String> {
    match rules.get("urgent") {
        None => Ok(Vec::new()),
        Some(rows) => {
            Vec::<Row>::deserialize(rows).map_err(|e| format!("the rules' urgent rows: {e}"))
        }
    }
}

/// Whether `title` has the shape written by [`title`] for an `evt.roles.question` of type `ask`
/// (distinguishes expired pre-upgrade `message` / `withdraw` items that also populated `asked`).
fn is_ask_title(title: &str) -> bool {
    ["p1 question:", "p2 question:", "p3 question:"]
        .iter()
        .any(|prefix| title.starts_with(prefix))
}

/// Whose `ask` question `item` is, distinguishing pre-upgrade `message`/`withdraw` items that
/// also populated `asked`. Reads the event by place while it is still on the hub (a `fetch`
/// looks among notes too, which this unit may not read), and falls back to `item.asked` plus
/// the ask title shape once the event has expired.
pub(crate) async fn item_asked(
    hub: &dyn Hub,
    item: &Item,
    source: &Source,
) -> hub::Result<Option<Asked>> {
    if let Some(seq) = source.seq
        && let Some(m) = hub.read_at(&Place::new(EVENTS, seq)).await?
        && m.env.id == source.id
    {
        return Ok((m.body["type"] == "ask")
            .then(|| item.asked.clone().or_else(|| Asked::of(&m)))
            .flatten());
    }
    Ok(item.asked.clone().filter(|_| is_ask_title(&item.title)))
}

/// If `doc.owner.thread.<ask>` exists and is no longer open, returns its hub revision.
/// Absent: not yet folded or no owner unit, so the question stays open here.
pub(crate) async fn thread_closed_rev(hub: &dyn Hub, ask: &str) -> hub::Result<Option<u64>> {
    let Some(doc) = hub.doc_get(&format!("{THREAD_PREFIX}{ask}")).await? else {
        return Ok(None);
    };
    let state = doc.value.get("state").and_then(Value::as_str);
    Ok(state
        .is_some_and(|state| state != "open")
        .then_some(doc.revision.0))
}

/// Whether `doc.owner.thread.<ask>` exists and is no longer open (answered, withdrawn or
/// closed). Absent: not yet folded or no owner unit, so the question stays open here.
pub(crate) async fn thread_closed(hub: &dyn Hub, ask: &str) -> hub::Result<bool> {
    Ok(thread_closed_rev(hub, ask).await?.is_some())
}

/// Whether `asked` is already resolved: either `doc.owner.thread.<ask>` is non-`open`, or
/// `EVT` already holds an `evt.owner.answer` or matching asker `withdraw` after `after_seq`.
pub(crate) async fn question_resolved(
    hub: &dyn Hub,
    asked: &Asked,
    after_seq: Option<u64>,
) -> hub::Result<bool> {
    if thread_closed(hub, &asked.ask).await? {
        return Ok(true);
    }
    let tail = hub.events_tail().await?;
    let mut at = Place::new(EVENTS, after_seq.unwrap_or(0));
    if at.seq >= tail.seq {
        return Ok(false);
    }
    let filters = [ANSWER.to_owned(), QUESTION.to_owned()];
    loop {
        match hub.event_next(&filters, &at, &tail).await? {
            EventStep::End => return Ok(false),
            EventStep::Passed(place) | EventStep::Gap { last: place, .. } => at = place,
            EventStep::Unread(m) => at = m.place,
            EventStep::Event(m) => {
                at = m.place.clone();
                if resolves_question(&m, asked) {
                    return Ok(true);
                }
            }
        }
    }
}

/// Whether event `m` answers `asked` or withdraws it as the seat that asked.
pub(crate) fn resolves_question(m: &Message, asked: &Asked) -> bool {
    if m.env.v != 1 {
        return false;
    }
    match m.env.kind.as_str() {
        ANSWER => {
            m.env.sender == "owner"
                && schema::accepts("evt.owner.answer.v1", &m.body)
                && m.body["id"].as_str() == Some(asked.ask.as_str())
        }
        QUESTION => {
            m.body["type"] == "withdraw"
                && schema::accepts("evt.roles.question.v1", &m.body)
                && Asked::of(m).as_ref() == Some(asked)
        }
        _ => false,
    }
}

/// `demo#12`, with the pull request where there is one.
pub(crate) fn about(about: Option<&About>) -> String {
    let Some(a) = about else {
        return "the fleet".into();
    };
    match (a.repo.as_deref(), a.issue, a.pr) {
        (Some(repo), Some(issue), Some(pr)) if issue != pr => format!("{repo}#{issue} (#{pr})"),
        (Some(repo), Some(n), _) | (Some(repo), None, Some(n)) => format!("{repo}#{n}"),
        (Some(repo), None, None) => repo.into(),
        (None, ..) => "the fleet".into(),
    }
}

/// What the event is of: events of one subject wake the deputy once. One that names
/// nothing is a subject of its own.
pub fn subject(msg: &Message) -> String {
    let b = &msg.body;
    let text = |field: &str| b[field].as_str().unwrap_or_default();
    // One version put back on many hosts is one matter.
    if msg.env.kind == "evt.deploy.rolled_back" {
        return format!("unit {}", text("unit"));
    }
    let about = msg.env.about.as_ref();
    let repo = about.and_then(|a| a.repo.as_deref());
    if let Some(ask) = about.and_then(|a| a.ask.as_deref()) {
        return format!("thread {ask}");
    }
    if let (Some(repo), Some(n)) = (repo, about.and_then(|a| a.issue.or(a.pr))) {
        return format!("{repo}#{n}");
    }
    match (msg.env.kind.as_str(), repo, b["item"]["id"].as_str()) {
        ("evt.builder.fault", Some(repo), _) => format!("{repo} {}", text("step")),
        (_, _, Some(item)) => format!("message {item}"),
        (_, Some(repo), None) => repo.into(),
        (_, None, None) => format!("message {}", msg.env.id),
    }
}

/// One masked line of at most `max` characters.
fn title(msg: &Message, max: usize) -> String {
    let b = &msg.body;
    let text = |field: &str| b[field].as_str().unwrap_or_default();
    let on = about(msg.env.about.as_ref());
    let title = match msg.env.kind.as_str() {
        "evt.roles.question" => match text("type") {
            "ask" => format!("{} question: {}", text("priority"), text("title")),
            "message" => format!("{on}: a message to you: {}", text("text")),
            _ => format!("{on}: a question withdrawn. {}", text("reason")),
        },
        "evt.coordinator.decision" => match text("action") {
            "escalate" => format!("{on} needs a decision: {}", text("reason")),
            action => format!("{on} {action}: {}", text("reason")),
        },
        "evt.deploy.rolled_back" => format!(
            "{} {:.12} rolled back on {}: {}",
            text("unit"),
            text("version"),
            text("host"),
            text("reason")
        ),
        "evt.receiver.report" => format!("landing on {on}: {}", text("text")),
        "evt.builder.fault" => format!("{on} {}: {}", text("step"), text("text")),
        "evt.release.stopped" => return stopped(&on, b, max),
        "evt.lander.landed" => match text("mark") {
            "" | "rules" => format!("landed {on}"),
            mark => format!("landed {on} ({mark})"),
        },
        "evt.owner.answer" => format!("{} answered: {}", text("id"), text("choice")),
        "evt.scheduler.tick" => format!("tick {} #{}", text("schedule"), b["seq"]),
        // `evt.<unit>.override`.
        kind => {
            let unit = kind.split('.').nth(1).unwrap_or_default();
            let item = &b["item"];
            let item = match (&item["id"], &item["repo"], &item["pr"]) {
                (Value::String(id), ..) => format!(" {id}"),
                (_, Value::String(repo), Value::Number(pr)) => format!(" {repo}#{pr}"),
                _ => String::new(),
            };
            let end = match text("outcome") {
                "refused" => format!("refused, {}", text("refusal")),
                end => end.into(),
            };
            let (way, reason) = (text("way"), text("reason"));
            format!("override {unit} {way}{item} {end}: {reason}")
        }
    };
    shown(&title, max)
}

/// What stopped, why, and the command that goes on. Where that is too long the reason is
/// cut. A part of a command is none, so one that does not fit even without the reason is
/// left out. No word here is there for style alone: it would take that room.
fn stopped(on: &str, body: &Value, max: usize) -> String {
    let text = |field: &str| body[field].as_str().unwrap_or_default();
    let count = |s: &str| s.chars().count();
    let what = match text("what") {
        "sync" => "sync",
        _ => "release",
    };
    let head = shown(&format!("{on}: {what} stopped"), max);
    let left = max - count(&head);
    // Each part is masked by itself, so that no part's mask takes in the next.
    let command = shown(text("command"), usize::MAX);
    let mut end = String::new();
    if !command.is_empty() {
        end = format!("; {command}");
    }
    if count(&end) > left {
        end.clear();
    }
    let mut reason = shown(text("reason"), usize::MAX);
    if !end.is_empty() {
        reason.truncate(reason.trim_end_matches('.').len());
    }
    // Without the colon and the space before it.
    let room = (left - count(&end)).saturating_sub(2);
    if reason.is_empty() || room == 0 {
        return head + &end;
    }
    format!("{head}: {}{end}", shown(&reason, room))
}

/// Fit to leave the fleet: known secrets and home paths masked, on one line, and at most
/// `max` characters. The parts of a title are written by agents.
pub(crate) fn shown(title: &str, max: usize) -> String {
    let masked = redact(title);
    let words = masked.split(|c: char| c.is_whitespace() || c.is_control());
    let line = words
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if line.chars().count() <= max {
        return line;
    }
    let mut cut: String = line.chars().take(max - 1).collect();
    cut.push('…');
    cut
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_row_matches_by_kind_and_every_field() {
        let rules = json!({ "urgent": [
            { "event": "evt.coordinator.decision",
              "when": { "action": ["escalate", "alert"], "state": ["applied"] } },
            { "event": "evt.receiver.report" },
            { "event": "evt.x.y", "when": { "n": ["3"], "on": ["true"] } },
        ]});
        let rows = rows(&rules).unwrap();
        let any = |kind: &str, body: Value| rows.iter().any(|r| r.matches(kind, &body));
        let decision = "evt.coordinator.decision";
        assert!(any(
            decision,
            json!({"action": "escalate", "state": "applied"})
        ));
        assert!(!any(
            decision,
            json!({"action": "escalate", "state": "not-acted"})
        ));
        assert!(!any(decision, json!({"action": "escalate"})));
        assert!(!any(
            decision,
            json!({"action": ["escalate"], "state": "applied"})
        ));
        assert!(!any(
            "evt.coordinator.decisions",
            json!({"action": "alert", "state": "applied"})
        ));
        assert!(any("evt.receiver.report", json!({})));
        assert!(any("evt.x.y", json!({"n": 3, "on": true})));
        assert_eq!(super::rows(&json!({})), Ok(vec![]));
        assert!(super::rows(&json!({ "urgent": ["evt.x.y"] })).is_err());
    }

    /// v2's `on_status_from`: bounded, one line. And masked, since it leaves the fleet.
    #[test]
    fn a_title_is_one_masked_line() {
        let path = ["", "home", "someone", "key"].join("/");
        let raw = format!("a\r\n\tb\u{7} token=SECRET {path} é");
        let line = shown(&raw, 200);
        assert_eq!(line, "a b [redacted] [redacted] é");
        assert_eq!(shown("ééééé", 5), "ééééé");
        assert_eq!(shown("éééééé", 5), "éééé…");
    }

    /// The deputy's words never push the event out of what a channel takes.
    #[test]
    fn what_the_deputy_said_is_masked_and_leaves_room_for_the_event() {
        let mut item: Item = serde_json::from_value(json!({ "id": "e1", "title": "t",
            "priority": "urgent", "link": "l", "state": "unsent" }))
        .unwrap();
        assert_eq!(
            item.above("It  runs.\n\n\n token=SECRET\r\n"),
            Some("It runs.\n[redacted]".into())
        );
        assert_eq!(item.above(" \n\t\n"), None);
        let long = "é".repeat(3000);
        let cut = item.above(&long).unwrap();
        assert!(cut.len() <= SAID_BYTES && cut.ends_with('…'));
        item.title = "t".repeat(release::MOST_BYTES - 203);
        assert_eq!(item.above(&long).unwrap().len(), 199);
        item.title = "t".repeat(release::MOST_BYTES - 53);
        assert_eq!(item.above(&long), None);
        assert_eq!(item.above("Harmless."), Some("Harmless.".into()));
        item.title = "t".repeat(release::MOST_BYTES);
        assert_eq!(item.above("Harmless."), None);
    }
}
