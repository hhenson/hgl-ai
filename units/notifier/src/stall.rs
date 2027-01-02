//! Stalls (`evt.watcher.stall`) and their re-notification on later `watch` ticks
//! (`evt.scheduler.tick.v1`): initial urgent push, deduplication, doubling repeat wait,
//! current-state verification via `doc.state.*`, and clearing once resolved.

use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet},
};

use chrono::Duration;
use hgl_ai_kit::{
    About, Check, Hub, HubError, Message, Place, Revision, Time,
    adaptor::stamp::sha256_hex,
    clock::{compact, parse_stamp, utc_stamp},
    command::Done,
    hub::{self, EVENTS, key_token, nats::MAX_MESSAGE_BYTES},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json, to_value};

use crate::{
    item::{Row, SAID_BYTES, StallRef, canonical_token, short, shown},
    release::MOST_BYTES as MOST_TEXT_BYTES,
    settings::Tuning,
    wake::Hold,
};

pub const KIND: &str = "evt.watcher.stall";
pub const TICK: &str = "evt.scheduler.tick";
pub const WATCH_SCHEDULE: &str = "watch";
/// Active urgent stalls and recently processed ids. This unit's own document.
pub const RECORD: &str = "doc.notifier.stalls";
/// Content-addressed exact row-tag sets for stalls whose matching rows exceed `MAX_FIELDS_BYTES`.
pub const ROWS_PREFIX: &str = "doc.notifier.stall-rows.";
/// One for each crossing that is told once, `{ "key", "since", "at", "tasks" }`, by
/// [`told_id`]. `at` is when it was told. Only `turns_at_limit` has `tasks`.
pub const TOLD_PREFIX: &str = "doc.notifier.stall-told.";
/// Days for which the hub holds an event.
const HUB_DAYS: i64 = 14;

const KEPT: usize = 256;
const MOST_BYTES: usize = MAX_MESSAGE_BYTES;
const MAX_FIELDS_BYTES: usize = 1024;
const MAX_IDS: usize = 64;
const GB: u64 = 1_000_000_000;
pub(crate) const BUCKET: &str = "bucket_size";
pub(crate) const HUB_STORE: &str = "hub_store";
pub(crate) const TRAIN_HELD: &str = "train_held";
pub(crate) const WAIT_OVERDUE: &str = "wait_overdue";
/// One day: how often a `bucket_size` repeats where the rules have no `bucket_alert_every`.
const BUCKET_EVERY_SECS: u64 = 86_400;
/// The watcher counts from its own clock, so its repeat can come this much early.
const BUCKET_EARLY_SECS: u64 = 60;

/// Core short scalar identifiers retained alongside fields explicitly named in
/// `doc.rules.urgent`, so rule narrowing (e.g. filtering by `level`, `host`, `on`, or
/// `target`) keeps working while unrelated or arbitrary extra fields stay bounded out.
const CORE_FIELDS: [&str; 16] = [
    "kind", "level", "on", "target", "host", "repo", "platform", "role", "state", "problem",
    "schedule", "seat", "builder", "priority", "unit", "cause",
];

/// Current state backing an active stall, checked on `watch` ticks so reminders rely on
/// live evidence rather than silence alone.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum StateTarget {
    PrReady {
        doc_key: String,
        head: String,
        on: String,
        #[serde(default)]
        since: String,
    },
    PrGate {
        doc_key: String,
        repo: String,
        pr: u64,
        head: String,
        main: String,
    },
    SeatNotRun {
        doc_key: String,
        on: String,
        work_id: String,
        since: String,
    },
    SeatBoundAfterTask {
        doc_key: String,
    },
    SeatHandover {
        doc_key: String,
        to: u64,
    },
    HostDisk {
        doc_key: String,
        #[serde(default)]
        host: String,
        level: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        min_free_gb: Option<u64>,
    },
    HostReboot {
        doc_key: String,
        boot: String,
    },
    TaskUnbound {
        doc_key: String,
        role: String,
    },
    TrainHeld {
        doc_key: String,
        repo: String,
        since: String,
        spent: u64,
        next: u64,
        figure: u64,
    },
    #[default]
    None,
}

impl StateTarget {
    pub fn is_none(&self) -> bool {
        matches!(self, Self::None)
    }

    pub fn is_gate(&self) -> bool {
        matches!(self, Self::PrGate { .. })
    }

    fn doc_key(&self) -> Option<&str> {
        match self {
            Self::PrReady { doc_key, .. }
            | Self::PrGate { doc_key, .. }
            | Self::SeatNotRun { doc_key, .. }
            | Self::SeatBoundAfterTask { doc_key }
            | Self::SeatHandover { doc_key, .. }
            | Self::HostDisk { doc_key, .. }
            | Self::HostReboot { doc_key, .. }
            | Self::TaskUnbound { doc_key, .. }
            | Self::TrainHeld { doc_key, .. } => Some(doc_key.as_str()),
            Self::None => None,
        }
    }
}

/// Result of verifying an active stall against current `doc.state.*` or `doc.lander.held.*`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StateCheck {
    /// Current state confirms the stall is still open, optionally supplying a reconciled
    /// detail string, an un-truncated suffix line (e.g. a `train_held` command), and live
    /// measured scalar fields (e.g. current `free_gb`/`min_free_gb`).
    Active {
        detail: Option<String>,
        suffix: Option<String>,
        live_fields: BTreeMap<String, String>,
    },
    /// Current state confirms the stall has resolved.
    Resolved,
    /// Evidence for this stall could not be read reliably: preserve the active alarm
    /// (never resolve on silence) and defer pushing reminders until state is readable.
    Uncertain,
    /// No state document is available to decide; rely on fresh watcher events.
    Unknown,
}

fn default_true() -> bool {
    true
}

/// One active urgent stall tracked across `watch` ticks. All retained fields are bounded
/// so large or numerous unknown fields on incoming events cannot bloat or evict active state.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ActiveStall {
    pub event_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_seq: Option<u64>,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reader_wait: Option<ReaderWait>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub fields: BTreeMap<String, String>,
    #[serde(default = "default_true")]
    pub fields_complete: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rows_ref: Option<String>,
    pub detail: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub about: Option<About>,
    #[serde(default)]
    pub target: StateTarget,
    #[serde(default)]
    pub state_backed: bool,
    /// For `not_run_wait` gate stalls: work ids already named so new work triggers a fresh alert.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub named_ids: Vec<String>,
    /// Latest notification item id created for this stall (checked for active `instead` holds).
    pub last_item: String,
    #[serde(with = "compact")]
    pub first_seen: Time,
    #[serde(with = "compact")]
    pub last_seen: Time,
    pub seen_in_cycle: bool,
    /// Of a `bucket_size`: the interval of the rules, in seconds, at its last report.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub every_secs: Option<u64>,
    pub pushed: u32,
    #[serde(with = "compact")]
    pub last_pushed: Time,
    /// No push before this. For a `bucket_size` it is only the end of a hold, and its interval
    /// is taken from the rules at each report ([`ActiveStall::is_due`]).
    #[serde(with = "compact")]
    pub next_push: Time,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Ledger {
    #[serde(default)]
    pub active: BTreeMap<String, ActiveStall>,
    #[serde(default)]
    pub seen_events: Vec<String>,
    #[serde(default)]
    pub seen_ticks: Vec<String>,
    /// Count of active stalls evicted when `doc.notifier.stalls` reached the hub size cap.
    #[serde(default)]
    pub dropped: u64,
    /// Keys of stalls evicted under size pressure (distinguishing eviction from resolution).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub evicted: Vec<String>,
}

/// What the notifier should do when an `evt.watcher.stall` arrives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    /// This exact event id was already committed to the ledger, or its stall is told once
    /// and the owner has it, or it comes too late to be told.
    Duplicate,
    /// Do not push to the owner (not urgent, or active within its repeat wait).
    Suppress,
    /// Push to the owner (`repeat` is true when an active stall's repeat wait elapsed).
    Push { repeat: bool, state_backed: bool },
}

pub(crate) struct Observation {
    pub key: String,
    pub superseded: Option<String>,
}

/// Parameters for committing a handled `evt.watcher.stall` into `doc.notifier.stalls`.
pub struct RecordInput<'a> {
    pub msg: &'a Message,
    pub key: &'a str,
    pub superseded: Option<&'a str>,
    pub urgent: bool,
    pub pushed: bool,
    pub repeat: bool,
    pub at: Time,
    pub hold: Option<&'a Hold>,
    pub rules: &'a Value,
    pub rows: &'a [Row],
    pub tuning: &'a Tuning,
}

/// A reader observation can omit either optional identifier. Keep the most specific
/// identity separately so learning a reader never changes a queued reminder's key.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct ReaderWait {
    service: String,
    since: String,
    stream: Option<String>,
    reader: Option<String>,
}

impl ReaderWait {
    fn of(body: &Value) -> Option<Self> {
        (body["kind"] == "reader_stopped").then(|| Self {
            service: canonical_token(text(body, "service")),
            since: text(body, "since").to_owned(),
            stream: body["stream"].as_str().map(canonical_token),
            reader: body["reader"].as_str().map(canonical_token),
        })
    }

    fn compatible(&self, other: &Self) -> bool {
        let agrees = |a: &Option<String>, b: &Option<String>| a.is_none() || b.is_none() || a == b;
        self.service == other.service
            && self.since == other.since
            && agrees(&self.stream, &other.stream)
            && agrees(&self.reader, &other.reader)
    }

    fn refines(&self, other: &Self) -> bool {
        self != other
            && self.compatible(other)
            && (other.stream.is_none() || self.stream.is_some())
            && (other.reader.is_none() || self.reader.is_some())
    }
}

fn bytes(v: &impl Serialize) -> usize {
    serde_json::to_vec(v).expect("a stall ledger is JSON").len()
}

fn push_capped(list: &mut Vec<String>, id: String, limit: usize) {
    if !list.contains(&id) {
        list.push(id);
        let over = list.len().saturating_sub(limit);
        list.drain(..over);
    }
}

fn add_wait(at: Time, wait: Duration) -> Time {
    at.checked_add_signed(wait).unwrap_or(at)
}

/// Whole seconds from `from` to `to`. Intervals are compared as such: the rules take some
/// whose end is no stamp.
fn seconds_between(from: Time, to: Time) -> u64 {
    (to - from).num_seconds().max(0) as u64
}

impl ActiveStall {
    /// Whether a fresh report at `at` is pushed again. The interval of a bucket does not double
    /// and has no cut: the watcher reports it once in each, and after a report that is not
    /// pushed none comes for as long again.
    fn is_due(&self, at: Time, rules: &Value) -> bool {
        let waited = self.kind != BUCKET || {
            let every = bucket_every_secs(rules);
            let early = BUCKET_EARLY_SECS.min(every / 10);
            seconds_between(self.last_pushed, at) >= every - early
        };
        waited && at >= self.next_push
    }

    /// Whether the silence of the watcher says at the tick `at` that a stall without a state
    /// document is over. Most are reported in each `watch` cycle. A bucket is reported once in
    /// each interval, and no event says that it is over: it is, two intervals after its last
    /// report, pushed or not. Where the rules changed since, the longer interval counts.
    pub fn is_quiet(&self, at: Time, rules: &Value) -> bool {
        if self.kind != BUCKET {
            return !self.seen_in_cycle;
        }
        let every = bucket_every_secs(rules).max(self.every_secs.unwrap_or_default());
        seconds_between(self.last_seen, at) >= every.saturating_mul(2)
    }
}

impl Ledger {
    fn observation(&self, msg: &Message, urgent: bool) -> Observation {
        let single = |key| Observation {
            key,
            superseded: None,
        };
        let base = key(&msg.body);
        if msg.body["key"].as_str().is_some_and(|k| !k.is_empty()) {
            return single(base);
        }
        let Some(wait) = ReaderWait::of(&msg.body) else {
            return single(base);
        };
        let known = || {
            self.active.iter().filter_map(|(key, entry)| {
                entry.reader_wait.as_ref().map(|identity| (key, identity))
            })
        };
        if let Some((key, _)) = known().find(|(_, identity)| **identity == wait) {
            let mut candidates = known()
                .filter(|(other_key, identity)| *other_key != key && wait.compatible(identity));
            if urgent
                && let Some((identified_key, identity)) = candidates.next()
                && candidates.next().is_none()
                && identity.refines(&wait)
            {
                return Observation {
                    key: identified_key.clone(),
                    superseded: Some(key.clone()),
                };
            }
            return single(key.clone());
        }
        // A partial observation can identify one known wait. A more specific observation
        // can refine a partial wait only if that partial wait has no other possible owner.
        // A non-urgent partial report can clear only its own identity. It may lack
        // fields that still make a compatible, more specific reader report urgent.
        let mut matches = known().filter(|(_, identity)| wait.compatible(identity));
        if urgent
            && let Some((key, identity)) = matches.next()
            && matches.next().is_none()
            && !known().any(|(other_key, other)| {
                other_key != key && identity.compatible(other) && !wait.compatible(other)
            })
        {
            return single(key.clone());
        }
        if self
            .active
            .get(&base)
            .is_some_and(|entry| entry.reader_wait.is_some())
        {
            // This key began as a partial identity and now belongs to a specific wait.
            return single(short(format!("{base}:{}", msg.env.id)));
        }
        single(base)
    }

    /// Whether `key` is specifically recorded as evicted under size pressure rather than
    /// cleared or resolved. Never falls back to the lifetime `dropped` counter.
    pub fn was_evicted(&self, key: &str) -> bool {
        self.evicted.iter().any(|k| k == key)
    }

