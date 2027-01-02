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
    place,
    redact::bound,
    release, schema,
    settings::Settings,
    stall::{self, ActiveStall},
};

pub const PREFIX: &str = "doc.notifier.item.";
pub(crate) const QUESTION: &str = "evt.roles.question";
pub(crate) const ANSWER: &str = "evt.owner.answer";
pub(crate) const THREAD_PREFIX: &str = "doc.owner.thread.";
/// The most bytes of the deputy's message that go out. All of it is in its thread.
pub(crate) const SAID_BYTES: usize = 1500;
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

fn is_false(v: &bool) -> bool {
    !*v
}

fn default_true() -> bool {
    true
}

fn is_true(v: &bool) -> bool {
    *v
}

/// For a stall reminder: which active stall it belongs to, its original event provenance,
/// and the state target + reconciliation snapshot needed to reconcile or drop it
/// independently of `doc.notifier.stalls`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StallRef {
    pub key: String,
    pub event_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_seq: Option<u64>,
    /// Latest observation id/seq used for rule reconciliation (kept separate from original
    /// `event_id`/`event_seq` provenance when a suppressed report refreshes the reminder).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub obs_event_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub obs_event_seq: Option<u64>,
    #[serde(default, skip_serializing_if = "stall::StateTarget::is_none")]
    pub target: stall::StateTarget,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub named_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub state_backed: bool,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub fields: BTreeMap<String, String>,
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub fields_complete: bool,
    /// Content-addressed `doc.notifier.stall-rows.<id>` holding exact 16-hex tags of all
    /// statically-matching rows when `fields` overflowed `MAX_FIELDS_BYTES`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rows_ref: Option<String>,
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
    /// Of a stall reminder: its stall key and originating stall event provenance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stall: Option<StallRef>,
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
    /// For an urgent `hub_store` item: the `doc.notifier.stall-told.<digest>` key of its
    /// crossing, so delivery drops the item if an in-flight digest already delivered it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hub_store_told: Option<String>,
}

use hgl_ai_kit::clock::compact::option as stamp;

impl Item {
    /// The item of `msg`, to be sent now. Written so before the first attempt, it shows as
    /// not delivered until a channel took it (PROTO-26, rule 12). A release that is out
    /// and the place of a standing role are news and no alarm; every other event here is one
    /// that a row makes urgent.
    pub fn new(msg: &Message, settings: &Settings, now: Time) -> Self {
        Self::build(msg, false, false, None, settings, now)
    }

    /// The item of a stall event; `repeat` marks a re-notification after its repeat wait.
    pub fn new_stall(
        msg: &Message,
        repeat: bool,
        state_backed: bool,
        snap: Option<(stall::FieldSnapshot, Option<String>)>,
        settings: &Settings,
        now: Time,
    ) -> Self {
        Self::build(msg, repeat, state_backed, snap, settings, now)
    }

