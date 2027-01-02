//! The watcher's incident ledger (`doc.watcher.ledger`), moved from v2
//! `crates/gh/src/coord/fleet_health.rs` (`Ledger`, `Fault`, `round`).
//!
//! Each active stall is recorded under its incident key. Its event is written to the
//! `outbox`, whole and under a fixed id, before `evt.watcher.stall` is published, and
//! leaves it once the hub has it. When an incident leaves `active`, its
//! `evt.watcher.cleared` event goes through the same outbox under a fixed id. So a crash
//! or redelivery resends the same event under the same id, also where the condition has
//! cleared or changed since. What is owed goes out before anything new is written, and a
//! whole round is written before any of it goes out.
//! A ledger too large for one document is kept in several ([`save`]). Absent keys clear.
//! Gate `not_run_wait` keys keep the work `ids` already named, so new work not run on the
//! same `(repo, pr, head, main)` reopens reporting.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use hgl_ai_kit::clock::{parse_stamp, utc_stamp};
use hgl_ai_kit::hub::{nats::MAX_DOC_BYTES, new_id};
use hgl_ai_kit::{About, Draft, Hub, HubError, Revision};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json, to_value};

use crate::checks::FirstSeen;
use crate::checks::idle::IdleSnapshot;
use crate::schema;
use crate::stall::{
    self, CLEARED_CONTRACT, CLEARED_KIND, CLEARED_VERSION, CONTRACT, KIND as STALL_KIND, Stall,
    VERSION,
};

pub(crate) const LEDGER_KEY: &str = "doc.watcher.ledger";
/// The room for a value in one document. JetStream counts the header of a write too.
const DOC_ROOM: usize = MAX_DOC_BYTES - 128;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ledger {
    #[serde(default)]
    pub(crate) next: u64,
    #[serde(default)]
    pub(crate) active: BTreeMap<String, Fault>,
    /// The events whose publication is not confirmed, in the order they are owed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) outbox: Vec<Pending>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub first_seen: FirstSeen,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) schedules: BTreeMap<String, String>,
    #[serde(default)]
    pub(crate) idle: IdleSnapshot,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) readers: crate::readers::Waits,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) ends: BTreeMap<String, crate::turns::End>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) last_end: BTreeMap<String, u64>,
    #[serde(default)]
    pub(crate) turns_seeded: bool,
    /// When the sizes of the units' buckets were last read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) buckets_read: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "crate::hub_store::Samples::is_empty")]
    pub(crate) hub_store: crate::hub_store::Samples,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Fault {
    /// Fixed when the fault is first seen (or reopened); reused on retry.
    pub event_id: String,
    pub since: String,
    pub notified: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notified_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub level: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub gate_ids: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub about: Option<About>,
}

/// Which watcher event an outbox entry publishes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PendingKind {
    #[default]
    Stall,
    Cleared,
}

impl PendingKind {
    fn is_stall(&self) -> bool {
        matches!(self, Self::Stall)
    }

    fn subject(self) -> &'static str {
        match self {
            Self::Stall => STALL_KIND,
            Self::Cleared => CLEARED_KIND,
        }
    }
}

/// One event as it was first to be published. It never changes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Pending {
    #[serde(default, skip_serializing_if = "PendingKind::is_stall")]
    pub kind: PendingKind,
    /// The incident that it reports or clears.
    pub key: String,
    pub event_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub about: Option<About>,
    pub body: Value,
}

impl Pending {
    fn stall(event_id: &str, stall: &Stall) -> Self {
        Self {
            kind: PendingKind::Stall,
            key: stall.key.clone(),
            event_id: event_id.to_owned(),
            about: stall.about.clone(),
            body: stall.body_with_key(),
        }
    }

    fn cleared(event_id: &str, key: &str, fault: &Fault, body: Value) -> Self {
        Self {
            kind: PendingKind::Cleared,
            key: key.to_owned(),
            event_id: event_id.to_owned(),
            about: fault.about.clone(),
            body,
        }
    }

    fn draft(&self) -> Draft {
        let mut draft = match self.kind {
            PendingKind::Stall => {
                Draft::new(STALL_KIND, stall::with_key(self.body.clone(), &self.key))
                    .v(VERSION)
                    .id(&self.event_id)
            }
            PendingKind::Cleared => Draft::new(CLEARED_KIND, self.body.clone())
                .v(CLEARED_VERSION)
                .id(&self.event_id),
        };
        draft.about.clone_from(&self.about);
        draft
    }
}