    /// Keep the ledger within `most` bytes while preserving active deduplication state and
    /// never evicting `keep_key`. Any eviction is counted in `dropped` and recorded in
    /// `evicted` so health warns and restart distinguishes eviction from resolution.
    fn fit(&mut self, most: usize, keep_key: Option<&str>) {
        if bytes(self) <= most {
            return;
        }
        // First shed long detail text on other stalls so active deduplication entries stay intact.
        for (k, entry) in &mut self.active {
            if keep_key == Some(k.as_str()) {
                continue;
            }
            if entry.detail.len() > 80 {
                entry.detail = shown(&entry.detail, 80);
            }
        }
        let mut evicted = 0_u64;
        while bytes(self) > most {
            let oldest = self
                .active
                .iter()
                .filter(|(k, _)| keep_key != Some(k.as_str()))
                .min_by_key(|(_, entry)| entry.last_seen)
                .map(|(k, _)| k.clone());
            let Some(oldest) = oldest else {
                break;
            };
            self.active.remove(&oldest);
            push_capped(&mut self.evicted, oldest, KEPT);
            evicted += 1;
        }
        if evicted > 0 {
            self.dropped = self.dropped.saturating_add(evicted);
            tracing::warn!(
                "{RECORD} is full: {evicted} oldest active stalls dropped to fit the hub limit"
            );
        }
    }
}

/// Read the stall ledger from the hub. Missing document returns an empty ledger.
pub async fn load(hub: &dyn Hub) -> hub::Result<(Ledger, Option<Revision>)> {
    let Some(doc) = hub.doc_get(RECORD).await? else {
        return Ok((Ledger::default(), None));
    };
    let ledger: Ledger = serde_json::from_value(doc.value)
        .map_err(|e| HubError::Invalid(format!("{RECORD} is not a stall ledger: {e}")))?;
    Ok((ledger, Some(doc.revision)))
}

async fn change(
    hub: &dyn Hub,
    keep_key: Option<&str>,
    mut f: impl FnMut(&mut Ledger) -> bool,
) -> hub::Result<Ledger> {
    loop {
        let (mut ledger, at) = load(hub).await?;
        if !f(&mut ledger) {
            return Ok(ledger);
        }
        ledger.fit(MOST_BYTES, keep_key);
        let value = to_value(&ledger).expect("a stall ledger is JSON");
        let written = match at {
            Some(at) => hub.doc_update(RECORD, value, at).await,
            None => hub.doc_create(RECORD, value).await,
        };
        match written {
            Ok(_) => return Ok(ledger),
            Err(HubError::Conflict { .. }) => {}
            Err(e) => return Err(e),
        }
    }
}

pub(crate) fn gate_ids(b: &Value) -> Vec<String> {
    if text(b, "kind") != "not_run_wait" || text(b, "target") != "gate" {
        return Vec::new();
    }
    b["ids"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .filter(|s| !s.is_empty() && s.len() <= 64)
                .take(MAX_IDS)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// What the schemas from v9 on cannot say (`contracts/README.md`). v2 has none of it.
pub(crate) fn reader_check(msg: &Message) -> Result<(), &'static str> {
    if msg.env.v < 9 {
        return Ok(());
    }
    let b = &msg.body;
    let rows = |field: &str| b[field].as_array().map(Vec::as_slice).unwrap_or_default();
    match text(b, "kind") {
        "version_drift" => {
            let hosts: BTreeSet<_> = rows("hosts").iter().map(|h| text(h, "host")).collect();
            let versions: BTreeSet<_> = rows("hosts").iter().map(|h| text(h, "version")).collect();
            if hosts.len() != rows("hosts").len() {
                return Err("a host is named twice");
            }
            if hosts.len() < 2 || versions.len() < 2 {
                return Err("no two hosts differ");
            }
        }
        "disk" => {
            let budget = b["target_budget_gb"].as_u64().unwrap_or_default();
            let budget = budget.saturating_mul(GB);
            let within = |row: &Value| row["build_bytes"].as_u64().is_some_and(|n| n <= budget);
            if rows("over_budget").iter().any(within) {
                return Err("a tree in over_budget is within the budget");
            }
        }
        "turns_at_limit" => {
            if b["turns"].as_u64() < b["limit"]["turns"].as_u64() {
                return Err("fewer turns than the limit");
            }
            let tasks: BTreeSet<_> = rows("tasks").iter().map(task_display).collect();
            if tasks.len() != rows("tasks").len() {
                return Err("a task is named twice");
            }
            if parse_stamp(text(b, "since")).is_none() {
                return Err("since is no time");
            }
        }
        TRAIN_HELD => {
            check_train_held(b)?;
        }
        BUCKET => {
            let limit = &b["limit"];
            let (size, most) = match text(limit, "name") {
                "bucket_keys" => (b["keys"].as_u64(), limit["keys"].as_u64()),
                _ => {
                    let gb = limit["gb"].as_u64();
                    (b["bytes"].as_u64(), gb.map(|n| n.saturating_mul(GB)))
                }
            };
            if size <= most {
                return Err("the bucket is within the limit");
            }
            if b["messages"].as_u64() < b["keys"].as_u64() {
                return Err("fewer messages than keys");
            }
        }
        HUB_STORE => {
            let largest = rows("largest");
            if largest.len() > 3 {
                return Err("more than three streams");
            }
            if !largest.is_sorted_by_key(|s| Reverse(s["bytes"].as_u64())) {
                return Err("the streams are not largest first");
            }
            if parse_stamp(text(b, "since")).is_none() {
                return Err("since is no time");
            }
        }
        WAIT_OVERDUE => {
            let Some(item) = b["item"].as_object().filter(|m| m.len() == 1) else {
                return Err("item must have one key");
            };
            let unit = text(b, "unit");
            let Some(rest) = text(b, "key")
                .strip_prefix("wait:")
                .and_then(|s| s.strip_prefix(unit))
                .and_then(|s| s.strip_prefix(':'))
                .filter(|s| !s.is_empty())
            else {
                return Err("key does not match unit");
            };
            if let Some(expected) = wait_item_key(item)?
                && rest != expected
            {
                return Err("key does not match item");
            }
            if text(b, "cause") != "unnamed"
                && b["owed_by"].as_object().is_none_or(|m| m.len() != 1)
            {
                return Err("owed_by must have one key");
            }
            if parse_stamp(text(b, "since")).is_none() {
                return Err("since is no time");
            }
            if b.get("until").is_some() && parse_stamp(text(b, "until")).is_none() {
                return Err("until is no time");
            }
        }
        _ => {}
    }
    Ok(())
}

/// Each crossing of these is told once, and has no reminder. A count that was reached is no
/// state that lasts, and the watcher reports the next one after the count was below the number,
/// mostly under another key ([`told_id`]). A level of the hub's store is reported once while it
/// holds, and no document and no event says when it is over.
pub(crate) fn is_told_once(b: &Value) -> bool {
    matches!(text(b, "kind"), "turns_at_limit" | HUB_STORE)
}

/// The ID of one crossing, by its key and `since`. The key of a store's level is the same at each
/// crossing. That of `turns_at_limit` is the host and the turn, but a turn whose end the watcher
/// no longer has on record can count again, and then reach the number again (ruling on
/// hgl-ai#7400): the hub took the second end later. Each report of one crossing has the same
/// `since`. It is no key alone, as two turns can end in one second.
fn told_id_of(key: &str, since: &str) -> String {
    sha256_hex(format!("{key}\0{since}").as_bytes())[..16].to_owned()
}

fn told_id(b: &Value) -> String {
    told_id_of(&key(b), text(b, "since"))
}

pub(crate) fn told_name_of(key: &str, since: &str) -> String {
    format!("{TOLD_PREFIX}{}", told_id_of(key, since))
}

pub(crate) fn told_name(b: &Value) -> String {
    format!("{TOLD_PREFIX}{}", told_id(b))
}

/// Whether a `turns_at_limit` that the hub took at `at` is too late to be told: the hub no longer
/// holds the end of the turn that it is about. So no event of a crossing is told that comes after
/// this, and a record has to outlast only those that came before ([`prune_told`]). A level of the
/// hub's store is never too late: an event that waited in the watcher's outbox is its only alarm.
fn is_late(b: &Value, at: Time) -> bool {
    text(b, "kind") == "turns_at_limit"
        && parse_stamp(text(b, "since")).is_none_or(|since| at - since > Duration::days(HUB_DAYS))
}

/// Record a crossing as told so no later report of the same key and `since` is told again.
async fn record_told(hub: &dyn Hub, key: &str, body: &Value) -> hub::Result<()> {
    let since = text(body, "since");
    let now = hub.clock().now();
    // Never before `since`, by which `is_late` judges.
    let at = parse_stamp(since).map_or(now, |since| since.max(now));
    let mut value = json!({ "key": key, "since": since, "at": utc_stamp(at) });
    // Another kind can have a field of this name that its schema does not bound.
    if text(body, "kind") == "turns_at_limit" {
        value["tasks"] = body["tasks"].clone();
    }
    match hub.doc_create(&told_name_of(key, since), value).await {
        Ok(_) | Err(HubError::Conflict { .. }) => Ok(()),
        Err(e) => Err(e),
    }
}

/// Mark an existing `doc.notifier.stall-told.<digest>` record as delivered by `item_id`
/// if no earlier sender already recorded delivery. Returns `false` if the record does not exist.
pub(crate) async fn mark_told_delivered(
    hub: &dyn Hub,
    told: &str,
    item_id: &str,
) -> hub::Result<bool> {
    loop {
        let Some(mut doc) = hub.doc_get(told).await? else {
            return Ok(false);
        };
        if doc.value.get("delivered_by").is_some() {
            return Ok(true);
        }
        doc.value["delivered_by"] = json!(item_id);
        match hub.doc_update(told, doc.value, doc.revision).await {
            Ok(_) => return Ok(true),
            Err(HubError::Conflict { .. }) => continue,
            Err(e) => return Err(e),
        }
    }
}

/// Record a `hub_store` crossing delivered by `item_id` (a digest) so neither a later digest
/// nor an urgent item queued while delivery was in flight sends it again.
pub(crate) async fn record_hub_store_delivered(
    hub: &dyn Hub,
    key: &str,
    since: &str,
    item_id: &str,
) -> hub::Result<()> {
    let name = told_name_of(key, since);
    let now = hub.clock().now();
    let at = parse_stamp(since).map_or(now, |s| s.max(now));
    let value = json!({
        "key": key,
        "since": since,
        "at": utc_stamp(at),
        "delivered_by": item_id,
    });
    loop {
        match hub.doc_create(&name, value.clone()).await {
            Ok(_) => return Ok(()),
            Err(HubError::Conflict { .. }) => {
                if mark_told_delivered(hub, &name, item_id).await? {
                    return Ok(());
                }
            }
            Err(e) => return Err(e),
        }
    }
}

/// Whether another item (such as an in-flight digest) already delivered this crossing.
pub(crate) async fn delivered_by_other(
    hub: &dyn Hub,
    told: &str,
    item_id: &str,
) -> hub::Result<bool> {
    let Some(doc) = hub.doc_get(told).await? else {
        return Ok(false);
    };
    Ok(doc.value["delivered_by"]
        .as_str()
        .is_some_and(|by| by != item_id))
}

/// Delete the records that no event can need. One of `turns_at_limit` that is not late came at
/// most `HUB_DAYS` after `at`, and the hub holds it for as long again, read or not. The watcher
/// reports a level of the hub's store once, so its event came before `at`.
pub(crate) async fn prune_told(hub: &dyn Hub) -> hub::Result<()> {
    let old = hub.clock().now() - Duration::days(2 * HUB_DAYS);
    for name in hub.doc_keys(TOLD_PREFIX).await? {
        let Some(doc) = hub.doc_get(&name).await? else {
            continue;
        };
        if parse_stamp(text(&doc.value, "at")).is_some_and(|at| at < old) {
            match hub.doc_delete(&name, doc.revision).await {
                Ok(()) | Err(HubError::Conflict { .. }) => {}
                Err(e) => return Err(e),
            }
        }
    }
    Ok(())
}

/// `hgl-ai notifier tasks ID`: all tasks of a message that counts some of them. `None` where
/// there is no such record.
pub async fn show_tasks(hub: &dyn Hub, id: &str) -> hub::Result<Option<Done>> {
    let Some(doc) = hub.doc_get(&format!("{TOLD_PREFIX}{id}")).await? else {
        return Ok(None);
    };
    let tasks = doc.value["tasks"].as_array().cloned().unwrap_or_default();
    let lines: Vec<_> = tasks
        .iter()
        .map(|task| shown(&task_display(task), usize::MAX))
        .collect();
    Ok(Some(Done::new(json!({ "tasks": tasks }), lines.join("\n"))))
}

/// The ID in `hgl-ai notifier tasks ID`.
pub fn is_told_id(id: &str) -> bool {
    id.len() == 16 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn has_new_gate_id(b: &Value, named_ids: &[String]) -> bool {
    let ids = gate_ids(b);
    !ids.is_empty() && ids.iter().any(|id| !named_ids.contains(id))
}

fn target_changed(b: &Value, target: &StateTarget) -> bool {
    match (text(b, "kind"), target) {
        ("disk", StateTarget::HostDisk { level, .. }) => {
            let next = text(b, "level");
            !next.is_empty() && next != level
        }
        ("ready_stalled", StateTarget::PrReady { since, .. }) => {
            let next = text(b, "since");
            !since.is_empty() && !next.is_empty() && next != since
        }
        _ => false,
    }
}

/// Decide whether an incoming `evt.watcher.stall` should push an item to the owner.
pub(crate) async fn decide(
    hub: &dyn Hub,
    msg: &Message,
    urgent: bool,
    at: Time,
    rules: &Value,
) -> hub::Result<(Decision, Observation)> {
    let (ledger, _) = load(hub).await?;
    let observation = ledger.observation(msg, urgent);
    if is_told_once(&msg.body)
        && (is_late(&msg.body, at) || hub.doc_get(&told_name(&msg.body)).await?.is_some())
    {
        return Ok((Decision::Duplicate, observation));
    }
    if ledger.seen_events.contains(&msg.env.id) {
        return Ok((Decision::Duplicate, observation));
    }
    if !urgent {
        return Ok((Decision::Suppress, observation));
    }
    let decision = match ledger.active.get(&observation.key) {
        None => Decision::Push {
            repeat: false,
            state_backed: false,
        },
        Some(entry)
            if has_new_gate_id(&msg.body, &entry.named_ids)
                || target_changed(&msg.body, &entry.target) =>
        {
            Decision::Push {
                repeat: false,
                state_backed: entry.state_backed,
            }
        }
        Some(entry) if entry.is_due(at, rules) => Decision::Push {
            repeat: true,
            state_backed: entry.state_backed,
        },
        Some(_) => Decision::Suppress,
    };
    Ok((decision, observation))
}

/// Bounded rule-matching projection extracted from an `evt.watcher.stall` body.
/// When `complete` is `false`, `packed_rows` holds sorted, concatenated 16-hex exact
/// digests of ALL statically-matching rows, persisted into a content-addressed
/// `doc.notifier.stall-rows.<id>` document so no predicate is ever dropped and
/// `doc.notifier.stalls` stays compact.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FieldSnapshot {
    pub fields: BTreeMap<String, String>,
    pub complete: bool,
    pub packed_rows: Option<String>,
}

/// Store `packed_rows` (when present) as a content-addressed `doc.notifier.stall-rows.<id>`
/// document and return its 16-hex id. Immutable and idempotent on conflict.
pub async fn persist_rows(hub: &dyn Hub, packed: Option<&str>) -> hub::Result<Option<String>> {
    let Some(packed) = packed else {
        return Ok(None);
    };
    let id = sha256_hex(packed.as_bytes())[..16].to_owned();
    let name = format!("{ROWS_PREFIX}{id}");
    let value = serde_json::json!({ "tags": packed });
    match hub.doc_create(&name, value).await {
        Ok(_) | Err(HubError::Conflict { .. }) => Ok(Some(id)),
        Err(e) => Err(e),
    }
}

async fn load_rows_ref(hub: &dyn Hub, rows_ref: Option<&str>) -> hub::Result<Option<String>> {
    let Some(id) = rows_ref else {
        return Ok(None);
    };
    let Some(doc) = hub.doc_get(&format!("{ROWS_PREFIX}{id}")).await? else {
        return Ok(None);
    };
    Ok(doc.value["tags"].as_str().map(str::to_owned))
}

/// Delete any `doc.notifier.stall-rows.<id>` documents no longer referenced by an active
/// stall or an unsent reminder item.
pub async fn prune_rows_refs(hub: &dyn Hub, keep: &BTreeSet<String>) -> hub::Result<()> {
    for name in hub.doc_keys(ROWS_PREFIX).await? {
        let Some(id) = name.strip_prefix(ROWS_PREFIX) else {
            continue;
        };
        if keep.contains(id) {
            continue;
        }
        if let Some(doc) = hub.doc_get(&name).await? {
            match hub.doc_delete(&name, doc.revision).await {
                Ok(()) | Err(HubError::Conflict { .. }) => {}
                Err(e) => return Err(e),
            }
        }
    }
    Ok(())
}

fn pack_tags(mut tags: Vec<String>) -> String {
    tags.sort();
    tags.dedup();
    tags.concat()
}

fn tags_contain(packed: &str, tag: &str) -> bool {
    let packed = packed.as_bytes();
    let tag = tag.as_bytes();
    if tag.len() != 16 || !packed.len().is_multiple_of(16) {
        return false;
    }
    let count = packed.len() / 16;
    let (mut lo, mut hi) = (0_usize, count);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let slice = &packed[mid * 16..(mid + 1) * 16];
        match slice.cmp(tag) {
            std::cmp::Ordering::Equal => return true,
            std::cmp::Ordering::Less => lo = mid + 1,
            std::cmp::Ordering::Greater => hi = mid,
        }
    }
    false
}