    fn build(
        msg: &Message,
        repeat: bool,
        state_backed: bool,
        snap: Option<(stall::FieldSnapshot, Option<String>)>,
        settings: &Settings,
        now: Time,
    ) -> Self {
        let (title, priority, link) = if msg.env.kind == release::KIND {
            let (text, link) = release::message(msg, settings);
            (text, Priority::Normal, link)
        } else if msg.env.kind == place::KIND {
            let (text, priority) = place::message(msg, settings.tuning.title_chars as usize);
            (text, priority, settings.link(msg.env.about.as_ref()))
        } else if msg.env.kind == stall::KIND {
            let target = stall::about(msg);
            let on = about(target.as_ref());
            let mut link = settings.link(target.as_ref());
            // As in a digest: the tasks and the deputy's message have to fit beside it.
            if stall::is_told_once(&msg.body) && link.len() > release::LINK_BYTES {
                link.clear();
            }
            let max = settings.tuning.title_chars as usize;
            let title = stall::message(&on, &msg.body, repeat, max, &link);
            (title, Priority::Urgent, link)
        } else {
            let title = title(msg, settings.tuning.title_chars as usize);
            let link = settings.link(msg.env.about.as_ref());
            (title, Priority::Urgent, link)
        };
        let ask = msg.env.kind == QUESTION && msg.body["type"] == "ask";
        let stall = (msg.env.kind == stall::KIND && repeat).then(|| {
            let (fields, fields_complete, rows_ref) = match snap {
                Some((s, r)) => (s.fields, s.complete, r),
                None => (BTreeMap::new(), true, None),
            };
            StallRef {
                key: stall::key(&msg.body),
                event_id: msg.env.id.clone(),
                event_seq: Some(msg.place.seq),
                obs_event_id: None,
                obs_event_seq: None,
                target: stall::state_target(&msg.body),
                named_ids: stall::gate_ids(&msg.body),
                state_backed,
                fields,
                fields_complete,
                rows_ref,
            }
        });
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
            stall,
            state: ItemState::Unsent,
            channel: None,
            failures: Vec::new(),
            created_at: Some(now),
            sent_at: None,
            next_at: Some(now),
            wake: None,
            said: None,
            digest: None,
            hub_store_told: (msg.env.kind == stall::KIND && msg.body["kind"] == stall::HUB_STORE)
                .then(|| stall::told_name(&msg.body)),
        }
    }

    /// A re-notification item for an active stall that is still open on `tick_id`.
    /// Preserves the synthetic per-tick item id, leaves `source` absent so `source.id == id`
    /// is never violated, and records the stall key and stall event provenance in `stall`.
    pub fn stall_reminder(
        tick_id: &str,
        stall_key: &str,
        entry: &ActiveStall,
        refreshed_detail: Option<&str>,
        refreshed_suffix: Option<&str>,
        settings: &Settings,
        now: Time,
    ) -> Self {
        let id = stall::reminder_id(tick_id, stall_key);
        let detail = refreshed_detail.unwrap_or(&entry.detail);
        let title = stall::reminder_title(
            detail,
            refreshed_suffix,
            settings.tuning.title_chars as usize,
        );
        let link = settings.link(entry.about.as_ref());
        Self {
            id,
            title,
            priority: Priority::Urgent,
            link,
            source: None,
            asked: None,
            stall: Some(StallRef {
                key: stall_key.to_owned(),
                event_id: entry.event_id.clone(),
                event_seq: entry.event_seq,
                obs_event_id: None,
                obs_event_seq: None,
                target: entry.target.clone(),
                named_ids: entry.named_ids.clone(),
                state_backed: entry.state_backed,
                fields: entry.fields.clone(),
                fields_complete: entry.fields_complete,
                rows_ref: entry.rows_ref.clone(),
            }),
            state: ItemState::Unsent,
            channel: None,
            failures: Vec::new(),
            created_at: Some(now),
            sent_at: None,
            next_at: Some(now),
            wake: None,
            said: None,
            digest: None,
            hub_store_told: None,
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
            stall: None,
            state: ItemState::Unsent,
            channel: None,
            failures: Vec::new(),
            created_at: Some(now),
            sent_at: None,
            next_at: Some(now),
            wake: None,
            said: None,
            digest: Some(digest),
            hub_store_told: None,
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
            stall: None,
            state: ItemState::Unsent,
            channel: None,
            failures: Vec::new(),
            created_at: Some(now),
            sent_at: None,
            next_at: Some(now),
            wake: None,
            said: None,
            digest: None,
            hub_store_told: None,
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

/// The longest subject of a wake, or key of a stall, that is kept as it is, in bytes. Rows have
/// the setting `wake_row_bytes`.
const LONG: usize = 1024;

/// Canonical representation of a field name or scalar value for bounded stall matching:
/// tokens up to 64 bytes (not starting with `sha256:`) stay verbatim; longer tokens are
/// stored as `sha256:<hex>` so arbitrarily long names and values match exactly within budget.
pub fn canonical_token(raw: &str) -> String {
    if raw.len() <= 64 && !raw.starts_with("sha256:") {
        raw.to_owned()
    } else {
        format!("sha256:{}", sha256_hex(raw.as_bytes()))
    }
}

fn digest(text: &str) -> String {
    format!("sha256:{}", sha256_hex(text.as_bytes()))
}

/// `text`, or its digest where it is long: the same text always gives the same.
pub(crate) fn short(text: String) -> String {
    match text.len() <= LONG {
        true => text,
        false => digest(&text),
    }
}

impl Row {
    /// The row as the record of wakes names it: itself, or its event and a digest where it
    /// has more than `most` bytes, since the rules can give one row nearly a whole document.
    pub(crate) fn kept(&self, most: usize) -> Self {
        let whole = serde_json::to_string(self).expect("a row is JSON");
        match whole.len() <= most || self.is_own() {
            true => self.clone(),
            false => self.named_by(&whole),
        }
    }

    /// The row as its event and a digest, however short it is.
    pub(crate) fn digested(&self) -> Self {
        self.named_by(&serde_json::to_string(self).expect("a row is JSON"))
    }

    fn named_by(&self, whole: &str) -> Self {
        Self::named(&self.event, "(row)", digest(whole))
    }

    /// Whether the record made this row: a digest of it would name another row.
    fn is_own(&self) -> bool {
        let mut fields = self.when.iter();
        let (Some((field, values)), None) = (fields.next(), fields.next()) else {
            return false;
        };
        match (field.as_str(), &values[..]) {
            ("(row)", [value]) => value.starts_with("sha256:") && value.len() == 71,
            ("(rows)", [value]) => value == "others",
            _ => false,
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

    /// Whether the row matches `body` on all non-live fields (ignoring `free_gb` and
    /// `min_free_gb` for `disk` stalls, which `doc.state.host` can change while active).
    pub fn matches_static(&self, kind: &str, body: &Value) -> bool {
        let is_disk = kind == stall::KIND && body["kind"] == "disk";
        let has = |(field, values): (&String, &Vec<String>)| {
            if is_disk && matches!(field.as_str(), "free_gb" | "min_free_gb") {
                return true;
            }
            let given = match &body[field] {
                Value::String(s) => s.clone(),
                v @ (Value::Bool(_) | Value::Number(_)) => v.to_string(),
                _ => return false,
            };
            values.contains(&given)
        };
        self.event == kind && self.when.iter().all(has)
    }

    /// Match against pre-extracted canonical scalar fields (used for tracked stalls).
    pub fn matches_fields(&self, kind: &str, fields: &BTreeMap<String, String>) -> bool {
        self.event == kind
            && self.when.iter().all(|(field, values)| {
                let key = canonical_token(field);
                fields.get(&key).is_some_and(|stored| {
                    values.iter().any(|want| canonical_token(want) == *stored)
                })
            })
    }

    /// Stable 64-hex sha256 digest of this row's static (non-live) predicates, used for
    /// exact matching-row tags when a stall's field projection overflows `MAX_FIELDS_BYTES`.
    /// For `disk` stalls (`is_disk`), `free_gb` and `min_free_gb` are excluded so narrowing
    /// or widening live disk thresholds preserves proof of the unchanged static fields.
    pub fn static_digest_hex(&self, is_disk: bool) -> String {
        let mut static_when: BTreeMap<&str, &[String]> = BTreeMap::new();
        for (field, values) in &self.when {
            if is_disk && matches!(field.as_str(), "free_gb" | "min_free_gb") {
                continue;
            }
            static_when.insert(field.as_str(), values.as_slice());
        }
        let payload = (&self.event, static_when);
        let json = serde_json::to_vec(&payload).expect("a row is JSON");
        sha256_hex(&json)
    }

    /// Whether `field` with optional measured value `value` satisfies this row's `when`
    /// constraint on `field`: if the row names `field`, a matching value MUST be present
    /// (matching `Row::matches`); if the row does not name `field`, always `true`.
    pub fn allows_opt_field(&self, field: &str, value: Option<&str>) -> bool {
        let Some(values) = self.when.get(field) else {
            return true;
        };
        let Some(value) = value else {
            return false;
        };
        let canon = canonical_token(value);
        values.iter().any(|want| canonical_token(want) == canon)
    }

    /// The body field names this row filters on under `when`.
    pub fn when_fields(&self) -> impl Iterator<Item = &str> {
        self.when.keys().map(String::as_str)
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

/// Whether `doc.owner.thread.<ask>` exists and is no longer open (answered, withdrawn or
/// closed). Absent: not yet folded or no owner unit, so the question stays open here.
pub(crate) async fn thread_closed(hub: &dyn Hub, ask: &str) -> hub::Result<bool> {
    let Some(doc) = hub.doc_get(&format!("{THREAD_PREFIX}{ask}")).await? else {
        return Ok(false);
    };
    let state = doc.value.get("state").and_then(Value::as_str);
    Ok(state.is_some_and(|state| state != "open"))
}

/// Walk a captured suffix. Only processed steps advance the caller's position.
/// A match stops before its place so a failed drop can rediscover the answer.
pub(crate) async fn walk_events(
    hub: &dyn Hub,
    filters: &[String],
    at: &mut u64,
    through: u64,
    limit: std::num::NonZeroUsize,
    mut stop: impl FnMut(&EventStep) -> bool,
) -> hub::Result<bool> {
    let tail = Place::new(EVENTS, through);
    while *at < through {
        let batch = hub
            .event_batch(filters, &Place::new(EVENTS, *at), &tail, limit)
            .await?;
        if batch.is_empty() {
            break;
        }
        for step in batch {
            let Some(place) = step.place() else {
                return Ok(false);
            };
            if stop(&step) {
                return Ok(true);
            }
            *at = place.seq;
        }
    }
    Ok(false)
}

/// Recheck the thread on every attempt, then only events since the last check.
pub(crate) async fn question_resolved(
    hub: &dyn Hub,
    asked: &Asked,
    at: &mut u64,
    limit: std::num::NonZeroUsize,
) -> hub::Result<bool> {
    if thread_closed(hub, &asked.ask).await? {
        return Ok(true);
    }
    let tail = hub.events_tail().await?;
    let filters = [ANSWER.to_owned(), QUESTION.to_owned()];
    walk_events(
        hub,
        &filters,
        at,
        tail.seq,
        limit,
        |step| matches!(step, EventStep::Event(m) if resolves_question(m, asked)),
    )
    .await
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
    if msg.env.kind == stall::KIND {
        return format!("stall {}", stall::key(b));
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
            "escalate" if text("rule") == "seat-recovered" => {
                format!("{on} seat recovered: {}", text("reason"))
            }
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