impl Ledger {
    pub(crate) fn is_empty(&self) -> bool {
        self.next == 0
            && self.active.is_empty()
            && self.outbox.is_empty()
            && self.first_seen.is_empty()
            && self.readers.is_empty()
            && self.ends.is_empty()
            && self.last_end.is_empty()
            && !self.turns_seeded
            && self.buckets_read.is_none()
            && self.hub_store.is_empty()
            && self.schedules.is_empty()
            && self.idle.seats.is_empty()
            && self.idle.checked_at.is_empty()
    }

    /// Reconcile `self.active` against the `stalls` at `now`, for the keys `in_scope`, and put
    /// each new event in `self.outbox`. Returns `true` if any of them or `self.next` changed.
    pub(crate) fn reconcile_scoped<'a>(
        &mut self,
        stalls: impl IntoIterator<Item = &'a Stall>,
        now: DateTime<Utc>,
        in_scope: impl Fn(&str) -> bool,
    ) -> bool {
        let mut current: BTreeMap<&str, &Stall> = BTreeMap::new();
        for stall in stalls {
            current.entry(stall.key.as_str()).or_insert(stall);
        }
        let since = utc_stamp(now);
        let cleared: Vec<String> = self
            .active
            .keys()
            .filter(|k| in_scope(k) && !current.contains_key(k.as_str()))
            .cloned()
            .collect();
        let mut changed = !cleared.is_empty();
        for key in cleared {
            if let Some(fault) = self.active.remove(&key) {
                let body = json!({
                    "key": key,
                    "event": fault.event_id,
                    "at": since,
                });
                if schema::accepts(CLEARED_CONTRACT, &body) {
                    let event_id = format!("cleared-{since}-{}", self.next);
                    self.next += 1;
                    self.outbox
                        .push(Pending::cleared(&event_id, &key, &fault, body));
                } else {
                    tracing::warn!(
                        key = key,
                        event = fault.event_id,
                        "skipping invalid {CLEARED_CONTRACT}"
                    );
                }
            }
        }
        for (key, stall) in current {
            match self.active.get_mut(key) {
                None => {
                    let event_id = format!("stall-{since}-{}", self.next);
                    self.next += 1;
                    self.outbox.push(Pending::stall(&event_id, stall));
                    self.active.insert(
                        key.to_owned(),
                        Fault {
                            event_id,
                            since: since.clone(),
                            notified: false,
                            notified_at: None,
                            level: stall.level_tag.clone(),
                            gate_ids: stall.gate_ids.iter().cloned().collect(),
                            about: stall.about.clone(),
                        },
                    );
                    changed = true;
                }
                Some(fault) => {
                    let new_gate_work =
                        stall.gate_ids.iter().any(|id| !fault.gate_ids.contains(id));
                    let level_changed = stall.level_tag.is_some() && fault.level != stall.level_tag;
                    let repeat_due = stall.repeat_every.is_some_and(|every| {
                        fault.notified
                            && fault
                                .notified_at
                                .as_deref()
                                .and_then(parse_stamp)
                                .is_some_and(|at| now - at >= every)
                    });
                    if new_gate_work || level_changed || repeat_due {
                        let event_id = format!("stall-{since}-{}", self.next);
                        self.next += 1;
                        self.outbox.push(Pending::stall(&event_id, stall));
                        fault.event_id = event_id;
                        fault.notified = false;
                        fault.level = stall.level_tag.clone();
                        fault.gate_ids.extend(stall.gate_ids.iter().cloned());
                        fault.about = stall.about.clone();
                        changed = true;
                    } else if !fault.notified
                        && !self.outbox.iter().any(|p| p.event_id == fault.event_id)
                    {
                        // Of a ledger from before the outbox, which kept the id and no body.
                        // The best there is: the present observation under the old id, whose
                        // figures may differ from the lost one. Where the condition has
                        // changed or cleared, the old event is given up.
                        self.outbox.push(Pending::stall(&fault.event_id, stall));
                        fault.about = stall.about.clone();
                        changed = true;
                    }
                }
            }
        }
        changed
    }
}