/// Bounded one-line detail text for `msg`, matching what `ActiveStall.detail` stores.
pub fn summary_for(msg: &Message, title_chars: usize) -> String {
    let clean_about = about(msg);
    let on = crate::item::about(clean_about.as_ref());
    shown(&detail(&on, &msg.body), title_chars)
}

/// Record a handled `evt.watcher.stall` in `doc.notifier.stalls`.
pub async fn record(hub: &dyn Hub, input: RecordInput<'_>) -> hub::Result<()> {
    let msg = input.msg;
    let k = input.key;
    if is_told_once(&msg.body) {
        // Record only urgent pushes here; a non-urgent `hub_store` crossing gets its record when a
        // digest delivers its warning, so omitted warnings stay eligible and carry forward.
        if input.pushed {
            record_told(hub, k, &msg.body).await?;
        }
        let seen = change(hub, None, |ledger| {
            if ledger.seen_events.contains(&msg.env.id) {
                return false;
            }
            push_capped(&mut ledger.seen_events, msg.env.id.clone(), KEPT);
            true
        });
        return seen.await.map(drop);
    }
    let reader_wait = msg.body["key"]
        .as_str()
        .is_none_or(str::is_empty)
        .then(|| ReaderWait::of(&msg.body))
        .flatten();
    let target = state_target(&msg.body);
    let state_backed = match target.doc_key() {
        Some(_) if matches!(target, StateTarget::TrainHeld { .. }) => true,
        Some(doc_key) => hub.doc_get(doc_key).await?.is_some(),
        None => false,
    };
    let clean_about = about(msg);
    let on = crate::item::about(clean_about.as_ref());
    let summary = shown(&detail(&on, &msg.body), input.tuning.title_chars as usize);
    let snap = extract_fields(&msg.body, input.rows);
    let rows_ref = if input.urgent {
        persist_rows(hub, snap.packed_rows.as_deref()).await?
    } else {
        None
    };
    let kind = text(&msg.body, "kind").to_owned();
    let rule_every = rule_every_secs(input.rules, &kind);
    let every_secs = (kind == BUCKET).then(|| bucket_every_secs(input.rules));
    let ids = gate_ids(&msg.body);
    let base = input.hold.map_or(input.at, |h| h.until.max(input.at));
    let next_push = |pushed| match kind == BUCKET {
        true => base,
        false => add_wait(base, input.tuning.stall_backoff(pushed, rule_every)),
    };
    change(hub, Some(k), |ledger| {
        if ledger.seen_events.contains(&msg.env.id) {
            return false;
        }
        push_capped(&mut ledger.seen_events, msg.env.id.clone(), KEPT);
        ledger.evicted.retain(|x| x != k);
        if let Some(superseded) = input.superseded {
            ledger.active.remove(superseded);
        }
        if !input.urgent {
            ledger.active.remove(k);
            return true;
        }
        match ledger.active.get_mut(k) {
            Some(entry) => {
                if let Some(observed) = &reader_wait {
                    let identity = entry.reader_wait.get_or_insert_with(|| observed.clone());
                    identity.stream = identity.stream.take().or_else(|| observed.stream.clone());
                    identity.reader = identity.reader.take().or_else(|| observed.reader.clone());
                }
                let new_work =
                    !ids.is_empty() && ids.iter().any(|id| !entry.named_ids.contains(id));
                for id in &ids {
                    push_capped(&mut entry.named_ids, id.clone(), MAX_IDS);
                }
                entry.state_backed |= state_backed;
                entry.last_seen = input.at;
                entry.seen_in_cycle = true;
                entry.every_secs = every_secs;
                if input.pushed {
                    entry.event_id = msg.env.id.clone();
                    entry.event_seq = Some(msg.place.seq);
                    entry.fields = snap.fields.clone();
                    entry.fields_complete = snap.complete;
                    entry.rows_ref = rows_ref.clone();
                    entry.detail = summary.clone();
                    entry.about = clean_about.clone();
                    entry.target = target.clone();
                    entry.last_item = msg.env.id.clone();
                    if new_work || !input.repeat {
                        entry.pushed = 1;
                    } else {
                        entry.pushed = entry.pushed.saturating_add(1);
                    }
                    entry.last_pushed = input.at;
                    entry.next_push = next_push(entry.pushed);
                } else if !matches!(entry.target, StateTarget::PrGate { .. }) {
                    // Refresh live readings (e.g. current disk free_gb or custom tags) even
                    // inside backoff, while leaving gate subsets untouched.
                    entry.event_id = msg.env.id.clone();
                    entry.event_seq = Some(msg.place.seq);
                    entry.fields = snap.fields.clone();
                    entry.fields_complete = snap.complete;
                    entry.rows_ref = rows_ref.clone();
                    entry.detail = summary.clone();
                }
            }
            None => {
                let count = u32::from(input.pushed).max(1);
                ledger.active.insert(
                    k.to_owned(),
                    ActiveStall {
                        event_id: msg.env.id.clone(),
                        event_seq: Some(msg.place.seq),
                        kind: kind.clone(),
                        reader_wait: reader_wait.clone(),
                        fields: snap.fields.clone(),
                        fields_complete: snap.complete,
                        rows_ref: rows_ref.clone(),
                        detail: summary.clone(),
                        about: clean_about.clone(),
                        target: target.clone(),
                        state_backed,
                        named_ids: ids.clone(),
                        last_item: msg.env.id.clone(),
                        first_seen: input.at,
                        last_seen: input.at,
                        seen_in_cycle: true,
                        every_secs,
                        pushed: count,
                        last_pushed: input.at,
                        next_push: next_push(count),
                    },
                );
            }
        }
        true
    })
    .await
    .map(drop)
}

fn matches_projected(
    fields: &BTreeMap<String, String>,
    fields_complete: bool,
    packed_rows: Option<&str>,
    rows: &[Row],
    live_fields: &BTreeMap<String, String>,
) -> bool {
    let is_disk = fields.get("kind").map(String::as_str) == Some("disk");
    let mut merged = fields.clone();
    for (k, v) in live_fields {
        merged.insert(canonical_token(k), canonical_token(v));
    }
    rows.iter().any(|r| {
        if r.matches_fields(KIND, &merged) {
            return true;
        }
        if fields_complete || r.event != KIND {
            return false;
        }
        let Some(packed) = packed_rows else {
            return false;
        };
        let live_ok = live_fields
            .iter()
            .all(|(k, v)| r.allows_opt_field(k, Some(v)));
        let disk_ok = ["free_gb", "min_free_gb"]
            .into_iter()
            .all(|k| r.allows_opt_field(k, merged.get(k).map(String::as_str)));
        if !live_ok || !disk_ok {
            return false;
        }
        // Require exact positive proof that this row's static (non-live) predicates
        // matched at arrival (`packed_rows`), after verifying live measurements above.
        let full = r.static_digest_hex(is_disk);
        tags_contain(packed, &full[..16])
    })
}

async fn matches_from_stream(
    hub: &dyn Hub,
    event_id: &str,
    event_seq: Option<u64>,
    rows: &[Row],
    live_fields: &BTreeMap<String, String>,
) -> hub::Result<Option<bool>> {
    let Some(seq) = event_seq else {
        return Ok(None);
    };
    let Some(msg) = hub.read_at(&Place::new(EVENTS, seq)).await? else {
        return Ok(None);
    };
    if msg.env.id != event_id {
        return Ok(None);
    }
    let Some(mut map) = msg.body.as_object().cloned() else {
        return Ok(None);
    };
    for (k, v) in live_fields {
        map.insert(k.clone(), Value::String(v.clone()));
    }
    let body = Value::Object(map);
    Ok(Some(rows.iter().any(|r| r.matches(KIND, &body))))
}

/// Whether a tracked stall still matches any `urgent` rule row, overlaying live measured
/// fields from `doc.state.*` (such as updated `free_gb`). When the per-stall field budget
/// overflowed (`!entry.fields_complete`), re-evaluates the full event from `EVENTS` when
/// available and falls back to the complete exact row-tag set in
/// `doc.notifier.stall-rows.<rows_ref>` across event expiry.
pub async fn is_still_urgent(
    hub: &dyn Hub,
    entry: &ActiveStall,
    rows: &[Row],
    live_fields: &BTreeMap<String, String>,
) -> hub::Result<bool> {
    if !entry.fields_complete
        && let Some(matched) =
            matches_from_stream(hub, &entry.event_id, entry.event_seq, rows, live_fields).await?
    {
        return Ok(matched);
    }
    let packed = if !entry.fields_complete {
        load_rows_ref(hub, entry.rows_ref.as_deref()).await?
    } else {
        None
    };
    Ok(matches_projected(
        &entry.fields,
        entry.fields_complete,
        packed.as_deref(),
        rows,
        live_fields,
    ))
}

/// Whether a queued reminder still matches any `urgent` rule row using its own `StallRef`
/// reconciliation evidence (latest observation id/seq, snapshot, and `rows_ref`,
/// independent of `doc.notifier.stalls`).
pub async fn is_ref_still_urgent(
    hub: &dyn Hub,
    stall_ref: &StallRef,
    rows: &[Row],
    live_fields: &BTreeMap<String, String>,
) -> hub::Result<bool> {
    let obs_id = stall_ref
        .obs_event_id
        .as_deref()
        .unwrap_or(&stall_ref.event_id);
    let obs_seq = stall_ref.obs_event_seq.or(stall_ref.event_seq);
    let need_stream = !stall_ref.fields_complete || stall_ref.fields.is_empty();
    if need_stream
        && let Some(matched) = matches_from_stream(hub, obs_id, obs_seq, rows, live_fields).await?
    {
        return Ok(matched);
    }
    if stall_ref.fields.is_empty() && stall_ref.rows_ref.is_none() {
        return Ok(rows.iter().any(|r| r.event == KIND));
    }
    let packed = if !stall_ref.fields_complete {
        load_rows_ref(hub, stall_ref.rows_ref.as_deref()).await?
    } else {
        None
    };
    Ok(matches_projected(
        &stall_ref.fields,
        stall_ref.fields_complete,
        packed.as_deref(),
        rows,
        live_fields,
    ))
}

/// Check current `doc.state.*` evidence for an active stall.
pub async fn check_state(
    hub: &dyn Hub,
    entry: &ActiveStall,
    rules: &Value,
) -> hub::Result<StateCheck> {
    check_target(
        hub,
        &entry.target,
        &entry.named_ids,
        entry.state_backed,
        rules,
    )
    .await
}

/// The open wait on `on`, matching `watcher`'s `check_ready_stalled`: `task.open_waits`
/// lists every current wait (empty means none), while a legacy task without `open_waits`
/// falls back to the summaries `task.waits` and `pr.waits`.
fn open_wait<'a>(pr: &'a Value, task: &'a Value, on: &str) -> Option<&'a Value> {
    let is_on = |wait: &&Value| wait["on"] == on;
    match task["open_waits"].as_array() {
        Some(open) => open.iter().find(is_on),
        None => [&task["waits"], &pr["waits"]].into_iter().find(is_on),
    }
}

/// Active `ready_stalled` wait backing `on` (`"review"` or `"landing"`), matching
/// `watcher`'s `check_ready_stalled` precedence between `doc.state.task` and `doc.state.pr`.
fn ready_wait<'a>(pr: &'a Value, task: &'a Value, on: &str) -> Option<&'a Value> {
    let gate = open_wait(pr, task, "gate")
        .or_else(|| (pr["waits"]["on"] == "gate").then_some(&pr["waits"]));
    match on {
        "review" => gate
            .is_none()
            .then(|| open_wait(pr, task, "review"))
            .flatten(),
        "landing" => {
            let pr_landing = matches!(pr["waits"]["on"].as_str(), Some("landing" | "gate"))
                .then_some(&pr["waits"]);
            if task["open_waits"].is_array() {
                gate.or(pr_landing)
            } else {
                pr_landing.or(gate)
            }
        }
        other => (pr["waits"]["on"].as_str() == Some(other)).then_some(&pr["waits"]),
    }
}

fn task_matches_pr(task: &Value, repo: &str, number: u64, head: &str, issue: Option<u64>) -> bool {
    task["closed_at"].is_null()
        && task["landed"].is_null()
        && task["repo"].as_str() == Some(repo)
        && task["pr"]["number"].as_u64() == Some(number)
        && task["pr"]["head"].as_str() == Some(head)
        && issue.is_none_or(|i| task["issue"].as_u64() == Some(i))
}

enum PrTask {
    Known(Option<Value>),
    Uncertain,
}

async fn pr_task(hub: &dyn Hub, pr: &Value, head: &str) -> PrTask {
    let (Some(repo), Some(number)) = (pr["repo"].as_str(), pr["number"].as_u64()) else {
        return PrTask::Known(None);
    };
    let Ok(repo_key) = key_token(repo) else {
        return PrTask::Known(None);
    };
    if let Some(issue) = pr["task"]["issue"].as_u64() {
        let key = format!("doc.state.task.{repo_key}.{issue}");
        return match hub.doc_get(&key).await {
            Ok(Some(doc)) if crate::schema::accepts("doc.state.task.v1", &doc.value) => {
                PrTask::Known(
                    task_matches_pr(&doc.value, repo, number, head, Some(issue))
                        .then_some(doc.value),
                )
            }
            Ok(Some(_)) => {
                tracing::warn!(doc = key, "PR task state does not match doc.state.task.v1");
                PrTask::Uncertain
            }
            Ok(None) => PrTask::Known(None),
            Err(why) => {
                tracing::warn!(doc = key, "could not read PR task state: {why}");
                PrTask::Uncertain
            }
        };
    }
    let prefix = format!("doc.state.task.{repo_key}.");
    let mut from: Option<String> = None;
    let mut matched = None;
    loop {
        let part = match hub.doc_keys_from(&prefix, from.as_deref()).await {
            Ok(part) => part,
            Err(why) => {
                tracing::warn!(prefix, "could not list PR task state: {why}");
                return PrTask::Uncertain;
            }
        };
        let mut keys = part.names;
        keys.sort();
        for key in keys {
            match hub.doc_get(&key).await {
                Ok(Some(doc)) if crate::schema::accepts("doc.state.task.v1", &doc.value) => {
                    if task_matches_pr(&doc.value, repo, number, head, None) {
                        matched = Some(doc.value);
                    }
                }
                Ok(Some(_)) => {
                    // Without `pr.task.issue`, any invalid or unreadable task in the repo could
                    // carry this PR number and head (matching `watcher`'s uncertainty scope).
                    tracing::warn!(doc = key, "PR task state does not match doc.state.task.v1");
                    return PrTask::Uncertain;
                }
                Ok(None) => {}
                Err(why) => {
                    tracing::warn!(doc = key, "could not read PR task state: {why}");
                    return PrTask::Uncertain;
                }
            }
        }
        from = part.next;
        if from.is_none() {
            break;
        }
    }
    PrTask::Known(matched)
}

/// Check current `doc.state.*` evidence for a queued reminder, falling back to
/// `ledger.active` only for legacy items serialized without `target`.
pub async fn check_ref(
    hub: &dyn Hub,
    stall_ref: &StallRef,
    ledger: Option<&Ledger>,
    rules: &Value,
) -> hub::Result<StateCheck> {
    let legacy = ledger
        .and_then(|l| l.active.get(&stall_ref.key))
        .filter(|_| stall_ref.target.is_none());
    let (target, named_ids, state_backed) = match legacy {
        Some(e) => (&e.target, e.named_ids.as_slice(), e.state_backed),
        None => (
            &stall_ref.target,
            stall_ref.named_ids.as_slice(),
            stall_ref.state_backed,
        ),
    };
    check_target(hub, target, named_ids, state_backed, rules).await
}

/// Check current `doc.state.*` evidence for a stall target (used for both active ledger
/// entries and queued reminders reconciled independently of `doc.notifier.stalls`).
pub async fn check_target(
    hub: &dyn Hub,
    target: &StateTarget,
    named_ids: &[String],
    state_backed: bool,
    rules: &Value,
) -> hub::Result<StateCheck> {
    let Some(doc_key) = target.doc_key() else {
        return Ok(StateCheck::Unknown);
    };
    let doc = match hub.doc_get(doc_key).await {
        Ok(Some(doc)) => doc,
        Ok(None) => {
            return Ok(
                if state_backed || matches!(target, StateTarget::TrainHeld { .. }) {
                    StateCheck::Resolved
                } else {
                    StateCheck::Unknown
                },
            );
        }
        Err(HubError::Invalid(why)) => {
            tracing::warn!(doc = doc_key, "could not read stall state: {why}");
            return Ok(StateCheck::Uncertain);
        }
        Err(why) if matches!(target, StateTarget::TrainHeld { .. }) => {
            tracing::warn!(doc = doc_key, "could not read held train state: {why}");
            return Ok(StateCheck::Uncertain);
        }
        Err(e) => return Err(e),
    };
    let v = &doc.value;
    const HOST_VERSIONS: [&str; 2] = ["doc.state.host.v1", "doc.state.host.v2"];
    let schema_ok = match target {
        StateTarget::PrReady { .. } | StateTarget::PrGate { .. } => {
            crate::schema::accepts("doc.state.pr.v1", v)
        }
        StateTarget::SeatNotRun { .. }
        | StateTarget::SeatBoundAfterTask { .. }
        | StateTarget::SeatHandover { .. } => crate::schema::accepts("doc.state.seat.v2", v),
        StateTarget::HostDisk { .. } | StateTarget::HostReboot { .. } => {
            HOST_VERSIONS.iter().any(|id| crate::schema::accepts(id, v))
        }
        StateTarget::TaskUnbound { .. } => crate::schema::accepts("doc.state.task.v1", v),
        StateTarget::TrainHeld { .. } | StateTarget::None => true,
    };
    if !schema_ok {
        tracing::warn!(doc = doc_key, "stall state does not match its schema");
        return Ok(StateCheck::Uncertain);
    }
    let active_plain = || StateCheck::Active {
        detail: None,
        suffix: None,
        live_fields: BTreeMap::new(),
    };
    let state = match target {
        StateTarget::PrReady {
            head, on, since, ..
        } => {
            if v["head"].as_str() != Some(head.as_str()) || v["draft"].as_bool() == Some(true) {
                StateCheck::Resolved
            } else {
                match pr_task(hub, v, head).await {
                    PrTask::Uncertain => StateCheck::Uncertain,
                    PrTask::Known(task) => {
                        let task = task.as_ref().unwrap_or(&Value::Null);
                        let same_since = |w: &Value| {
                            since.is_empty() || w["since"].as_str() == Some(since.as_str())
                        };
                        if ready_wait(v, task, on).is_some_and(same_since) {
                            active_plain()
                        } else {
                            StateCheck::Resolved
                        }
                    }
                }
            }
        }
        StateTarget::PrGate {
            repo,
            pr,
            head,
            main,
            ..
        } => {
            let w = &v["waits"];
            let same_attempt = v["head"].as_str() == Some(head.as_str())
                && w["on"] == "gate"
                && w["result"] == "not-run"
                && w["main"].as_str() == Some(main.as_str());
            if !same_attempt {
                StateCheck::Resolved
            } else {
                let mut live_platforms: Vec<&str> = Vec::new();
                if let Some(items) = w["platforms"].as_array() {
                    for item in items {
                        let id = item["id"].as_str().unwrap_or_default();
                        let matched = named_ids.is_empty() || named_ids.iter().any(|n| n == id);
                        if matched
                            && let Some(p) = item["platform"].as_str()
                            && !live_platforms.contains(&p)
                        {
                            live_platforms.push(p);
                        }
                    }
                }
                if live_platforms.is_empty() {
                    StateCheck::Resolved
                } else {
                    let since = w["since"].as_str().unwrap_or_default();
                    let reconciled = format!(
                        "{repo}#{pr} gate not run ({}) since {since}",
                        live_platforms.join(", ")
                    );
                    StateCheck::Active {
                        detail: Some(reconciled),
                        suffix: None,
                        live_fields: BTreeMap::new(),
                    }
                }
            }
        }
        StateTarget::SeatNotRun {
            on, work_id, since, ..
        } => {
            let w = &v["waits"];
            let id_field = if on == "build" { "build_id" } else { "run_id" };
            if w["on"].as_str() == Some(on.as_str())
                && w["result"] == "not-run"
                && w[id_field].as_str() == Some(work_id.as_str())
                && w["since"].as_str() == Some(since.as_str())
            {
                active_plain()
            } else {
                StateCheck::Resolved
            }
        }
        StateTarget::SeatBoundAfterTask { .. } => {
            // `fleet.rs` removes released copies from `pending` while keeping `state = "cleared"`.
            // Clearing is over when `state` is `cleared` or `released` and `pending` is empty.
            let cleared = matches!(v["state"].as_str(), Some("cleared" | "released"));
            let no_pending = v["pending"].as_array().is_none_or(Vec::is_empty);
            if cleared && no_pending {
                StateCheck::Resolved
            } else {
                active_plain()
            }
        }
        StateTarget::SeatHandover { to, .. } => {
            // `evt.coordinator.decision` replaces `binding` with `{ number, host, model, account }`
            // while retaining the old state (`units/state/src/fleet.rs:363-384`). Only
            // `evt.bridge.seat` `bound` adds confirmation fields (`level` or `kept`), which
            // `fleet.rs` preserves across subsequent states (`busy`, `idle`, `waiting`, `held`,
            // `limited`, `stopped`, `off`). Clearing or releasing also ends an open handover.
            let cleared = matches!(v["state"].as_str(), Some("cleared" | "released"));
            let reached = v["binding"]["number"].as_u64().is_some_and(|n| n >= *to);
            let confirmed = v["binding"]["level"].is_string() || v["binding"]["kept"].is_boolean();
            if cleared || (reached && confirmed) {
                StateCheck::Resolved
            } else {
                active_plain()
            }
        }
        StateTarget::HostDisk {
            host,
            level,
            min_free_gb,
            ..
        } => {
            let min = v["min_free_gb"]
                .as_u64()
                .or(*min_free_gb)
                .or_else(|| rules["stall_limits"]["min_free_gb"].as_u64());
            let measured = v["free_measured"].as_bool();
            let free = v["work_root_free_gb"].as_u64();
            match (measured, free, min) {
                (Some(true), Some(free), Some(min)) if min > 0 => {
                    let current = if free < min {
                        Some("critical")
                    } else if free < min.saturating_mul(2) {
                        Some("low")
                    } else {
                        None
                    };
                    if current == Some(level.as_str()) {
                        let name = if host.is_empty() {
                            v["host"].as_str().unwrap_or_default()
                        } else {
                            host.as_str()
                        };
                        let detail = (!name.is_empty())
                            .then(|| format!("{name} disk {level} ({free} GB free, min {min} GB)"));
                        let live_fields = BTreeMap::from([
                            ("free_gb".into(), free.to_string()),
                            ("min_free_gb".into(), min.to_string()),
                        ]);
                        StateCheck::Active {
                            detail,
                            suffix: None,
                            live_fields,
                        }
                    } else {
                        StateCheck::Resolved
                    }
                }
                _ => StateCheck::Unknown,
            }
        }
        StateTarget::HostReboot { boot, .. } => {
            let Some(cur_boot) = v["boot"].as_str() else {
                return Ok(StateCheck::Unknown);
            };
            if cur_boot != boot {
                StateCheck::Resolved
            } else if v["drain"]["boot"].as_str() == Some(boot.as_str())
                && v["drain"]["outcome"] == "stopped"
            {
                active_plain()
            } else {
                StateCheck::Resolved
            }
        }
        StateTarget::TaskUnbound { role, .. } => {
            let closed = v.get("closed_at").is_some_and(|c| !c.is_null());
            let landed = v.get("landed").is_some_and(|l| !l.is_null());
            let done = v["state"]["name"] == "DONE";
            let bound = v["workers"].as_array().is_some_and(|workers| {
                workers
                    .iter()
                    .any(|w| w["worker"]["role"].as_str() == Some(role.as_str()))
            });
            if closed || landed || done || bound {
                StateCheck::Resolved
            } else {
                active_plain()
            }
        }
        StateTarget::TrainHeld {
            repo,
            since,
            spent,
            next,
            figure,
            ..
        } => {
            if !crate::schema::accepts("doc.lander.held.v1", v)
                || check_train_held(v).is_err()
                || v["repo"].as_str() != Some(repo.as_str())
            {
                tracing::warn!(doc = doc_key, "held train state is not doc.lander.held.v1");
                StateCheck::Uncertain
            } else if v["since"].as_str() == Some(since.as_str())
                && v["spent"].as_u64() == Some(*spent)
                && v["next"].as_u64() == Some(*next)
                && v["figure"].as_u64() == Some(*figure)
            {
                let command = hgl_ai_kit::redact::redact(text(v, "command"));
                StateCheck::Active {
                    detail: Some(train_held_detail(v)),
                    suffix: Some(format!("To go on: {command}")),
                    live_fields: BTreeMap::new(),
                }
            } else {
                StateCheck::Resolved
            }
        }
        StateTarget::None => StateCheck::Unknown,
    };
    Ok(state)
}