/// Read the ledger, put together where [`save`] wrote it in parts.
pub async fn load(hub: &dyn Hub) -> Result<(Ledger, Revision), HubError> {
    let invalid =
        |e: &dyn std::fmt::Display| HubError::Invalid(format!("invalid {LEDGER_KEY}: {e}"));
    loop {
        let Some(doc) = hub.doc_get(LEDGER_KEY).await? else {
            return Ok((Ledger::default(), Revision(0)));
        };
        let Some(names) = doc.value.get("parts") else {
            let ledger = serde_json::from_value(doc.value).map_err(|e| invalid(&e))?;
            return Ok((ledger, doc.revision));
        };
        let parts = Vec::<String>::deserialize(names).map_err(|e| invalid(&e))?;
        let mut text = String::new();
        let mut missing = None;
        for name in &parts {
            let part = hub.doc_get(name).await?;
            match part.as_ref().and_then(|part| part.value["text"].as_str()) {
                Some(piece) => text.push_str(piece),
                None => missing = Some(name),
            }
        }
        if let Some(name) = missing {
            // A later write takes the parts away that it replaces: read that one.
            let now = hub.doc_get(LEDGER_KEY).await?;
            if now.is_none_or(|now| now.revision != doc.revision) {
                continue;
            }
            return Err(invalid(&format!("{name} is missing")));
        }
        let ledger = serde_json::from_str(&text).map_err(|e| invalid(&e))?;
        return Ok((ledger, doc.revision));
    }
}

/// Write the ledger at `revision`. One too large for a document goes as text into parts,
/// and the write of [`LEDGER_KEY`], which names them, is what makes them the ledger. So a
/// write that stops half way leaves the last one whole.
///
/// The names of the parts are of this write alone. A part that is there before
/// [`LEDGER_KEY`] is written is of the ledger replaced, or of a write that can no longer
/// win: so it can go, whoever else writes.
pub async fn save(
    hub: &dyn Hub,
    ledger: &Ledger,
    revision: Revision,
) -> Result<Revision, HubError> {
    let old = hub.doc_keys(&format!("{LEDGER_KEY}.")).await?;
    let text = serde_json::to_string(ledger).expect("ledger encodes");
    let value = if text.len() <= DOC_ROOM {
        to_value(ledger).expect("ledger encodes")
    } else {
        let id = new_id();
        let mut parts = Vec::new();
        // A character takes at most four bytes, also where JSON escapes it.
        let chars: Vec<char> = text.chars().collect();
        for (n, piece) in chars.chunks(DOC_ROOM / 4 - 16).enumerate() {
            let name = format!("{LEDGER_KEY}.{id}.{n}");
            let piece = String::from_iter(piece);
            hub.doc_create(&name, json!({ "text": piece })).await?;
            parts.push(name);
        }
        // `active` is no map here, so that a program from before the parts refuses this
        // ledger. It would take one without `active` for empty and write over it.
        json!({ "active": "in parts", "parts": parts })
    };
    let revision = if revision == Revision(0) {
        hub.doc_create(LEDGER_KEY, value).await?
    } else {
        hub.doc_update(LEDGER_KEY, value, revision).await?
    };
    for name in &old {
        if let Err(e) = delete(hub, name).await {
            tracing::warn!("{name} is left for the next write: {e}");
        }
    }
    Ok(revision)
}

/// Delete `name`, if another writer has not.
async fn delete(hub: &dyn Hub, name: &str) -> Result<(), HubError> {
    let Some(doc) = hub.doc_get(name).await? else {
        return Ok(());
    };
    match hub.doc_delete(name, doc.revision).await {
        Err(HubError::Conflict { .. }) => Ok(()),
        done => done,
    }
}

/// The ledger for a new round, once what an earlier round still owes is published.
pub(crate) async fn open(hub: &dyn Hub) -> Result<(Ledger, Revision), HubError> {
    let (mut ledger, mut revision) = load(hub).await?;
    drain(hub, &mut ledger, &mut revision, hub.clock().now()).await?;
    Ok((ledger, revision))
}