/// Commit a processed `watch` tick: remove resolved stalls, reset the cycle flag on those
/// still active, and record the latest item id and next repeat waits for pushed stalls.
pub async fn finish_tick(
    hub: &dyn Hub,
    tick_id: &str,
    at: Time,
    resolved: &BTreeSet<String>,
    pushed: &BTreeMap<String, String>,
    rules: &Value,
    tuning: &Tuning,
) -> hub::Result<()> {
    change(hub, None, |ledger| {
        if ledger.seen_ticks.iter().any(|id| id == tick_id) {
            return false;
        }
        push_capped(&mut ledger.seen_ticks, tick_id.to_owned(), KEPT);
        ledger.active.retain(|k, _| !resolved.contains(k));
        ledger.evicted.retain(|k| !resolved.contains(k));
        for (k, entry) in &mut ledger.active {
            entry.seen_in_cycle = false;
            if let Some(item_id) = pushed.get(k) {
                entry.pushed = entry.pushed.saturating_add(1);
                entry.last_pushed = at;
                entry.last_item = item_id.clone();
                let rule_every = rule_every_secs(rules, &entry.kind);
                let wait = tuning.stall_backoff(entry.pushed, rule_every);
                entry.next_push = add_wait(at, wait);
            }
        }
        true
    })
    .await
    .map(drop)
}

/// Health check for active stall tracking. Warns if active entries were ever evicted
/// when `doc.notifier.stalls` hit the hub size cap.
pub async fn check(hub: &dyn Hub) -> Check {
    match load(hub).await {
        Ok((ledger, _)) => {
            let summary = match ledger.active.len() {
                0 => "no active stall".to_owned(),
                1 => "1 active stall tracked for re-notification".to_owned(),
                n => format!("{n} active stalls tracked for re-notification"),
            };
            if ledger.dropped > 0 {
                let dropped = ledger.dropped;
                Check::warn(
                    "stalls",
                    format!("{summary}; {dropped} dropped when {RECORD} was full"),
                    format!("inspect {RECORD}"),
                )
            } else {
                Check::ok("stalls", summary)
            }
        }
        Err(why) => Check::warn("stalls", why.to_string(), format!("inspect {RECORD}")),
    }
}

/// Deterministic item id for a stall re-pushed on `tick_id` (valid `doc.notifier.item.v1` id).
pub fn reminder_id(tick_id: &str, stall_key: &str) -> String {
    let digest = sha256_hex(format!("{tick_id}\0{stall_key}").as_bytes());
    format!("stall-{}", &digest[..16])
}

/// Parse a `doc.rules.stall_limits` duration (`<digits>[s|m|h|d]`) into positive seconds.
pub fn parse_duration(s: &str) -> Option<u64> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let (digits, mult) = match s.as_bytes().last() {
        Some(b's') => (&s[..s.len() - 1], 1_u64),
        Some(b'm') => (&s[..s.len() - 1], 60_u64),
        Some(b'h') => (&s[..s.len() - 1], 3600_u64),
        Some(b'd') => (&s[..s.len() - 1], 86_400_u64),
        _ => (s, 1_u64),
    };
    let n: u64 = digits.parse().ok()?;
    let secs = n.checked_mul(mult)?;
    (secs > 0).then_some(secs)
}

/// Per-kind repeat interval from `doc.rules.stall_limits`, where the rules name one.
pub fn rule_every_secs(rules: &Value, kind: &str) -> Option<u64> {
    let limits = rules.get("stall_limits")?;
    let field = match kind {
        "disk" => "disk_alert_every",
        "unread_inbox" => "controller_inbox_alert_every",
        BUCKET => "bucket_alert_every",
        _ => return None,
    };
    parse_duration(limits.get(field)?.as_str()?)
}

fn bucket_every_secs(rules: &Value) -> u64 {
    rule_every_secs(rules, BUCKET).unwrap_or(BUCKET_EVERY_SECS)
}

fn raw_scalar(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Bool(_) | Value::Number(_) => Some(v.to_string()),
        _ => None,
    }
}

/// Extract canonical scalar fields for `urgent` rule matching within a strict per-stall
/// byte budget (`MAX_FIELDS_BYTES`). Considers every row whose non-live predicates match
/// (`Row::matches_static`), so rows that become applicable after `free_gb`/`min_free_gb`
/// changes retain their non-measured fields too. When fields overflow `MAX_FIELDS_BYTES`,
/// ALL statically-matching rows' exact 16-hex digests are sorted and packed into
/// `packed_rows` for content-addressed storage in `doc.notifier.stall-rows.<id>`.
pub(crate) fn extract_fields(body: &Value, rows: &[Row]) -> FieldSnapshot {
    let Some(map) = body.as_object() else {
        return FieldSnapshot {
            fields: BTreeMap::new(),
            complete: true,
            packed_rows: None,
        };
    };
    let is_disk = body["kind"] == "disk";
    let static_matches: Vec<&Row> = rows
        .iter()
        .filter(|r| r.matches_static(KIND, body))
        .collect();
    let mut out = BTreeMap::new();
    let mut used = 0_usize;
    let mut complete = true;
    // Always preserve `kind` and the event's own live-measured disk fields first so
    // fallback matching knows `is_disk` and never drops `free_gb`/`min_free_gb` when
    // `doc.state.host` is absent.
    for name in ["kind", "free_gb", "min_free_gb"] {
        if let Some(val) = map.get(name).and_then(raw_scalar) {
            let key = canonical_token(name);
            let canon = canonical_token(&val);
            let cost = key.len() + canon.len();
            if used + cost <= MAX_FIELDS_BYTES {
                out.insert(key, canon);
                used += cost;
            }
        }
    }
    for row in &static_matches {
        for name in row.when_fields() {
            let key = canonical_token(name);
            if out.contains_key(&key) {
                continue;
            }
            let Some(val) = map.get(name).and_then(raw_scalar) else {
                continue;
            };
            let canon = canonical_token(&val);
            let cost = key.len() + canon.len();
            if used + cost <= MAX_FIELDS_BYTES {
                out.insert(key, canon);
                used += cost;
            } else {
                complete = false;
            }
        }
    }
    for name in CORE_FIELDS {
        let key = canonical_token(name);
        if out.contains_key(&key) {
            continue;
        }
        let Some(val) = map.get(name).and_then(raw_scalar) else {
            continue;
        };
        let canon = canonical_token(&val);
        let cost = key.len() + canon.len();
        if used + cost <= MAX_FIELDS_BYTES {
            out.insert(key, canon);
            used += cost;
        }
    }
    let packed_rows = (!complete).then(|| {
        let tags = static_matches
            .iter()
            .map(|r| r.static_digest_hex(is_disk)[..16].to_owned())
            .collect();
        pack_tags(tags)
    });
    FieldSnapshot {
        fields: out,
        complete,
        packed_rows,
    }
}

fn seat_doc_key(b: &Value, field: &str) -> Option<String> {
    if let Some(seat) = b[field].as_str() {
        return Some(format!("doc.state.seat.{}", key_token(seat).ok()?));
    }
    let parts = &b[field];
    match text(parts, "kind") {
        "worker" => {
            let role = key_token(text(parts, "role")).ok()?;
            let repo = key_token(text(parts, "repo")).ok()?;
            let issue = parts["issue"].as_u64()?;
            Some(format!("doc.state.seat.worker.{role}.{repo}.{issue}"))
        }
        "control" => {
            let name = key_token(text(parts, "name")).ok()?;
            Some(format!("doc.state.seat.control.{name}"))
        }
        "topic" => {
            let name = key_token(text(parts, "name")).ok()?;
            let repo = key_token(text(parts, "repo")).ok()?;
            let issue = parts["issue"].as_u64()?;
            Some(format!("doc.state.seat.topic.{name}.{repo}.{issue}"))
        }
        _ => None,
    }
}

pub(crate) fn state_target(b: &Value) -> StateTarget {
    match text(b, "kind") {
        "ready_stalled" => {
            let Ok(repo) = key_token(text(b, "repo")) else {
                return StateTarget::None;
            };
            let Some(pr) = b["pr"].as_u64() else {
                return StateTarget::None;
            };
            let on = match text(b, "on") {
                "" => "review",
                on => on,
            };
            StateTarget::PrReady {
                doc_key: format!("doc.state.pr.{repo}.{pr}"),
                head: text(b, "head").to_owned(),
                on: on.to_owned(),
                since: text(b, "since").to_owned(),
            }
        }
        "not_run_wait" => match text(b, "target") {
            "gate" => {
                let raw_repo = text(b, "repo");
                let Ok(repo) = key_token(raw_repo) else {
                    return StateTarget::None;
                };
                let Some(pr) = b["pr"].as_u64() else {
                    return StateTarget::None;
                };
                StateTarget::PrGate {
                    doc_key: format!("doc.state.pr.{repo}.{pr}"),
                    repo: raw_repo.to_owned(),
                    pr,
                    head: text(b, "head").to_owned(),
                    main: text(b, "main").to_owned(),
                }
            }
            "build" => {
                let doc_key = seat_doc_key(b, "seat").or_else(|| seat_doc_key(b, "parts"));
                let Some(doc_key) = doc_key else {
                    return StateTarget::None;
                };
                StateTarget::SeatNotRun {
                    doc_key,
                    on: "build".into(),
                    work_id: text(b, "build_id").to_owned(),
                    since: text(b, "since").to_owned(),
                }
            }
            "run" => {
                let doc_key = seat_doc_key(b, "seat").or_else(|| seat_doc_key(b, "parts"));
                let Some(doc_key) = doc_key else {
                    return StateTarget::None;
                };
                StateTarget::SeatNotRun {
                    doc_key,
                    on: "test".into(),
                    work_id: text(b, "run_id").to_owned(),
                    since: text(b, "since").to_owned(),
                }
            }
            _ => StateTarget::None,
        },
        "bound_after_task" => match seat_doc_key(b, "worker") {
            Some(doc_key) => StateTarget::SeatBoundAfterTask { doc_key },
            None => StateTarget::None,
        },
        "handover_open" => match (seat_doc_key(b, "worker"), b["to"].as_u64()) {
            (Some(doc_key), Some(to)) => StateTarget::SeatHandover { doc_key, to },
            _ => StateTarget::None,
        },
        "disk" => {
            let raw_host = text(b, "host");
            match key_token(raw_host) {
                Ok(host) => StateTarget::HostDisk {
                    doc_key: format!("doc.state.host.{host}"),
                    host: raw_host.to_owned(),
                    level: text(b, "level").to_owned(),
                    min_free_gb: b["min_free_gb"].as_u64(),
                },
                Err(_) => StateTarget::None,
            }
        }
        "reboot_pending" => match (key_token(text(b, "host")), b["boot"].as_str()) {
            (Ok(host), Some(boot)) if !boot.is_empty() && boot.len() <= 128 => {
                StateTarget::HostReboot {
                    doc_key: format!("doc.state.host.{host}"),
                    boot: boot.to_owned(),
                }
            }
            _ => StateTarget::None,
        },
        "unbound_work" => {
            let repo = key_token(text(&b["task"], "repo"));
            let issue = b["task"]["issue"].as_u64();
            match (repo, issue) {
                (Ok(repo), Some(issue)) => StateTarget::TaskUnbound {
                    doc_key: format!("doc.state.task.{repo}.{issue}"),
                    role: text(b, "role").to_owned(),
                },
                _ => StateTarget::None,
            }
        }
        TRAIN_HELD => {
            let raw_repo = text(b, "repo");
            match (
                key_token(raw_repo),
                b["spent"].as_u64(),
                b["next"].as_u64(),
                b["figure"].as_u64(),
            ) {
                (Ok(repo), Some(spent), Some(next), Some(figure)) => StateTarget::TrainHeld {
                    doc_key: format!("doc.lander.held.{repo}"),
                    repo: raw_repo.to_owned(),
                    since: text(b, "since").to_owned(),
                    spent,
                    next,
                    figure,
                },
                _ => StateTarget::None,
            }
        }
        _ => StateTarget::None,
    }
}

fn bound_opt(s: Option<&str>, max: usize) -> Option<String> {
    s.filter(|s| s.len() <= max).map(str::to_owned)
}

fn strip_about(a: &About) -> About {
    About {
        repo: bound_opt(a.repo.as_deref(), 128),
        issue: a.issue,
        pr: a.pr,
        head: bound_opt(a.head.as_deref(), 64),
        ask: bound_opt(a.ask.as_deref(), 160),
        ..About::default()
    }
}

/// What the stall is about, stripped of unknown `extra` fields and falling back to
/// `body.task` or `body.repo`/`body.pr` when the envelope omits `about`.
pub fn about(msg: &Message) -> Option<About> {
    if let Some(a) = &msg.env.about
        && (a.ask.is_some() || a.pr.is_some() || a.issue.is_some())
    {
        return Some(strip_about(a));
    }
    let b = &msg.body;
    if let (Some(repo), Some(issue)) = (b["task"]["repo"].as_str(), b["task"]["issue"].as_u64()) {
        return Some(About {
            repo: bound_opt(Some(repo), 128),
            issue: Some(issue),
            ..About::default()
        });
    }
    if let (Some(repo), Some(pr)) = (b["repo"].as_str(), b["pr"].as_u64()) {
        return Some(About {
            repo: bound_opt(Some(repo), 128),
            pr: Some(pr),
            head: bound_opt(b["head"].as_str(), 64),
            ..About::default()
        });
    }
    if text(b, "kind") == WAIT_OVERDUE {
        let item = &b["item"];
        if let (Some(repo), Some(issue)) = (
            item["task"]["repo"].as_str(),
            item["task"]["issue"].as_u64(),
        ) {
            return Some(About {
                repo: bound_opt(Some(repo), 128),
                issue: Some(issue),
                ..About::default()
            });
        }
        if let (Some(repo), Some(pr)) = (item["pull"]["repo"].as_str(), item["pull"]["pr"].as_u64())
        {
            return Some(About {
                repo: bound_opt(Some(repo), 128),
                pr: Some(pr),
                ..About::default()
            });
        }
        if let Some(repo) = item["pass"]["repo"].as_str() {
            return Some(About {
                repo: bound_opt(Some(repo), 128),
                ..About::default()
            });
        }
    }
    msg.env.about.as_ref().map(strip_about)
}

fn text<'a>(v: &'a Value, field: &str) -> &'a str {
    v[field].as_str().unwrap_or_default()
}

fn num(v: &Value, field: &str) -> String {
    v[field]
        .as_u64()
        .map(|n| n.to_string())
        .or_else(|| v[field].as_i64().map(|n| n.to_string()))
        .unwrap_or_default()
}

fn seat_parts_key(v: &Value) -> String {
    match text(v, "kind") {
        "worker" => format!(
            "worker:{}:{}#{}",
            text(v, "role"),
            text(v, "repo"),
            num(v, "issue")
        ),
        "control" => format!("control:{}", text(v, "name")),
        "topic" => format!(
            "topic:{}:{}#{}",
            text(v, "name"),
            text(v, "repo"),
            num(v, "issue")
        ),
        other => other.to_owned(),
    }
}

fn seat_parts_display(v: &Value) -> String {
    match text(v, "kind") {
        "worker" => format!(
            "{}-{}#{}",
            text(v, "role"),
            text(v, "repo"),
            num(v, "issue")
        ),
        "control" => text(v, "name").to_owned(),
        "topic" => format!(
            "{}-{}#{}",
            text(v, "name"),
            text(v, "repo"),
            num(v, "issue")
        ),
        other => other.to_owned(),
    }
}

/// Canonical deduplication key for an `evt.watcher.stall` body, naming the stalled thing
/// rather than moving counters or event ids. From v10 on, uses the event's own `key`.
/// For earlier versions, includes `since` for `ready_stalled`, `reader_stopped` and
/// `not_run_wait` build/run so a fresh wait alerts immediately; gate stalls key by
/// `(repo, pr, head, main)` and track `named_ids`; `turns_at_limit` keys by the turn that
/// reached the number.
pub fn key(b: &Value) -> String {
    if let Some(k) = b["key"].as_str().filter(|k| !k.is_empty()) {
        return short(k.to_owned());
    }
    let raw = match text(b, "kind") {
        "nightly" => format!(
            "nightly:{}:{}:{}:{}",
            text(b, "repo"),
            num(b, "due"),
            text(b, "platform"),
            text(b, "problem")
        ),
        "missing_bridge" => format!("missing_bridge:{}", text(b, "host")),
        "stale_bridge" => format!("stale_bridge:{}", text(b, "host")),
        "stuck_bridge" => format!("stuck_bridge:{}:{}", text(b, "host"), text(b, "instance")),
        "unreachable_builder" => format!("unreachable_builder:{}", text(b, "builder")),
        "non_active_builder" => format!("non_active_builder:{}", text(b, "builder")),
        "builder_restarts" => format!("builder_restarts:{}", text(b, "builder")),
        "shutdown_requeues" => format!("shutdown_requeues:{}", text(b, "builder")),
        "queued_build" => format!("queued_build:{}", text(b, "build_id")),
        "overdue_build" => format!(
            "overdue_build:{}:{}",
            text(b, "builder"),
            text(b, "build_id")
        ),
        "idle_priority_seat" | "priority_activity_unknown" => {
            format!("priority:{}", text(b, "incident"))
        }
        "dispatch_idle" => format!(
            "dispatch_idle:{}:{}",
            text(b, "seat"),
            text(&b["limit"], "name")
        ),
        "priority_evidence_unavailable" => {
            format!("priority_evidence_unavailable:{}", text(b, "reference"))
        }
        "disk" => format!("disk:{}:{}", text(b, "host"), text(b, "level")),
        "ready_stalled" => {
            let on = match text(b, "on") {
                "" => "review",
                on => on,
            };
            format!(
                "ready_stalled:{}#{}:{}:{on}:{}",
                text(b, "repo"),
                num(b, "pr"),
                text(b, "head"),
                text(b, "since")
            )
        }
        "unread_inbox" => format!("unread_inbox:{}", text(b, "seat")),
        "schedule_missed" => format!("schedule_missed:{}", text(b, "schedule")),
        "scheduler_stale" => "scheduler_stale".into(),
        "reader_stopped" => {
            let wait = [
                text(b, "service"),
                text(b, "stream"),
                text(b, "reader"),
                text(b, "since"),
            ];
            format!(
                "reader_stopped:{}",
                serde_json::to_string(&wait).expect("reader wait fields are strings")
            )
        }
        "restart_hold" => format!("restart_hold:{}:{}", text(b, "host"), num(b, "hold")),
        "reboot_pending" => format!("reboot_pending:{}", text(b, "host")),
        "not_run_wait" => match text(b, "target") {
            "build" => {
                let who = match b["seat"].as_str() {
                    Some(seat) => seat.to_owned(),
                    None => seat_parts_key(&b["parts"]),
                };
                format!(
                    "not_run_wait:build:{who}:{}:{}",
                    text(b, "build_id"),
                    text(b, "since")
                )
            }
            "run" => {
                let who = match b["seat"].as_str() {
                    Some(seat) => seat.to_owned(),
                    None => seat_parts_key(&b["parts"]),
                };
                format!(
                    "not_run_wait:run:{who}:{}:{}",
                    text(b, "run_id"),
                    text(b, "since")
                )
            }
            "gate" => format!(
                "not_run_wait:gate:{}#{}:{}:{}",
                text(b, "repo"),
                num(b, "pr"),
                text(b, "head"),
                text(b, "main")
            ),
            other => format!("not_run_wait:{other}"),
        },
        "forge_aside" => format!("forge_aside:{}", text(b, "message")),
        "unbound_work" => format!(
            "unbound_work:{}#{}:{}",
            text(&b["task"], "repo"),
            num(&b["task"], "issue"),
            text(b, "role")
        ),
        "bound_after_task" => format!("bound_after_task:{}", seat_parts_key(&b["worker"])),
        "handover_open" => format!(
            "handover_open:{}:{}",
            seat_parts_key(&b["worker"]),
            num(b, "to")
        ),
        "round_end_owed" => format!(
            "round_end_owed:{}:{}",
            seat_parts_key(&b["worker"]),
            num(b, "binding")
        ),
        "version_drift" => format!("version_drift:{}:{}", text(b, "unit"), text(b, "since")),
        "test_queue_idle" => format!("test_queue_idle:{}:{}", text(b, "host"), text(b, "since")),
        "train_held" => format!(
            "train_held:{}:{}:{}:{}:{}",
            text(b, "repo"),
            text(b, "since"),
            num(b, "spent"),
            num(b, "next"),
            num(b, "figure")
        ),
        BUCKET => format!("{BUCKET}:{}:{}", text(b, "unit"), text(&b["limit"], "name")),
        HUB_STORE => format!("{HUB_STORE}:{}:{}", text(b, "store"), text(b, "level")),
        // Two crossings can fall in one second, so `since` is no key.
        "turns_at_limit" => format!("turns_at_limit:{}:{}", text(b, "host"), text(b, "turn")),
        other => format!("other:{other}"),
    };
    short(raw)
}

/// Reader checks shared by `evt.watcher.stall` (`train_held`) and `doc.lander.held.v1`.
pub fn check_train_held(b: &Value) -> Result<(), &'static str> {
    let members_arr = b["members"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let members: BTreeSet<_> = members_arr.iter().map(Value::as_u64).collect();
    if members.len() != members_arr.len() {
        return Err("a member is named twice");
    }
    let [spent, next, figure] =
        ["spent", "next", "figure"].map(|f| b[f].as_u64().unwrap_or_default());
    if figure != 0 && next == 0 {
        return Err("next is zero with a non-zero figure");
    }
    if figure != 0 && u128::from(spent) + u128::from(next) <= u128::from(figure) {
        return Err("the next step fits in the figure");
    }
    Ok(())
}

/// Format a stall reminder title, keeping any un-truncated suffix line (e.g. a `train_held`
/// command) whole on its own line below the bounded title.
pub(crate) fn reminder_title(detail: &str, suffix: Option<&str>, max: usize) -> String {
    let head = shown(&format!("stall still open: {detail}"), max);
    match suffix {
        Some(line) => format!("{head}\n{line}"),
        None => head,
    }
}

/// Optional un-truncated suffix line for a stall event body (`train_held`'s command or
/// `wait_overdue`'s `way`).
pub(crate) fn suffix_for(b: &Value) -> Option<String> {
    match text(b, "kind") {
        TRAIN_HELD => {
            let command = hgl_ai_kit::redact::redact(text(b, "command"));
            Some(format!("To go on: {command}"))
        }
        WAIT_OVERDUE => b["way"].as_str().and_then(|way| {
            let way = shown(way, usize::MAX);
            (!way.is_empty()).then(|| format!("To go on: {way}"))
        }),
        _ => None,
    }
}

/// Human-readable one-line title for an `evt.watcher.stall` body (before masking/cutting).
pub fn title(on: &str, b: &Value, repeat: bool) -> String {
    let prefix = if repeat { "stall still open" } else { "stall" };
    format!("{prefix}: {}", detail(on, b))
}

/// What a channel delivers of a stall: its title within `max` characters. Where the tasks of
/// `turns_at_limit` or the streams of `hub_store` do not fit there, they follow whole on a line
/// of their own, as many as a channel takes with `link` and the longest message of the deputy.
/// The rest is counted, for tasks with the command that shows all. The command of a `train_held`
/// or `way` of a `wait_overdue` has its own line, whole.
pub(crate) fn message(on: &str, b: &Value, repeat: bool, max: usize, link: &str) -> String {
    let line = title(on, b, repeat);
    let (field, heading, show, all): (_, _, fn(&Value) -> String, _) = match text(b, "kind") {
        "train_held" => {
            // One line by its schema. Its spaces can be part of an argument.
            let command = hgl_ai_kit::redact::redact(text(b, "command"));
            return format!("{}\nTo go on: {command}", shown(&line, max));
        }
        WAIT_OVERDUE => {
            return match suffix_for(b) {
                Some(suffix) => format!("{}\n{suffix}", shown(&line, max)),
                None => shown(&line, max),
            };
        }
        "turns_at_limit" => {
            let all = format!("more, see hgl-ai notifier tasks {}", told_id(b));
            ("tasks", "Tasks", task_display, all)
        }
        HUB_STORE => ("largest", "Largest streams", stream_display, "more".into()),
        _ => return shown(&line, max),
    };
    let items = b[field].as_array().map(Vec::as_slice).unwrap_or_default();
    if items.is_empty() || shown(&line, usize::MAX).chars().count() <= max {
        return shown(&line, max);
    }
    let mut bare = b.clone();
    bare[field] = json!([]);
    let mut out = format!("{}\n{heading}: ", shown(&title(on, &bare, repeat), max));
    // With the blank line under the deputy's message, and "and N " before `all`.
    let most = MOST_TEXT_BYTES.saturating_sub(link.len() + SAID_BYTES + 2 + all.len() + 30);
    for (n, item) in items.iter().enumerate() {
        let item = shown(&show(item), usize::MAX);
        let comma = if n == 0 { "" } else { ", " };
        if out.len() + comma.len() + item.len() > most {
            out += &format!("{comma}and {} {all}", items.len() - n);
            break;
        }
        out += &format!("{comma}{item}");
    }
    out
}