/// Publish every event of the outbox, and take out what the hub
/// has. An error is the first of those that stay owed.
async fn drain(
    hub: &dyn Hub,
    ledger: &mut Ledger,
    revision: &mut Revision,
    now: DateTime<Utc>,
) -> Result<usize, HubError> {
    let stamp = utc_stamp(now);
    let mut published = 0;
    let mut first_err = None;
    for pending in std::mem::take(&mut ledger.outbox) {
        match hub.publish(pending.draft()).await {
            Ok(_) => {
                // The incident may have cleared, or have a later event, since.
                if pending.kind == PendingKind::Stall
                    && let Some(fault) = ledger.active.get_mut(&pending.key)
                    && fault.event_id == pending.event_id
                {
                    fault.notified = true;
                    fault.notified_at = Some(stamp.clone());
                }
                published += 1;
            }
            Err(e) => {
                tracing::warn!(
                    key = pending.key,
                    "publishing {}: {e}",
                    pending.kind.subject()
                );
                first_err.get_or_insert(e);
                ledger.outbox.push(pending);
            }
        }
    }
    if published > 0 {
        *revision = save(hub, ledger, *revision).await?;
    }
    first_err.map_or(Ok(published), Err)
}

/// Publish what is owed, then reconcile, write the whole round, and publish what is new. A
/// stall that does not pass the contract is an error: it is not recorded, and its incident
/// stays as it was.
pub(crate) async fn publish_scoped(
    hub: &dyn Hub,
    ledger: &mut Ledger,
    mut revision: Revision,
    stalls: &[Stall],
    now: DateTime<Utc>,
    force_save: bool,
    in_scope: impl Fn(&str) -> bool,
) -> Result<usize, HubError> {
    let (valid, invalid): (Vec<&Stall>, Vec<&Stall>) = stalls
        .iter()
        .partition(|stall| schema::accepts(CONTRACT, &stall.body_with_key()));
    let refused: BTreeSet<&str> = invalid.iter().map(|stall| stall.key.as_str()).collect();
    let mut published = drain(hub, ledger, &mut revision, now).await?;
    let changed =
        ledger.reconcile_scoped(valid, now, |key| in_scope(key) && !refused.contains(key));
    if (changed || force_save) && !(revision == Revision(0) && ledger.is_empty()) {
        revision = save(hub, ledger, revision).await?;
    }
    published += drain(hub, ledger, &mut revision, now).await?;
    match refused.first() {
        Some(key) => Err(HubError::Invalid(format!(
            "{key}: invalid watcher stall body"
        ))),
        None => Ok(published),
    }
}

/// Assemble a possibly multi-part `doc.state.unit.<name>` document (`doc.state.unit.v1`).
pub(crate) async fn read_unit_doc(hub: &dyn Hub, unit: &str) -> Result<Option<Value>, HubError> {
    let base = format!("doc.state.unit.{unit}");
    let Some(first) = hub.doc_get(&base).await? else {
        return Ok(None);
    };
    if !schema::accepts("doc.state.unit.v1", &first.value)
        || first.value["unit"].as_str() != Some(unit)
        || first.value.get("part").is_some()
    {
        return Err(HubError::Invalid(format!(
            "{base} is not a valid first part"
        )));
    }
    if first.value["withdrawn"].as_bool() == Some(true) {
        return Ok(None);
    }
    let count = first.value["parts"].as_u64().unwrap_or(1);
    if count <= 1 {
        return Ok(Some(first.value));
    }
    let set_id = first.value["set_id"].as_str();
    let folded = &first.value["folded"];
    let mut overrides = first.value["overrides"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let mut aside = first.value["aside"].as_array().cloned().unwrap_or_default();
    for n in 2..=count {
        let Some(part) = hub.doc_get(&format!("{base}.{n}")).await? else {
            return Err(HubError::Invalid(format!(
                "{base}.{n} is missing from a {count}-part unit document"
            )));
        };
        if part.value["withdrawn"].as_bool() == Some(true)
            || !schema::accepts("doc.state.unit.v1", &part.value)
            || part.value["part"].as_u64() != Some(n)
            || part.value["unit"].as_str() != Some(unit)
            || part.value["set_id"].as_str() != set_id
            || &part.value["folded"] != folded
        {
            return Err(HubError::Invalid(format!(
                "{base}.{n} does not match part 1"
            )));
        }
        if let Some(o) = part.value["overrides"].as_array() {
            overrides.extend(o.iter().cloned());
        }
        if let Some(a) = part.value["aside"].as_array() {
            aside.extend(a.iter().cloned());
        }
    }
    let mut merged = first.value;
    merged["overrides"] = Value::Array(overrides);
    merged["aside"] = Value::Array(aside);
    Ok(Some(merged))
}