fn detail(on: &str, b: &Value) -> String {
    match text(b, "kind") {
        "reader_stopped" => {
            let mut service = text(b, "service").to_owned();
            if let Some(initial) = service.get_mut(..1) {
                initial.make_ascii_uppercase();
            }
            format!(
                "{service} reader stopped ({} waiting) since {}",
                num(b, "waiting"),
                text(b, "since")
            )
        }
        "nightly" => {
            let mut s = format!(
                "nightly {} {} {}",
                text(b, "repo"),
                text(b, "platform"),
                text(b, "problem")
            );
            if let Some(id) = b["build_id"].as_str() {
                s += &format!(", build {id}");
            }
            if let Some(reason) = b["refusal"].as_str() {
                s += &format!(": {reason}");
            }
            s
        }
        "missing_bridge" => {
            let host = text(b, "host");
            let seats = joined_list(&b["unserved_seats"]);
            if seats.is_empty() {
                format!("bridge {host} has no heartbeat")
            } else {
                format!("bridge {host} has no heartbeat (unserved: {seats})")
            }
        }
        "stale_bridge" => format!(
            "bridge {} heartbeat stale since {}",
            text(b, "host"),
            text(b, "last_heartbeat")
        ),
        "stuck_bridge" => {
            let state = if b["upgrading"] == true {
                "upgrading"
            } else {
                "draining"
            };
            format!(
                "bridge {}/{} stuck {state} since {}",
                text(b, "host"),
                text(b, "instance"),
                text(b, "since")
            )
        }
        "unreachable_builder" => format!("builder {} is unreachable", text(b, "builder")),
        "non_active_builder" => format!("builder {} is {}", text(b, "builder"), text(b, "state")),
        "builder_restarts" => format!("builder {} restarted repeatedly", text(b, "builder")),
        "shutdown_requeues" => {
            let n = b["build_ids"].as_array().map_or(0, Vec::len);
            format!(
                "builder {} requeued {n} build(s) after shutdown",
                text(b, "builder")
            )
        }
        "queued_build" => format!(
            "build {} queued on {} for {}s",
            text(b, "build_id"),
            text(b, "builder"),
            num(b, "elapsed_secs")
        ),
        "overdue_build" => format!(
            "build {} running on {} for {}s (limit {}s)",
            text(b, "build_id"),
            text(b, "builder"),
            num(b, "elapsed_secs"),
            num(b, "timeout_secs")
        ),
        "idle_priority_seat" => format!(
            "{} on {} idle on {} task {}#{} for {}s",
            text(b, "seat"),
            text(b, "host"),
            text(b, "priority"),
            text(&b["task"], "repo"),
            num(&b["task"], "issue"),
            num(b, "elapsed_secs")
        ),
        "dispatch_idle" => format!(
            "seat {} idle beside ready work since {}",
            text(b, "seat"),
            text(b, "since")
        ),
        "priority_activity_unknown" => format!(
            "{} on {} activity unknown on {} task {}#{}: {}",
            text(b, "seat"),
            text(b, "host"),
            text(b, "priority"),
            text(&b["task"], "repo"),
            num(&b["task"], "issue"),
            text(b, "reason")
        ),
        "priority_evidence_unavailable" => format!(
            "priority evidence unavailable for {}: {}",
            text(b, "reference"),
            text(b, "detail")
        ),
        "disk" => {
            let base = format!("{} disk {}", text(b, "host"), text(b, "level"));
            match (b["free_gb"].as_u64(), b["min_free_gb"].as_u64()) {
                (Some(free), Some(min)) => format!("{base} ({free} GB free, min {min} GB)"),
                (Some(free), None) => format!("{base} ({free} GB free)"),
                _ => base,
            }
        }
        "ready_stalled" => {
            let what = match text(b, "on") {
                "landing" => "landing",
                _ => "review",
            };
            format!(
                "{}#{} waiting on {what} since {}",
                text(b, "repo"),
                num(b, "pr"),
                text(b, "since")
            )
        }
        "unread_inbox" => match b["notes"].as_u64() {
            Some(notes) => format!(
                "{} has {notes} unread inbox note(s) since {}",
                text(b, "seat"),
                text(b, "since")
            ),
            None => format!(
                "{} has unread inbox since {}",
                text(b, "seat"),
                text(b, "since")
            ),
        },
        "schedule_missed" => format!(
            "schedule {} missed since {}",
            text(b, "schedule"),
            text(b, "since")
        ),
        "scheduler_stale" => match b["instance"].as_str() {
            Some(inst) => format!(
                "scheduler {inst} heartbeat stale since {}",
                text(b, "since")
            ),
            None => format!("no scheduler heartbeat since {}", text(b, "since")),
        },
        "restart_hold" => format!(
            "restart hold #{} on {} since {}",
            num(b, "hold"),
            text(b, "host"),
            text(b, "since")
        ),
        "reboot_pending" => format!(
            "host {} pending reboot since {}",
            text(b, "host"),
            text(b, "since")
        ),
        "not_run_wait" => match text(b, "target") {
            "build" => {
                let who = match b["seat"].as_str() {
                    Some(seat) => seat.to_owned(),
                    None => seat_parts_display(&b["parts"]),
                };
                format!(
                    "{who} waiting on not-run build {} since {}",
                    text(b, "build_id"),
                    text(b, "since")
                )
            }
            "run" => {
                let who = match b["seat"].as_str() {
                    Some(seat) => seat.to_owned(),
                    None => seat_parts_display(&b["parts"]),
                };
                format!(
                    "{who} waiting on not-run test run {} since {}",
                    text(b, "run_id"),
                    text(b, "since")
                )
            }
            "gate" => format!(
                "{}#{} gate not run ({}) since {}",
                text(b, "repo"),
                num(b, "pr"),
                joined_list(&b["platforms"]),
                text(b, "since")
            ),
            other => format!("not_run_wait {other} on {on}"),
        },
        "forge_aside" => format!(
            "forge record {} set aside since {}",
            text(b, "message"),
            text(b, "since")
        ),
        "unbound_work" => format!(
            "{}#{} waiting for {} worker since {}",
            text(&b["task"], "repo"),
            num(&b["task"], "issue"),
            text(b, "role"),
            text(b, "since")
        ),
        "bound_after_task" => format!(
            "{} still bound after task since {}",
            seat_parts_display(&b["worker"]),
            text(b, "since")
        ),
        "handover_open" => format!(
            "{} handover to {} (#{}) open since {}",
            seat_parts_display(&b["worker"]),
            text(b, "host"),
            num(b, "to"),
            text(b, "since")
        ),
        "round_end_owed" => format!(
            "{} round end owed on {} (binding #{}) since {}",
            seat_parts_display(&b["worker"]),
            text(b, "host"),
            num(b, "binding"),
            text(b, "since")
        ),
        "version_drift" => {
            let runs = |h: &Value| format!("{} {}", text(h, "host"), text(h, "version"));
            format!(
                "{} versions differ since {}: {}",
                text(b, "unit"),
                text(b, "since"),
                joined(&b["hosts"], runs)
            )
        }
        "test_queue_idle" => format!(
            "{} test run(s) waiting on {} beside {} free slot(s) since {}",
            num(b, "waiting"),
            text(b, "host"),
            num(b, "free"),
            text(b, "since")
        ),
        "turns_at_limit" => {
            let mut s = format!(
                "{} turn(s) on {} ended at the time limit within {} (number reached {})",
                num(b, "turns"),
                text(b, "host"),
                period(b["limit"]["seconds"].as_u64().unwrap_or_default()),
                text(b, "since")
            );
            let tasks = joined(&b["tasks"], task_display);
            if !tasks.is_empty() {
                s += &format!(": {tasks}");
            }
            s
        }
        TRAIN_HELD => train_held_detail(b),
        BUCKET => bucket_detail(b),
        HUB_STORE => hub_store(b),
        WAIT_OVERDUE => wait_overdue_detail(b),
        other => format!("{other} on {on}"),
    }
}

fn wait_item_key(item: &serde_json::Map<String, Value>) -> Result<Option<String>, &'static str> {
    let Some((kind, v)) = item.iter().next() else {
        return Err("item must have one key");
    };
    let tok = |s: &str| key_token(s).map_err(|_| "item key token is invalid");
    match kind.as_str() {
        "task" => {
            let repo = tok(text(v, "repo"))?;
            let issue = v["issue"].as_u64().ok_or("item task issue is invalid")?;
            Ok(Some(format!("task.{repo}.{issue}")))
        }
        "pull" => {
            let repo = tok(text(v, "repo"))?;
            let pr = v["pr"].as_u64().ok_or("item pull pr is invalid")?;
            Ok(Some(format!("pull.{repo}.{pr}")))
        }
        "message" => Ok(Some(format!("message.{}", tok(text(v, "id"))?))),
        "pass" => Ok(Some(format!("pass.{}", tok(text(v, "repo"))?))),
        _ => Ok(None),
    }
}

fn wait_item_display(item: &Value) -> String {
    let Some((kind, v)) = item.as_object().and_then(|m| m.iter().next()) else {
        return "other".into();
    };
    match kind.as_str() {
        "task" => format!("{}#{}", text(v, "repo"), num(v, "issue")),
        "pull" => format!("{}#{}", text(v, "repo"), num(v, "pr")),
        "message" => format!("message {}", text(v, "id")),
        "pass" => format!("pass {}", text(v, "repo")),
        _ => "other".into(),
    }
}

fn wait_debtor_display(owed_by: &Value) -> String {
    let Some((kind, v)) = owed_by.as_object().and_then(|m| m.iter().next()) else {
        return "other".into();
    };
    match kind.as_str() {
        "unit" => match v["host"].as_str() {
            Some(host) if !host.is_empty() => format!("{} on {host}", text(v, "name")),
            _ => text(v, "name").to_owned(),
        },
        "seat" => seat_parts_display(v),
        "owner" => "owner".into(),
        "operator" => "operator".into(),
        _ => "other".into(),
    }
}

fn wait_overdue_detail(b: &Value) -> String {
    let item = wait_item_display(&b["item"]);
    if text(b, "cause") == "unnamed" {
        return format!(
            "{item} ({}) has no wait record since {}",
            text(b, "unit"),
            text(b, "since")
        );
    }
    let debtor = wait_debtor_display(&b["owed_by"]);
    let timing = match text(b, "cause") {
        "old" => format!("since {}", text(b, "since")),
        _ => format!("due {}", text(b, "until")),
    };
    match b["says"].as_str() {
        Some(says) if !says.is_empty() => format!("{says} (owed by {debtor}, {timing})"),
        _ => format!(
            "{item} waiting on {} (owed by {debtor}, {timing})",
            text(b, "on")
        ),
    }
}

fn train_held_members(b: &Value) -> String {
    b["members"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_u64)
                .map(|n| format!("#{n}"))
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default()
}

pub(crate) fn train_held_detail(b: &Value) -> String {
    let mut out = format!(
        "{} train held by the red build limit since {}: {} spent, next step {}, limit {}",
        text(b, "repo"),
        text(b, "since"),
        num(b, "spent"),
        num(b, "next"),
        num(b, "figure")
    );
    let members = train_held_members(b);
    if !members.is_empty() {
        out += &format!(" ({members})");
    }
    out
}

pub(crate) fn bucket_detail(b: &Value) -> String {
    let limit = &b["limit"];
    let count = |v: &Value| grouped(v.as_u64().unwrap_or_default());
    let (size, most) = match text(limit, "name") {
        "bucket_keys" => (format!("{} keys", count(&b["keys"])), count(&limit["keys"])),
        _ => {
            // Rounded up, so that it is never shown as the limit itself.
            let tenths = b["bytes"].as_u64().unwrap_or_default().div_ceil(GB / 10);
            (
                format!("{}.{} GB", grouped(tenths / 10), tenths % 10),
                format!("{} GB", count(&limit["gb"])),
            )
        }
    };
    format!(
        "{} bucket has {size} (limit {most}) since {}",
        text(b, "unit"),
        text(b, "since")
    )
}

fn stream_display(stream: &Value) -> String {
    let (name, size) = stream_size(stream);
    format!("{name} {size}")
}

/// A stream's name, and its size as it is shown.
pub(crate) fn stream_size(stream: &Value) -> (String, String) {
    let bytes = stream["bytes"].as_u64().unwrap_or_default();
    (text(stream, "stream").to_owned(), size(bytes))
}

fn hub_store(b: &Value) -> String {
    let mut out = hub_store_use(b);
    let largest = joined(&b["largest"], stream_display);
    if !largest.is_empty() {
        out += &format!("; largest: {largest}");
    }
    out
}

/// A level of the hub's store without its streams.
pub(crate) fn hub_store_use(b: &Value) -> String {
    let count = |field: &str| b[field].as_u64().unwrap_or_default();
    let (used, limit) = (count("used_bytes"), count("limit_bytes"));
    // Rounded down, so that it never shows a share that is not reached.
    let percent = u128::from(used) * 100 / u128::from(limit.max(1));
    let growth = &b["growth_bytes_per_hour"];
    let growth = match (growth.as_u64(), growth.as_i64()) {
        (Some(0), _) => "not growing".to_owned(),
        (Some(n), _) => format!("grows {} an hour", size(n)),
        (None, Some(n)) => format!("shrinks {} an hour", size(n.unsigned_abs())),
        (None, None) => "growth not measured yet".to_owned(),
    };
    let mut out = format!(
        "hub {} store {}: {percent}% of {} used, {growth}",
        text(b, "store"),
        text(b, "level"),
        size(limit)
    );
    match b["hours_left"].as_u64() {
        Some(_) if used >= limit => out += ", full",
        Some(0) => out += ", less than 1h left",
        Some(hours) => out += &format!(", {}h left", grouped(hours)),
        None => {}
    }
    out
}

/// `bytes` in the largest decimal unit that it fills, to the nearest tenth.
fn size(bytes: u64) -> String {
    let units = [(GB, "GB"), (1_000_000, "MB"), (1000, "kB")];
    let Some((unit, name)) = units.into_iter().find(|(unit, _)| bytes >= *unit) else {
        return format!("{bytes} B");
    };
    let tenths = bytes.saturating_add(unit / 20) / (unit / 10);
    format!("{}.{} {name}", grouped(tenths / 10), tenths % 10)
}

/// `n` with a comma before each group of three digits.
fn grouped(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, digit) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

fn task_display(task: &Value) -> String {
    format!("{}#{}", text(task, "repo"), num(task, "issue"))
}

/// Seconds in the largest unit that has them whole, as `parse_duration` reads them.
fn period(seconds: u64) -> String {
    match seconds {
        s if s > 0 && s % 3600 == 0 => format!("{}h", s / 3600),
        s if s > 0 && s % 60 == 0 => format!("{}m", s / 60),
        s => format!("{s}s"),
    }
}

fn joined(v: &Value, show: impl Fn(&Value) -> String) -> String {
    let items = v.as_array().map(Vec::as_slice).unwrap_or_default();
    items.iter().map(show).collect::<Vec<_>>().join(", ")
}

fn joined_list(v: &Value) -> String {
    v.as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn durations_parse_all_v2_units() {
        assert_eq!(parse_duration("30s"), Some(30));
        assert_eq!(parse_duration("20m"), Some(1200));
        assert_eq!(parse_duration("1h"), Some(3600));
        assert_eq!(parse_duration("2d"), Some(172_800));
        assert_eq!(parse_duration(" 90 "), Some(90));
        assert_eq!(parse_duration("0s"), None);
        assert_eq!(parse_duration(""), None);
        assert_eq!(parse_duration("1w"), None);
        assert_eq!(
            parse_duration("10000000000000000"),
            Some(10_000_000_000_000_000)
        );
    }

    #[test]
    fn rule_every_reads_disk_and_inbox_limits() {
        let rules = json!({
            "stall_limits": {
                "disk_alert_every": "45m",
                "controller_inbox_alert_every": "2h"
            }
        });
        assert_eq!(rule_every_secs(&rules, "disk"), Some(2700));
        assert_eq!(rule_every_secs(&rules, "unread_inbox"), Some(7200));
        assert_eq!(rule_every_secs(&rules, "ready_stalled"), None);
        assert_eq!(rule_every_secs(&json!({}), "disk"), None);
    }

    #[test]
    fn numbers_are_grouped_by_thousands() {
        for (n, want) in [
            (0, "0"),
            (999, "999"),
            (1000, "1,000"),
            (283_566, "283,566"),
            (2_021_160, "2,021,160"),
        ] {
            assert_eq!(grouped(n), want);
        }
    }

    #[test]
    fn sizes_are_in_the_largest_unit_that_they_fill() {
        for (bytes, want) in [
            (0, "0 B"),
            (999, "999 B"),
            (1000, "1.0 kB"),
            (1_250_000, "1.3 MB"),
            (68_719_476_736, "68.7 GB"),
            (1_234_000_000_000, "1,234.0 GB"),
            // 18,446,744,073.7096 GB.
            (u64::MAX, "18,446,744,073.7 GB"),
        ] {
            assert_eq!(size(bytes), want);
        }
    }

    #[test]
    fn reminder_ids_are_deterministic_and_valid() {
        let a = reminder_id("tick-watch-1", "disk:host-a:critical");
        let b = reminder_id("tick-watch-1", "disk:host-a:critical");
        let c = reminder_id("tick-watch-2", "disk:host-a:critical");
        let d = reminder_id("tick-watch-1", "disk:host-b:critical");
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert_ne!(a, d);
        assert!(a.len() <= 160);
        assert!(
            a.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        );
    }

    #[test]
    fn stall_keys_group_repeats_and_distinguish_targets_and_since() {
        let a = json!({
            "kind": "ready_stalled", "repo": "hgl-ai", "pr": 2410,
            "head": "1f0d3c4b5a69788796a5b4c3d2e1f00112233445",
            "since": "20261218T200000Z", "limit": { "name": "ready_stalled", "seconds": 900 }
        });
        let b = json!({
            "kind": "ready_stalled", "repo": "hgl-ai", "pr": 2410,
            "head": "1f0d3c4b5a69788796a5b4c3d2e1f00112233445",
            "since": "20261218T200000Z", "limit": { "name": "ready_stalled", "seconds": 900 }
        });
        let later = json!({
            "kind": "ready_stalled", "repo": "hgl-ai", "pr": 2410,
            "head": "1f0d3c4b5a69788796a5b4c3d2e1f00112233445",
            "since": "20261218T210000Z", "limit": { "name": "ready_stalled", "seconds": 900 }
        });
        let landing = json!({
            "kind": "ready_stalled", "repo": "hgl-ai", "pr": 2410,
            "head": "1f0d3c4b5a69788796a5b4c3d2e1f00112233445",
            "on": "landing", "since": "20261218T200000Z",
            "limit": { "name": "operator_silent", "seconds": 1200 }
        });
        assert_eq!(key(&a), key(&b));
        assert_ne!(key(&a), key(&later));
        assert_ne!(key(&a), key(&landing));

        let build1 = json!({
            "kind": "not_run_wait", "target": "build", "seat": "impl-1",
            "build_id": "20261218-164830-8a0f32", "since": "20261218T164830Z"
        });
        let build2 = json!({
            "kind": "not_run_wait", "target": "build", "seat": "impl-1",
            "build_id": "20261218-164830-8a0f32", "since": "20261218T170000Z"
        });
        assert_ne!(key(&build1), key(&build2));

        let with_key = json!({
            "kind": "wait_overdue",
            "key": "wait:coordinator:task.demo.12",
            "unit": "coordinator",
            "item": { "task": { "repo": "demo", "issue": 12 } },
            "cause": "unnamed",
            "since": "20270102T113000Z"
        });
        assert_eq!(key(&with_key), "wait:coordinator:task.demo.12");
        let v10_disk = json!({
            "kind": "disk",
            "key": "disk:host-a",
            "host": "host-a",
            "level": "critical"
        });
        assert_eq!(key(&v10_disk), "disk:host-a");
    }

    #[test]
    fn extract_fields_retains_long_values_and_bounds_many_rule_fields() {
        let long_ref = "r".repeat(321);
        let mut obj = serde_json::Map::new();
        for n in 0..40 {
            obj.insert(format!("a{n:02}"), json!("noise"));
        }
        obj.insert("kind".into(), json!("priority_evidence_unavailable"));
        obj.insert("reference".into(), json!(long_ref));
        obj.insert("detail".into(), json!("missing"));
        let rows = crate::item::rows(&json!({
            "urgent": [{
                "event": "evt.watcher.stall",
                "when": {
                    "kind": ["priority_evidence_unavailable"],
                    "reference": [long_ref]
                }
            }]
        }))
        .unwrap();
        let body = Value::Object(obj);
        let snap = extract_fields(&body, &rows);
        assert!(snap.complete);
        assert!(!snap.fields.contains_key("a00"));
        assert_eq!(snap.fields["reference"], canonical_token(&"r".repeat(321)));
        assert!(rows[0].matches_fields(KIND, &snap.fields));
        assert!(snap.packed_rows.is_none());

        // 1024 distinct live predicates `["12", str(n)]` + absent-tag `["50"]` row:
        // at 50 GB absent-tag row MUST be rejected; adding a 1025th distinct `["50"]`
        // present-tag row MUST be preserved in `packed_rows` and match!
        let mut big_obj = serde_json::Map::new();
        let mut urgent = Vec::new();
        big_obj.insert("kind".into(), json!("disk"));
        big_obj.insert("free_gb".into(), json!(12));
        for n in 0..1024_usize {
            let k = format!("f{n:04}_{}", "z".repeat(59));
            big_obj.insert(k.clone(), json!("yes"));
            let mut when = serde_json::Map::new();
            when.insert("kind".into(), json!(["disk"]));
            when.insert("free_gb".into(), json!(["12", (100 + n).to_string()]));
            when.insert(k, json!(["yes"]));
            urgent.push(json!({ "event": "evt.watcher.stall", "when": when }));
        }
        urgent.push(json!({
            "event": "evt.watcher.stall",
            "when": {
                "kind": ["disk"],
                "free_gb": ["50"],
                "missing_tag": ["must-not-match"]
            }
        }));
        let big_rows = crate::item::rows(&json!({ "urgent": urgent })).unwrap();
        let big = extract_fields(&Value::Object(big_obj.clone()), &big_rows);
        assert!(!big.complete);
        let total: usize = big.fields.iter().map(|(k, v)| k.len() + v.len()).sum();
        assert!(total <= MAX_FIELDS_BYTES);
        assert_eq!(big.packed_rows.as_deref().map(str::len), Some(1024 * 16));
        let at_50 = BTreeMap::from([("free_gb".into(), "50".into())]);
        assert!(!matches_projected(
            &big.fields,
            big.complete,
            big.packed_rows.as_deref(),
            &big_rows,
            &at_50,
        ));

        big_obj.insert("present_tag".into(), json!("ok"));
        urgent.push(json!({
            "event": "evt.watcher.stall",
            "when": {
                "kind": ["disk"],
                "free_gb": ["50"],
                "present_tag": ["ok"]
            }
        }));
        let big_rows2 = crate::item::rows(&json!({ "urgent": urgent })).unwrap();
        let big2 = extract_fields(&Value::Object(big_obj), &big_rows2);
        assert_eq!(big2.packed_rows.as_deref().map(str::len), Some(1025 * 16));
        assert!(matches_projected(
            &big2.fields,
            big2.complete,
            big2.packed_rows.as_deref(),
            &big_rows2,
            &at_50,
        ));

        // Narrowing an unprojected disk row's `free_gb` list after arrival preserves its
        // static-predicate proof so the live stall stays matched at 50 GB.
        let mut narrowed_when = serde_json::Map::new();
        narrowed_when.insert("kind".into(), json!(["disk"]));
        narrowed_when.insert("free_gb".into(), json!(["50"]));
        let key1023 = format!("f1023_{}", "z".repeat(59));
        narrowed_when.insert(key1023, json!(["yes"]));
        let narrowed_rows = crate::item::rows(&json!({
            "urgent": [{ "event": "evt.watcher.stall", "when": narrowed_when }]
        }))
        .unwrap();
        assert!(matches_projected(
            &big.fields,
            big.complete,
            big.packed_rows.as_deref(),
            &narrowed_rows,
            &at_50,
        ));
        assert!(!tags_contain(&"é".repeat(8), "0123456789abcdef"));
        assert!(!tags_contain("short", "0123456789abcdef"));

        // Missing `free_gb` on the event AND empty `live_fields` MUST reject rows naming `free_gb`.
        let mut no_free = serde_json::Map::new();
        no_free.insert("kind".into(), json!("disk"));
        for n in 0..30_usize {
            no_free.insert(format!("f{n:04}_{}", "z".repeat(59)), json!("yes"));
        }
        let no_free_snap = extract_fields(&Value::Object(no_free), &big_rows);
        assert!(!no_free_snap.complete);
        assert!(!matches_projected(
            &no_free_snap.fields,
            no_free_snap.complete,
            no_free_snap.packed_rows.as_deref(),
            &big_rows,
            &BTreeMap::new(),
        ));
    }

    #[test]
    fn ledger_fit_preserves_kept_key_and_counts_evictions() {
        let start: Time = "2026-12-18T00:00:00Z".parse().unwrap();
        let mut ledger = Ledger::default();
        for n in 0..10_i64 {
            let at = start + Duration::minutes(n);
            ledger.active.insert(
                format!("k-{n:02}"),
                ActiveStall {
                    event_id: format!("e-{n}"),
                    event_seq: Some(n as u64 + 1),
                    kind: "disk".into(),
                    reader_wait: None,
                    fields: BTreeMap::from([
                        ("kind".into(), "disk".into()),
                        ("level".into(), "critical".into()),
                    ]),
                    fields_complete: true,
                    rows_ref: None,
                    detail: "x".repeat(200),
                    about: None,
                    target: StateTarget::None,
                    state_backed: false,
                    named_ids: Vec::new(),
                    last_item: format!("e-{n}"),
                    first_seen: at,
                    last_seen: at,
                    seen_in_cycle: true,
                    every_secs: None,
                    pushed: 1,
                    last_pushed: at,
                    next_push: at + Duration::hours(1),
                },
            );
        }
        ledger.fit(2500, Some("k-00"));
        assert!(bytes(&ledger) <= 2500);
        assert!(ledger.active.contains_key("k-00"));
        assert!(ledger.dropped > 0);
    }

    #[test]
    fn ready_wait_matches_watcher_pr_and_task_precedence() {
        let none = Value::Null;
        let pr_gate = json!({ "waits": { "on": "gate", "since": "20261220T115000Z" } });
        let pr_review = json!({ "waits": { "on": "review", "since": "20261220T110000Z" } });
        let pr_landing = json!({ "waits": { "on": "landing", "since": "20261220T113000Z" } });
        let pr_none = json!({});

        // Running PR gate backs a `landing` ready_stalled alarm and suppresses `review`.
        assert_eq!(
            ready_wait(&pr_gate, &none, "landing").and_then(|w| w["since"].as_str()),
            Some("20261220T115000Z")
        );
        assert_eq!(ready_wait(&pr_gate, &none, "review"), None);

        // Task `open_waits` gate takes precedence over PR gate/review, and suppresses review.
        let task_open_both = json!({
            "open_waits": [
                { "on": "review", "since": "20261220T120000Z" },
                { "on": "gate", "since": "20261220T115900Z" }
            ]
        });
        assert_eq!(
            ready_wait(&pr_gate, &task_open_both, "landing").and_then(|w| w["since"].as_str()),
            Some("20261220T115900Z")
        );
        assert_eq!(
            ready_wait(&pr_review, &task_open_both, "landing").and_then(|w| w["since"].as_str()),
            Some("20261220T115900Z")
        );
        assert_eq!(ready_wait(&pr_review, &task_open_both, "review"), None);

        // Task `open_waits` review uses its own `since` once the gate clears.
        let task_open_review = json!({
            "open_waits": [{ "on": "review", "since": "20261220T120000Z" }]
        });
        assert_eq!(
            ready_wait(&pr_review, &task_open_review, "review").and_then(|w| w["since"].as_str()),
            Some("20261220T120000Z")
        );
        assert_eq!(ready_wait(&pr_review, &task_open_review, "landing"), None);

        // State puts a running gate on the PR while `task.open_waits` still lists `review` and
        // `queue`: review pauses (resolves), and landing stays backed by the PR gate.
        let task_open_review_queue = json!({
            "open_waits": [
                { "on": "review", "since": "20261220T110000Z" },
                { "on": "queue", "since": "20261220T120000Z" }
            ]
        });
        assert_eq!(
            ready_wait(&pr_gate, &task_open_review_queue, "review"),
            None
        );
        assert_eq!(
            ready_wait(&pr_gate, &task_open_review_queue, "landing")
                .and_then(|w| w["since"].as_str()),
            Some("20261220T115000Z")
        );

        // Empty `open_waits` clears review even when PR/task summaries name it, while PR
        // landing/gate still counts for `landing`.
        let task_open_empty = json!({
            "waits": { "on": "review", "since": "20261220T110000Z" },
            "open_waits": []
        });
        assert_eq!(ready_wait(&pr_review, &task_open_empty, "review"), None);
        assert_eq!(
            ready_wait(&pr_landing, &task_open_empty, "landing").and_then(|w| w["since"].as_str()),
            Some("20261220T113000Z")
        );
        assert_eq!(
            ready_wait(&pr_gate, &task_open_empty, "landing").and_then(|w| w["since"].as_str()),
            Some("20261220T115000Z")
        );

        // Legacy task without `open_waits`: task summary backs gate/review, PR gate takes
        // precedence over task gate, and unrelated task wait does not hide PR review.
        let task_legacy_gate = json!({ "waits": { "on": "gate", "since": "20261220T121000Z" } });
        let task_legacy_review =
            json!({ "waits": { "on": "review", "since": "20261220T110500Z" } });
        let task_legacy_build = json!({ "waits": { "on": "build", "since": "20261220T111000Z" } });
        assert_eq!(
            ready_wait(&pr_review, &task_legacy_gate, "landing").and_then(|w| w["since"].as_str()),
            Some("20261220T121000Z")
        );
        assert_eq!(ready_wait(&pr_review, &task_legacy_gate, "review"), None);
        assert_eq!(
            ready_wait(&pr_gate, &task_legacy_gate, "landing").and_then(|w| w["since"].as_str()),
            Some("20261220T115000Z")
        );
        assert_eq!(
            ready_wait(&pr_none, &task_legacy_review, "review").and_then(|w| w["since"].as_str()),
            Some("20261220T110500Z")
        );
        assert_eq!(
            ready_wait(&pr_review, &task_legacy_build, "review").and_then(|w| w["since"].as_str()),
            Some("20261220T110000Z")
        );
    }
}
