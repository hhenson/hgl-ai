//! The scheduled digest (hgl-ai#2400, hgl-ai#5319): on an `evt.scheduler.tick` of the
//! `digest` schedule, reads the events since the last settled digest by place (`event_batch`)
//! — open `p2` questions (v2's `p2_batch` / `p2_prune`), `hub_store` of `evt.watcher.stall`,
//! `evt.lander.landed`, `evt.<unit>.override` records that were not already delivered as urgent
//! items — together with what `doc.state.unit.*` holds set aside, writes one
//! `doc.notifier.item.<tick id>`, and advances [`RECORD`] only once a channel has taken that item.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use hgl_ai_kit::{
    Check, EventStep, Hub, HubError, Message, Place, Revision, Time,
    clock::parse_stamp,
    hub::{self, EVENTS, new_id},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, to_value};

use crate::{
    item::{
        ANSWER, Asked, Item, ItemState, PREFIX, QUESTION, about, resolves_question, shown,
        thread_closed, walk_events,
    },
    notify::Priority,
    redact::bound,
    release, report, schema,
    sender::Queue,
    service::RULES,
    settings::{Settings, Tuning},
    stall,
    wake::{self, Hold, Waker},
};

/// Durable cursor of the scheduled digest. Private to this unit.
pub const RECORD: &str = "doc.notifier.digest";
/// The schedule name that triggers the digest.
pub const SCHEDULE: &str = "digest";
pub(crate) const TICK: &str = "evt.scheduler.tick";
pub(crate) const LANDED: &str = "evt.lander.landed";
const OVERRIDES: &str = "evt.*.override";
const STATE_UNIT_PREFIX: &str = "doc.state.unit.";

/// Default number of open p2 questions shown before counting the rest.
pub const QUESTIONS: usize = 8;

/// How many times a multi-part `doc.state.unit.<unit>` read retries if `state` is mid-write.
const MAX_UNIT_RETRIES: usize = 3;
/// Characters to which parts are cut before items are left out.
const LEAST_CHARS: usize = 100;
/// The longest name of a stream, by the contract of `hub_store`.
const NAME_CHARS: usize = 255;
/// Bytes of a digest link; longer addresses are omitted rather than broken (as in `release`).
const LINK_BYTES: usize = 1000;
/// Cap on the serialized `Summary` kept inside a digest `doc.notifier.item.<tick id>`,
/// leaving ample headroom below the hub's 1 MiB document limit (`kit/src/hub/nats.rs`).
const SUMMARY_BYTES: usize = 512 * 1024;
/// Private sharded overflow documents (`doc.notifier.digest-qs.<tick id>.<id>.<part>`) holding
/// omitted open `p2` questions when a single digest exceeds `SUMMARY_BYTES`.
pub const OVERFLOW_PREFIX: &str = "doc.notifier.digest-qs.";
/// Cap per overflow shard document, safely below the hub's 1 MiB document limit.
const OVERFLOW_PART_BYTES: usize = 512 * 1024;

const SCAN_FILTERS: [&str; 5] = [QUESTION, ANSWER, LANDED, OVERRIDES, stall::KIND];

fn is_zero(n: &usize) -> bool {
    *n == 0
}

fn is_zero_u64(n: &u64) -> bool {
    *n == 0
}

/// Durable digest cursor: `through` only advances once a digest item settles as delivered
/// (or a tick had nothing to deliver). Fixed small size; per-item summary lives on the item.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cursor {
    #[serde(default)]
    pub through: u64,
    /// When a settled digest omitted `hub_store` warnings, the sequence of the last delivered
    /// warning (or prior scan start if none fit) so omitted crossings carry forward.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hub_store_after: Option<u64>,
    /// Latest expired tick still outside the settled window.
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub missed: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending: Option<Pending>,
    /// A later valid digest tick that arrived while `pending` was still unsent; materialized
    /// as soon as `pending` settles (including across restarts).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deferred: Option<Deferred>,
}

/// A digest item created for a tick and not yet confirmed settled.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pending {
    pub item: String,
    pub through: u64,
}

/// A later digest tick boundary retained while an earlier digest is still pending delivery.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Deferred {
    pub item: String,
    pub through: u64,
}

/// Window and bounded summary kept on a digest `doc.notifier.item.<tick id>`.
/// Distinguishes digest items from ordinary urgent `evt.scheduler.tick` items and keeps
/// retry pruning atomic with the item document.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DigestItem {
    pub after: u64,
    /// Scan start for `hub_store` warnings when omitted crossings carried forward from an
    /// earlier digest; `None` means `after`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hub_store_after: Option<u64>,
    pub through: u64,
    pub summary: Summary,
    /// How many entries of `summary.hub_stores` were rendered into the digest message.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub shown_hub_stores: usize,
    /// Snapshot ID for sharded `doc.notifier.digest-qs.<tick id>.<overflow_id>.<part>`
    /// documents holding exact omitted open `p2` questions when `summary.compact` overflowed.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub overflow_id: String,
    /// Number of sharded overflow documents (`0..overflow_parts`) under `overflow_id`.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub overflow_parts: usize,
}

impl DigestItem {
    fn hub_store_start(&self) -> u64 {
        self.hub_store_after.unwrap_or(self.after).min(self.after)
    }

    pub(crate) fn delivered_hub_store(&self, told: &str) -> bool {
        let shown = self.shown_hub_stores.min(self.summary.hub_stores.len());
        self.summary.hub_stores[..shown]
            .iter()
            .any(|store| store.told_name().as_deref() == Some(told))
    }

    fn next_hub_store_after(&self, sent: bool) -> Option<u64> {
        let shown = if sent {
            self.shown_hub_stores.min(self.summary.hub_stores.len())
        } else {
            0
        };
        let omitted = shown < self.summary.hub_stores.len() || self.summary.extra_hub_stores > 0;
        if !omitted {
            return None;
        }
        let next = if shown > 0 {
            self.summary.hub_stores[shown - 1]
                .seq
                .max(self.hub_store_start())
        } else {
            self.hub_store_start()
        };
        (next < self.through).then_some(next)
    }
}

/// One open `p2` question in the digest (v2's `crates/owner/src/digest.rs::Question`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Question {
    pub id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub seat: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub title: String,
}

/// Overrides in the window, counted by unit and way.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OverrideCount {
    pub unit: String,
    pub way: String,
    pub count: u64,
    pub refused: u64,
}

/// One message currently set aside (`skip`) in `doc.state.unit.*`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Aside {
    pub unit: String,
    pub id: String,
    pub kind: String,
}

/// A level of the hub's store, and its largest streams, each with its name and its size.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HubStore {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub key: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub since: String,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub seq: u64,
    pub line: String,
    #[serde(default)]
    pub streams: Vec<(String, String)>,
}

impl HubStore {
    fn of(msg: &Message) -> Self {
        let body = &msg.body;
        let largest = body["largest"].as_array().map(Vec::as_slice);
        let streams = largest.unwrap_or_default().iter();
        Self {
            key: stall::key(body),
            since: body["since"].as_str().unwrap_or_default().to_owned(),
            seq: msg.place.seq,
            line: stall::hub_store_use(body),
            streams: streams.map(stall::stream_size).collect(),
        }
    }

    fn told_name(&self) -> Option<String> {
        (!self.key.is_empty() && !self.since.is_empty())
            .then(|| stall::told_name_of(&self.key, &self.since))
    }

    /// Streams that do not fit in the line follow on one of their own. Only a name is cut, to
    /// `names` characters, so that no size and no other stream is hidden.
    fn show(&self, chars: usize, names: usize) -> String {
        let line = shown(&self.line, chars);
        let streams = self.streams.iter();
        let streams: Vec<_> = streams
            .map(|(name, size)| format!("{} {size}", shown(name, names)))
            .collect();
        if streams.is_empty() {
            return line;
        }
        let streams = streams.join(", ");
        let whole = format!("{line}; largest: {streams}");
        if whole.chars().count() <= chars {
            return whole;
        }
        format!("{line}\n  Largest streams: {streams}")
    }

    fn is_shortened(&self, names: usize) -> bool {
        self.streams
            .iter()
            .any(|(name, _)| shown(name, usize::MAX).chars().count() > names)
    }
}

/// A held train that no urgent row matched, with its command shown whole.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeldTrain {
    pub line: String,
    pub command: String,
}

impl HeldTrain {
    fn of(msg: &Message) -> Self {
        let body = &msg.body;
        Self {
            line: stall::train_held_detail(body),
            command: body["command"].as_str().unwrap_or_default().to_owned(),
        }
    }

    fn show(&self, chars: usize) -> String {
        let line = shown(&self.line, chars);
        let command = hgl_ai_kit::redact::redact(&self.command);
        format!("{line}\n  To go on: {command}")
    }
}

/// Everything assembled for one scheduled digest, bounded to fit safely in a hub document.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Summary {
    #[serde(default)]
    pub questions: Vec<Question>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub extra_questions: usize,
    /// Levels of the hub's store that no row made urgent, one for each crossing.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hub_stores: Vec<HubStore>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub extra_hub_stores: usize,
    /// Large buckets that no row made urgent.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub buckets: Vec<String>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub extra_buckets: usize,
    /// Held trains that no row made urgent.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub held_trains: Vec<HeldTrain>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub extra_held_trains: usize,
    #[serde(default)]
    pub landings: Vec<String>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub extra_landings: usize,
    #[serde(default)]
    pub overrides: Vec<OverrideCount>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub extra_override_groups: usize,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub extra_override_count: u64,
    #[serde(default)]
    pub aside: Vec<Aside>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub extra_aside: usize,
}

impl Summary {
    pub fn is_empty(&self) -> bool {
        self.questions.is_empty()
            && self.extra_questions == 0
            && self.hub_stores.is_empty()
            && self.extra_hub_stores == 0
            && self.buckets.is_empty()
            && self.extra_buckets == 0
            && self.held_trains.is_empty()
            && self.extra_held_trains == 0
            && self.landings.is_empty()
            && self.extra_landings == 0
            && self.overrides.is_empty()
            && self.extra_override_groups == 0
            && self.extra_override_count == 0
            && self.aside.is_empty()
            && self.extra_aside == 0
    }

    /// Compact non-question sections to what `render` can display plus overflow counts, and
    /// bound `questions` so the serialized summary always stays within `max_bytes`.
    pub fn compact(&mut self, title_chars: usize, max_bytes: usize) {
        let _ = self.compact_overflow(title_chars, max_bytes);
    }

    /// Compact as [`Self::compact`], returning any omitted open `p2` questions in order so the
    /// caller can persist them in sharded overflow documents.
    pub fn compact_overflow(&mut self, title_chars: usize, max_bytes: usize) -> Vec<Question> {
        self.compact_with(title_chars, &Tuning::default(), max_bytes)
    }

    fn limit_lists(&mut self, listed: usize) {
        if self.hub_stores.len() > listed {
            self.extra_hub_stores += self.hub_stores.len() - listed;
            self.hub_stores.truncate(listed);
        }

        if self.buckets.len() > listed {
            self.extra_buckets += self.buckets.len() - listed;
            self.buckets.truncate(listed);
        }

        if self.held_trains.len() > listed {
            self.extra_held_trains += self.held_trains.len() - listed;
            self.held_trains.truncate(listed);
        }

        if self.landings.len() > listed {
            self.extra_landings += self.landings.len() - listed;
            self.landings.truncate(listed);
        }

        if self.overrides.len() > listed {
            for ov in self.overrides.drain(listed..) {
                self.extra_override_groups += 1;
                self.extra_override_count += ov.count;
            }
        }

        if self.aside.len() > listed {
            self.extra_aside += self.aside.len() - listed;
            self.aside.truncate(listed);
        }
    }

    fn compact_with(
        &mut self,
        title_chars: usize,
        tuning: &Tuning,
        max_bytes: usize,
    ) -> Vec<Question> {
        let mut listed = tuning.digest_listed as usize;
        let questions = tuning.digest_questions as usize;
        self.limit_lists(listed);
        for h in &mut self.hub_stores {
            h.line = shown(&h.line, title_chars);
            for (name, _) in &mut h.streams {
                *name = shown(name, NAME_CHARS);
            }
        }
        for b in &mut self.buckets {
            *b = shown(b, title_chars);
        }
        for t in &mut self.held_trains {
            t.line = shown(&t.line, title_chars);
            t.command = hgl_ai_kit::redact::redact(&t.command);
        }
        for line in &mut self.landings {
            *line = shown(line, title_chars);
        }
        for ov in &mut self.overrides {
            ov.unit = shown(&ov.unit, title_chars);
            ov.way = shown(&ov.way, title_chars);
        }
        for a in &mut self.aside {
            a.unit = shown(&a.unit, title_chars);
            a.id = shown(&a.id, title_chars);
            a.kind = shown(&a.kind, title_chars);
        }
        for q in &mut self.questions {
            q.title = shown(&q.title, title_chars);
        }
        if json_bytes(self) <= max_bytes {
            return Vec::new();
        }
        for q in &mut self.questions {
            q.title = shown(&q.title, LEAST_CHARS);
        }
        if json_bytes(self) <= max_bytes {
            return Vec::new();
        }
        // Keep `id` and `seat` on every question beyond the display limit so pruning stays exact.
        for q in self.questions.iter_mut().skip(questions) {
            q.title.clear();
        }
        // Reserve space for the questions that can be shown before spilling any.
        let overflow_candidates = self
            .questions
            .split_off(questions.min(self.questions.len()));
        while json_bytes(self) > max_bytes && listed > 0 {
            listed /= 2;
            self.limit_lists(listed);
        }
        self.questions.extend(overflow_candidates);
        let mut omitted = Vec::new();
        while json_bytes(self) > max_bytes && !self.questions.is_empty() {
            let drop_n = (self.questions.len() / 8).max(1);
            let keep = self.questions.len() - drop_n;
            for q in self.questions.drain(keep..).rev() {
                omitted.push(q);
            }
            self.extra_questions += drop_n;
        }
        omitted.reverse();
        omitted
    }
}

fn json_bytes(summary: &Summary) -> usize {
    serde_json::to_vec(summary)
        .map(|v| v.len())
        .unwrap_or(usize::MAX)
}

fn overflow_key(tick_id: &str, overflow_id: &str, part: usize) -> String {
    format!("{OVERFLOW_PREFIX}{tick_id}.{overflow_id}.{part}")
}

/// Active overflow key prefix kept by `item`, if it references sharded overflow questions.
pub(crate) fn overflow_prefix(item: &Item) -> Option<String> {
    let d = item.digest.as_ref()?;
    (d.overflow_parts > 0 && !d.overflow_id.is_empty())
        .then(|| format!("{OVERFLOW_PREFIX}{}.{}.", item.id, d.overflow_id))
}

async fn write_overflow(
    hub: &dyn Hub,
    tick_id: &str,
    omitted: &[Question],
    part_bytes: usize,
) -> hub::Result<(String, usize)> {
    if omitted.is_empty() {
        return Ok((String::new(), 0));
    }
    let overflow_id = new_id();
    let mut parts = 0usize;
    let mut chunk: Vec<&Question> = Vec::new();
    let mut chunk_bytes = 2usize;
    for q in omitted {
        let q_bytes = serde_json::to_vec(q).map(|v| v.len()).unwrap_or(0) + 1;
        if !chunk.is_empty() && chunk_bytes + q_bytes > part_bytes {
            let name = overflow_key(tick_id, &overflow_id, parts);
            let value = to_value(&chunk).expect("overflow questions are JSON");
            if let Err(e) = hub.doc_create(&name, value).await {
                delete_overflow(hub, tick_id, &overflow_id, parts).await;
                return Err(e);
            }
            parts += 1;
            chunk.clear();
            chunk_bytes = 2;
        }
        chunk.push(q);
        chunk_bytes += q_bytes;
    }
    if !chunk.is_empty() {
        let name = overflow_key(tick_id, &overflow_id, parts);
        let value = to_value(&chunk).expect("overflow questions are JSON");
        if let Err(e) = hub.doc_create(&name, value).await {
            delete_overflow(hub, tick_id, &overflow_id, parts).await;
            return Err(e);
        }
        parts += 1;
    }
    Ok((overflow_id, parts))
}

async fn read_overflow(
    hub: &dyn Hub,
    tick_id: &str,
    overflow_id: &str,
    parts: usize,
) -> hub::Result<Option<Vec<Question>>> {
    let mut out = Vec::new();
    for part in 0..parts {
        let name = overflow_key(tick_id, overflow_id, part);
        let Some(doc) = hub.doc_get(&name).await? else {
            return Ok(None);
        };
        let Ok(mut qs) = serde_json::from_value::<Vec<Question>>(doc.value) else {
            return Ok(None);
        };
        out.append(&mut qs);
    }
    Ok(Some(out))
}

async fn delete_overflow(hub: &dyn Hub, tick_id: &str, overflow_id: &str, parts: usize) {
    if overflow_id.is_empty() || parts == 0 {
        return;
    }
    for part in 0..parts {
        let name = overflow_key(tick_id, overflow_id, part);
        if let Ok(Some(doc)) = hub.doc_get(&name).await {
            let _ = hub.doc_delete(&name, doc.revision).await;
        }
    }
}

async fn delete_item_overflow(hub: &dyn Hub, tick_id: &str) {
    let prefix = format!("{OVERFLOW_PREFIX}{tick_id}.");
    if let Ok(keys) = hub.doc_keys(&prefix).await {
        for name in keys {
            if let Ok(Some(doc)) = hub.doc_get(&name).await {
                let _ = hub.doc_delete(&name, doc.revision).await;
            }
        }
    }
}

/// Delete any `doc.notifier.digest-qs.*` documents no longer referenced by an unsent digest.
pub(crate) async fn prune_overflow(
    hub: &dyn Hub,
    keep_prefixes: &BTreeSet<String>,
) -> hub::Result<()> {
    for name in hub.doc_keys(OVERFLOW_PREFIX).await? {
        if keep_prefixes.iter().any(|p| name.starts_with(p)) {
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

/// Prepared digest ready to be persisted by [`create_tick`].
pub(crate) struct PreparedDigest {
    meta: DigestItem,
    omitted: Vec<Question>,
}

/// Overflow shard cleanup token returned with [`DigestSend::Updated`].
pub(crate) struct OverflowSwap {
    old: Option<(String, usize)>,
    new: Option<(String, usize)>,
}

impl OverflowSwap {
    pub(crate) async fn finish(self, hub: &dyn Hub, tick_id: &str, committed: bool) {
        let drop_it = if committed { self.old } else { self.new };
        if let Some((id, parts)) = drop_it {
            delete_overflow(hub, tick_id, &id, parts).await;
        }
    }
}

/// Outcome of refreshing a pending digest item right before a send attempt.
pub(crate) enum DigestSend {
    /// Unchanged: send as-is.
    Send,
    /// Updated: caller persists `Item` before sending, then calls [`OverflowSwap::finish`].
    Updated(OverflowSwap),
    /// Everything in the digest was pruned (or cursor already settled past it): drop & settle.
    Drop,
}

/// Result of preparing a `digest` schedule tick in the event handler.
pub(crate) enum TickPlan {
    /// Already handled (stale, empty, or already has an item).
    Done { has_item: bool },
    /// Recorded in `deferred`; wake and hold are applied when it materializes on settlement.
    Deferred,
    /// Ready to create a fresh digest item.
    Create(Box<PreparedDigest>),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Claim {
    Claimed,
    Stale,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DeferResult {
    Recorded,
    AlreadySettled,
    NoPending,
}

async fn load(hub: &dyn Hub) -> hub::Result<(Cursor, Option<Revision>)> {
    let Some(doc) = hub.doc_get(RECORD).await? else {
        return Ok((Cursor::default(), None));
    };
    let cursor: Cursor = serde_json::from_value(doc.value)
        .map_err(|e| HubError::Invalid(format!("{RECORD} is not a digest cursor: {e}")))?;
    Ok((cursor, Some(doc.revision)))
}

async fn update(hub: &dyn Hub, mut change: impl FnMut(&mut Cursor) -> bool) -> hub::Result<Cursor> {
    loop {
        let (mut cursor, at) = load(hub).await?;
        if !change(&mut cursor) {
            return Ok(cursor);
        }
        if cursor.through >= cursor.missed {
            cursor.missed = 0;
        }
        let value = to_value(&cursor).expect("a cursor is JSON");
        let written = match at {
            Some(at) => hub.doc_update(RECORD, value, at).await,
            None => hub.doc_create(RECORD, value).await,
        };
        match written {
            Ok(_) => return Ok(cursor),
            Err(HubError::Conflict { .. }) => {}
            Err(e) => return Err(e),
        }
    }
}

async fn missed_tick(hub: &dyn Hub, seq: u64) -> hub::Result<()> {
    update(hub, |cursor| {
        if seq <= cursor.through.max(cursor.missed)
            || cursor.pending.as_ref().is_some_and(|p| p.through >= seq)
            || cursor.deferred.as_ref().is_some_and(|d| d.through >= seq)
        {
            return false;
        }
        cursor.missed = seq;
        true
    })
    .await?;
    Ok(())
}

/// Advance `through` for an empty window ONLY if no digest is pending and `through` is still
/// at `expected_after`. Never clears an unrelated pending digest.
async fn advance_empty(
    hub: &dyn Hub,
    expected_after: u64,
    expected_hub_store_after: Option<u64>,
    through: u64,
) -> hub::Result<bool> {
    let mut advanced = false;
    update(hub, |cursor| {
        advanced = false;
        if cursor.pending.is_some()
            || cursor.through != expected_after
            || cursor.hub_store_after != expected_hub_store_after
            || through <= cursor.through
        {
            return false;
        }
        cursor.through = through;
        cursor.hub_store_after = None;
        if cursor
            .deferred
            .as_ref()
            .is_some_and(|d| d.through <= through)
        {
            cursor.deferred = None;
        }
        advanced = true;
        true
    })
    .await?;
    Ok(advanced)
}

/// Claim `pending = { item, through }` ONLY if it is already that same pending or if no other
/// digest is pending and `cursor.through == expected_after`.
async fn claim_pending(
    hub: &dyn Hub,
    item: &str,
    expected_after: u64,
    expected_hub_store_after: Option<u64>,
    through: u64,
) -> hub::Result<Claim> {
    let cursor = update(hub, |cursor| {
        if cursor
            .pending
            .as_ref()
            .is_some_and(|p| p.item == item && p.through == through)
        {
            if cursor
                .deferred
                .as_ref()
                .is_some_and(|d| d.through <= through)
            {
                cursor.deferred = None;
                return true;
            }
            return false;
        }
        if cursor.pending.is_some()
            || cursor.through != expected_after
            || cursor.hub_store_after != expected_hub_store_after
            || through <= cursor.through
        {
            return false;
        }
        cursor.pending = Some(Pending {
            item: item.to_owned(),
            through,
        });
        if cursor
            .deferred
            .as_ref()
            .is_some_and(|d| d.through <= through)
        {
            cursor.deferred = None;
        }
        true
    })
    .await?;
    let claimed = cursor
        .pending
        .as_ref()
        .is_some_and(|p| p.item == item && p.through == through);
    Ok(if claimed {
        Claim::Claimed
    } else {
        Claim::Stale
    })
}

/// Record a later tick in `deferred` ONLY while a digest is still `pending`.
/// Returns `NoPending` if `pending` settled concurrently so the caller handles the tick directly.
async fn record_deferred(hub: &dyn Hub, item: &str, through: u64) -> hub::Result<DeferResult> {
    let cursor = update(hub, |cursor| {
        if cursor.through >= through || cursor.pending.is_none() {
            return false;
        }
        if cursor
            .deferred
            .as_ref()
            .is_some_and(|d| d.through >= through)
        {
            return false;
        }
        cursor.deferred = Some(Deferred {
            item: item.to_owned(),
            through,
        });
        true
    })
    .await?;
    if cursor.through >= through {
        Ok(DeferResult::AlreadySettled)
    } else if cursor.pending.is_none() {
        Ok(DeferResult::NoPending)
    } else {
        Ok(DeferResult::Recorded)
    }
}

/// Clear `pending` (if it matches `item_id`) or recover a crash-settled digest item at
/// `after == cursor.through`, advancing `through` and clearing covered `deferred` entries.
async fn settle_pending(
    hub: &dyn Hub,
    item_id: &str,
    after: u64,
    expected_hub_store_after: Option<u64>,
    through: u64,
    hub_store_after: Option<u64>,
) -> hub::Result<()> {
    update(hub, |cursor| {
        let mut changed = false;
        if let Some(pending) = cursor.pending.as_ref().filter(|p| p.item == item_id) {
            cursor.through = cursor.through.max(pending.through);
            cursor.hub_store_after = hub_store_after.filter(|&s| s < cursor.through);
            cursor.pending = None;
            changed = true;
        } else if cursor.pending.is_none()
            && cursor.through == after
            && cursor.hub_store_after == expected_hub_store_after
            && through > cursor.through
        {
            cursor.through = through;
            cursor.hub_store_after = hub_store_after.filter(|&s| s < cursor.through);
            changed = true;
        }
        if cursor
            .deferred
            .as_ref()
            .is_some_and(|d| d.through <= cursor.through)
        {
            cursor.deferred = None;
            changed = true;
        }
        changed
    })
    .await?;
    Ok(())
}

pub(crate) async fn record_sent_hub_stores(
    hub: &dyn Hub,
    meta: &DigestItem,
    item_id: &str,
) -> hub::Result<()> {
    let shown = meta.shown_hub_stores.min(meta.summary.hub_stores.len());
    for store in &meta.summary.hub_stores[..shown] {
        if !store.key.is_empty() && !store.since.is_empty() {
            stall::record_hub_store_delivered(hub, &store.key, &store.since, item_id).await?;
        }
    }
    Ok(())
}

async fn settle_item_cursor(
    hub: &dyn Hub,
    item: &Item,
    fallback_after: u64,
    fallback_through: u64,
) -> hub::Result<()> {
    let (after, expected_hub_store_after, through, next_hub_store_after) =
        if let Some(meta) = item.digest.as_ref() {
            let sent = item.state == ItemState::Sent;
            if sent {
                record_sent_hub_stores(hub, meta, &item.id).await?;
            }
            let next = meta.next_hub_store_after(sent);
            (meta.after, meta.hub_store_after, meta.through, next)
        } else {
            (fallback_after, None, fallback_through, None)
        };
    settle_pending(
        hub,
        &item.id,
        after,
        expected_hub_store_after,
        through,
        next_hub_store_after,
    )
    .await
}

async fn clear_stale_deferred(hub: &dyn Hub) -> hub::Result<()> {
    update(hub, |cursor| {
        if cursor
            .deferred
            .as_ref()
            .is_some_and(|d| d.through <= cursor.through)
        {
            cursor.deferred = None;
            true
        } else {
            false
        }
    })
    .await?;
    Ok(())
}

async fn clear_missing_pending(hub: &dyn Hub, item_id: &str) -> hub::Result<Cursor> {
    update(hub, |cursor| {
        let matches = |p: &Pending| p.item == item_id;
        if cursor.pending.as_ref().is_some_and(matches) {
            cursor.pending = None;
            true
        } else {
            false
        }
    })
    .await
}

/// Advance the cursor after a digest item settles as `sent` (or `dropped`), then materialize
/// any deferred tick that arrived while it was pending.
pub(crate) async fn settle(
    hub: &dyn Hub,
    item: &Item,
    fallback: (u64, u64),
    from: Time,
    settings: &Settings,
    queue: &Queue,
    waker: &Waker,
) -> hub::Result<()> {
    settle_item_cursor(hub, item, fallback.0, fallback.1).await?;
    delete_item_overflow(hub, &item.id).await;
    drain_deferred(hub, from, settings, queue, waker).await
}

/// Reconcile any pending digest cursor against its item document at startup or before a tick,
/// and drain any deferred tick once no digest is pending.
pub(crate) async fn reconcile(
    hub: &dyn Hub,
    from: Time,
    settings: &Settings,
    queue: &Queue,
    waker: &Waker,
) -> hub::Result<Cursor> {
    let (cursor, _) = load(hub).await?;
    let cursor = if let Some(pending) = cursor.pending.clone() {
        let name = format!("{PREFIX}{}", pending.item);
        let item = match hub.doc_get(&name).await? {
            None => None,
            Some(doc) => match serde_json::from_value::<Item>(doc.value) {
                Ok(item) => Some(item),
                Err(e) => {
                    tracing::error!(item = name, "not an item, clearing pending digest: {e}");
                    None
                }
            },
        };
        match item {
            Some(item) if matches!(item.state, ItemState::Unsent | ItemState::Pending) => cursor,
            Some(item) if matches!(item.state, ItemState::Sent | ItemState::Dropped) => {
                settle_item_cursor(hub, &item, cursor.through, pending.through).await?;
                delete_item_overflow(hub, &pending.item).await;
                load(hub).await?.0
            }
            _ => clear_missing_pending(hub, &pending.item).await?,
        }
    } else {
        cursor
    };
    if cursor.pending.is_none() && cursor.deferred.is_some() {
        drain_deferred(hub, from, settings, queue, waker).await?;
        return load(hub).await.map(|(c, _)| c);
    }
    Ok(cursor)
}

/// Heal an unsent digest item found during startup `restore` (e.g. after a crash between
/// creating the item and recording `pending`). Returns `false` if the item is stale and was
/// dropped so `restore` should not queue it.
pub(crate) async fn recover_unsent(hub: &dyn Hub, item: &Item) -> hub::Result<bool> {
    let Some(meta) = item.digest.as_ref() else {
        return Ok(true);
    };
    match claim_pending(
        hub,
        &item.id,
        meta.after,
        meta.hub_store_after,
        meta.through,
    )
    .await?
    {
        Claim::Claimed => Ok(true),
        Claim::Stale => {
            drop_unsent_item(hub, &item.name()).await?;
            Ok(false)
        }
    }
}

async fn drain_deferred(
    hub: &dyn Hub,
    from: Time,
    settings: &Settings,
    queue: &Queue,
    waker: &Waker,
) -> hub::Result<()> {
    loop {
        let (cursor, _) = load(hub).await?;
        if cursor.pending.is_some() {
            return Ok(());
        }
        let Some(deferred) = cursor.deferred else {
            return Ok(());
        };
        if deferred.through <= cursor.through {
            clear_stale_deferred(hub).await?;
            continue;
        }
        let prev = deferred.through;
        materialize(
            hub,
            &deferred.item,
            deferred.through,
            cursor.through,
            cursor.hub_store_after,
            from,
            settings,
            queue,
            waker,
        )
        .await?;
        let (after, _) = load(hub).await?;
        if after.pending.is_none() && after.deferred.as_ref().is_some_and(|d| d.through == prev) {
            return Ok(());
        }
    }
}

async fn drop_unsent_item(hub: &dyn Hub, item_name: &str) -> hub::Result<()> {
    loop {
        let Some(doc) = hub.doc_get(item_name).await? else {
            return Ok(());
        };
        let Ok(mut item) = serde_json::from_value::<Item>(doc.value) else {
            return Ok(());
        };
        if item.state != ItemState::Unsent {
            return Ok(());
        }
        item.state = ItemState::Dropped;
        item.next_at = None;
        let value = to_value(&item).expect("an item is JSON");
        match hub.doc_update(item_name, value, doc.revision).await {
            Ok(_) => {
                if item.digest.as_ref().is_some_and(|d| d.overflow_parts > 0) {
                    delete_item_overflow(hub, &item.id).await;
                }
                return Ok(());
            }
            Err(HubError::Conflict { .. }) => {}
            Err(e) => return Err(e),
        }
    }
}

/// Evaluate a validated `evt.scheduler.tick` for the `digest` schedule: reconciles any
/// pending/deferred state, defers if another digest is pending (retrying if it just settled),
/// advances empty windows, or returns [`TickPlan::Create`] for a fresh digest item.
pub(crate) async fn prepare_tick(
    hub: &dyn Hub,
    msg: &Message,
    from: Time,
    settings: &Settings,
    queue: &Queue,
    waker: &Waker,
) -> hub::Result<TickPlan> {
    loop {
        let cursor = reconcile(hub, from, settings, queue, waker).await?;
        let now = hub.clock().now();
        let not_after = msg.body["not_after"].as_str().and_then(parse_stamp);
        let stale = not_after.is_some_and(|until| now > until);
        if let Some(pending) = &cursor.pending {
            if pending.item == msg.env.id {
                let name = format!("{PREFIX}{}", pending.item);
                if let Some(doc) = hub.doc_get(&name).await?
                    && let Ok(item) = serde_json::from_value::<Item>(doc.value)
                    && item.state == ItemState::Unsent
                {
                    let holds = wake::holds(hub).await?;
                    queue.add(&item, now, holds.get(&item.id));
                }
                return Ok(TickPlan::Done { has_item: true });
            }
            if !stale && msg.place.seq > pending.through {
                match record_deferred(hub, &msg.env.id, msg.place.seq).await? {
                    DeferResult::Recorded => return Ok(TickPlan::Deferred),
                    DeferResult::AlreadySettled => {
                        return Ok(TickPlan::Done { has_item: false });
                    }
                    DeferResult::NoPending => continue,
                }
            }
            if stale && msg.place.seq > pending.through {
                missed_tick(hub, msg.place.seq).await?;
            }
            return Ok(TickPlan::Done { has_item: false });
        }
        if msg.place.seq <= cursor.through {
            return Ok(TickPlan::Done { has_item: false });
        }
        // Crash recovery: item was created before `pending` was written.
        let item_name = format!("{PREFIX}{}", msg.env.id);
        if let Some(doc) = hub.doc_get(&item_name).await?
            && let Ok(item) = serde_json::from_value::<Item>(doc.value)
        {
            let (after, hub_store_after) = item
                .digest
                .as_ref()
                .map_or((cursor.through, cursor.hub_store_after), |d| {
                    (d.after, d.hub_store_after)
                });
            let seq = msg.place.seq;
            match item.state {
                ItemState::Unsent => {
                    match claim_pending(hub, &msg.env.id, after, hub_store_after, seq).await? {
                        Claim::Claimed => {
                            let holds = wake::holds(hub).await?;
                            queue.add(&item, now, holds.get(&item.id));
                            return Ok(TickPlan::Done { has_item: true });
                        }
                        Claim::Stale => {
                            drop_unsent_item(hub, &item_name).await?;
                            continue;
                        }
                    }
                }
                ItemState::Sent | ItemState::Dropped => {
                    settle(hub, &item, (after, seq), from, settings, queue, waker).await?;
                    return Ok(TickPlan::Done { has_item: true });
                }
                ItemState::Pending => return Ok(TickPlan::Done { has_item: true }),
            }
        }
        if stale {
            missed_tick(hub, msg.place.seq).await?;
            return Ok(TickPlan::Done { has_item: false });
        }
        let (after, through) = (cursor.through, msg.place.seq);
        let prepared = assemble_item(
            hub,
            after,
            cursor.hub_store_after,
            through,
            from,
            &settings.tuning,
            queue,
            SUMMARY_BYTES,
        )
        .await?;
        if prepared.meta.summary.is_empty() {
            if advance_empty(hub, cursor.through, cursor.hub_store_after, msg.place.seq).await? {
                forget_scan(queue, through);
                return Ok(TickPlan::Done { has_item: false });
            }
            continue;
        }
        return Ok(TickPlan::Create(Box::new(prepared)));
    }
}

/// Create the digest item planned by [`prepare_tick`], applying `hold` when a `wakes` row at
/// stage `instead` holds the digest for the deputy.
pub(crate) async fn create_tick(
    hub: &dyn Hub,
    msg: &Message,
    prepared: PreparedDigest,
    settings: &Settings,
    queue: &Queue,
    hold: Option<&Hold>,
) -> hub::Result<bool> {
    create_item(hub, &msg.env.id, prepared, settings, queue, hold).await
}

#[allow(clippy::too_many_arguments)]
async fn materialize(
    hub: &dyn Hub,
    tick_id: &str,
    through_seq: u64,
    after_seq: u64,
    hub_store_after: Option<u64>,
    from: Time,
    settings: &Settings,
    queue: &Queue,
    waker: &Waker,
) -> hub::Result<bool> {
    let item_name = format!("{PREFIX}{tick_id}");
    let rules = hub.doc_get(RULES).await?.map(|d| d.value);
    let tick_msg = hub
        .read_at(&Place::new(EVENTS, through_seq))
        .await?
        .filter(|m| m.env.id == tick_id);
    let prepared = assemble_item(
        hub,
        after_seq,
        hub_store_after,
        through_seq,
        from,
        &settings.tuning,
        queue,
        SUMMARY_BYTES,
    )
    .await?;
    if prepared.meta.summary.is_empty() {
        if let (Some(rules), Some(msg)) = (rules.as_ref(), tick_msg.as_ref()) {
            waker.take(rules, msg, false, false).await?;
        }
        if advance_empty(hub, after_seq, hub_store_after, through_seq).await? {
            forget_scan(queue, through_seq);
            drop_unsent_item(hub, &item_name).await?;
        }
        waker.finish_hold(tick_id);
        return Ok(false);
    }
    let waits = match (rules.as_ref(), tick_msg.as_ref()) {
        (Some(r), Some(m)) => wake::may_wait(r, m),
        _ => false,
    };
    if waits {
        let rules = rules.as_ref().expect("waits needs rules");
        let msg = tick_msg.as_ref().expect("waits needs tick");
        let guard = waker.hold_lock.lock().await;
        waker.defer_hold(tick_id);
        let hold = waker.take(rules, msg, true, true).await?;
        let created = create_item(hub, tick_id, prepared, settings, queue, hold.as_ref()).await?;
        waker.finish_hold(tick_id);
        drop(guard);
        waker.stir.notify_one();
        return Ok(created);
    }
    if let (Some(rules), Some(msg)) = (rules.as_ref(), tick_msg.as_ref()) {
        waker.take(rules, msg, true, false).await?;
    }
    let created = create_item(hub, tick_id, prepared, settings, queue, None).await?;
    waker.finish_hold(tick_id);
    waker.stir.notify_one();
    Ok(created)
}

async fn create_item(
    hub: &dyn Hub,
    tick_id: &str,
    prepared: PreparedDigest,
    settings: &Settings,
    queue: &Queue,
    hold: Option<&Hold>,
) -> hub::Result<bool> {
    let now = hub.clock().now();
    let item_name = format!("{PREFIX}{tick_id}");
    let mut meta = prepared.meta;
    let (after_seq, hub_store_after, through_seq) =
        (meta.after, meta.hub_store_after, meta.through);
    let (oid, parts) = write_overflow(hub, tick_id, &prepared.omitted, OVERFLOW_PART_BYTES).await?;
    meta.overflow_id = oid.clone();
    meta.overflow_parts = parts;
    let (title, priority, link, shown_hub_stores) = render_counted(&meta.summary, settings);
    meta.shown_hub_stores = shown_hub_stores;
    let mut item = Item::digest_at(tick_id, meta, title, priority, link, now);
    if let Some(hold) = hold.filter(|h| h.until > now) {
        item.next_at = Some(hold.until);
    }
    let value = to_value(&item).expect("an item is JSON");
    let stored = match hub.doc_create(&item_name, value).await {
        Ok(_) => Some(item),
        Err(HubError::Conflict { .. }) => {
            delete_overflow(hub, tick_id, &oid, parts).await;
            let doc = hub.doc_get(&item_name).await?;
            doc.and_then(|d| serde_json::from_value::<Item>(d.value).ok())
        }
        // Uncertain outcome (e.g. write timeout): `doc_create` may have committed with `oid`,
        // so keep its shards until settlement or startup `restore` reconciles references.
        Err(e) => return Err(e),
    };
    match stored {
        Some(item) if item.state == ItemState::Unsent => {
            let claim =
                claim_pending(hub, tick_id, after_seq, hub_store_after, through_seq).await?;
            if claim == Claim::Claimed {
                forget_scan(queue, through_seq);
                queue.add(&item, now, hold);
                Ok(true)
            } else {
                drop_unsent_item(hub, &item_name).await?;
                Ok(false)
            }
        }
        Some(item) if matches!(item.state, ItemState::Sent | ItemState::Dropped) => {
            settle_item_cursor(hub, &item, after_seq, through_seq).await?;
            delete_item_overflow(hub, tick_id).await;
            Ok(true)
        }
        _ => Ok(false),
    }
}

/// Prune answered/withdrawn `p2` questions from a digest item right before a channel send,
/// using the `DigestItem` stored on `item` and any sharded overflow question documents.
pub(crate) async fn prepare_send(
    hub: &dyn Hub,
    item: &mut Item,
    from: Time,
    settings: &Settings,
) -> hub::Result<DigestSend> {
    prepare_send_bounded(
        hub,
        item,
        from,
        settings,
        SUMMARY_BYTES,
        OVERFLOW_PART_BYTES,
    )
    .await
}

async fn prepare_send_bounded(
    hub: &dyn Hub,
    item: &mut Item,
    from: Time,
    settings: &Settings,
    max_bytes: usize,
    part_bytes: usize,
) -> hub::Result<DigestSend> {
    let Some(meta) = item.digest.as_ref() else {
        return Ok(DigestSend::Send);
    };
    let (cursor, _) = load(hub).await?;
    if cursor.through >= meta.through {
        return Ok(DigestSend::Drop);
    }
    let has_questions = !meta.summary.questions.is_empty() || meta.summary.extra_questions > 0;
    let has_hub_stores = !meta.summary.hub_stores.is_empty() || meta.summary.extra_hub_stores > 0;
    if !has_questions && !has_hub_stores {
        return Ok(DigestSend::Send);
    }
    let mut updated = meta.summary.clone();
    let mut new_overflow_id = meta.overflow_id.clone();
    let mut new_overflow_parts = meta.overflow_parts;
    let mut swap = OverflowSwap {
        old: None,
        new: None,
    };
    let chars = settings.tuning.title_chars as usize;
    let mut need_compact = false;

    if has_hub_stores {
        let before = updated.hub_stores.len();
        let mut kept = Vec::with_capacity(before);
        for store in updated.hub_stores.drain(..) {
            let told = match store.told_name() {
                Some(name) => hub.doc_get(&name).await?.is_some(),
                None => false,
            };
            if !told {
                kept.push(store);
            }
        }
        updated.hub_stores = kept;
        if updated.extra_hub_stores > 0 {
            let scan = assemble_hub_stores(
                hub,
                meta.hub_store_start(),
                meta.through,
                from,
                settings.tuning.batch(),
            )
            .await?;
            if !scan.gapped
                && (updated.hub_stores.len() < before
                    || scan.hub_stores.len() < before + updated.extra_hub_stores)
            {
                updated.hub_stores = scan.hub_stores;
                updated.extra_hub_stores = 0;
                need_compact = true;
            }
        }
    }

    if meta.overflow_parts > 0 {
        let loaded = if meta.overflow_id.is_empty() {
            None
        } else {
            read_overflow(hub, &item.id, &meta.overflow_id, meta.overflow_parts).await?
        };
        let Some(extra) = loaded else {
            return Err(HubError::Invalid(format!(
                "digest {} is missing overflow shard {}",
                item.id, meta.overflow_id
            )));
        };
        let mut all = updated.questions.clone();
        all.extend(extra);
        let before = all.len();
        prune_questions(hub, &mut all, meta.through, settings.tuning.batch()).await?;
        if all.len() < before || need_compact {
            updated.questions = all;
            updated.extra_questions = 0;
            let omitted = updated.compact_with(chars, &settings.tuning, max_bytes);
            let (oid, parts) = write_overflow(hub, &item.id, &omitted, part_bytes).await?;
            swap.old = Some((meta.overflow_id.clone(), meta.overflow_parts));
            if parts > 0 {
                swap.new = Some((oid.clone(), parts));
            }
            new_overflow_id = oid;
            new_overflow_parts = parts;
        }
    } else {
        if has_questions {
            prune_questions(
                hub,
                &mut updated.questions,
                meta.through,
                settings.tuning.batch(),
            )
            .await?;
            if updated.extra_questions > 0 {
                // Pre-upgrade item without overflow shards: rescan when the EVT window is intact.
                let scan = assemble_questions(
                    hub,
                    meta.after,
                    meta.through,
                    from,
                    settings.tuning.batch(),
                )
                .await?;
                if !scan.gapped {
                    updated.questions = scan.open;
                    updated.extra_questions = 0;
                    need_compact = true;
                }
            }
        }
        if need_compact {
            let omitted = updated.compact_with(chars, &settings.tuning, max_bytes);
            let (oid, parts) = write_overflow(hub, &item.id, &omitted, part_bytes).await?;
            if parts > 0 {
                swap.new = Some((oid.clone(), parts));
            }
            new_overflow_id = oid;
            new_overflow_parts = parts;
        }
    }

    if updated.is_empty() {
        swap.finish(hub, &item.id, false).await;
        if let Some(meta) = item.digest.as_mut() {
            meta.summary = updated;
            meta.shown_hub_stores = 0;
        }
        return Ok(DigestSend::Drop);
    }
    let (title, priority, link, shown_hub_stores) = render_counted(&updated, settings);
    let changed = updated != meta.summary
        || shown_hub_stores != meta.shown_hub_stores
        || new_overflow_id != meta.overflow_id
        || new_overflow_parts != meta.overflow_parts
        || item.title != title
        || item.priority != priority
        || item.link != link;
    if !changed {
        swap.finish(hub, &item.id, false).await;
        return Ok(DigestSend::Send);
    }
    item.title = title;
    item.priority = priority;
    item.link = link;
    if let Some(meta) = item.digest.as_mut() {
        meta.summary = updated;
        meta.shown_hub_stores = shown_hub_stores;
        meta.overflow_id = new_overflow_id;
        meta.overflow_parts = new_overflow_parts;
    }
    Ok(DigestSend::Updated(swap))
}

/// Immediately prune a queued pending digest when an `evt.owner.answer` or `withdraw` arrives,
/// dropping an empty `p2`-only digest without waiting for retry backoff.
pub(crate) async fn prune_pending(
    hub: &dyn Hub,
    from: Time,
    settings: &Settings,
    queue: &Queue,
    waker: &Waker,
) -> hub::Result<()> {
    prune_pending_bounded(
        hub,
        from,
        settings,
        queue,
        waker,
        SUMMARY_BYTES,
        OVERFLOW_PART_BYTES,
    )
    .await
}

async fn prune_pending_bounded(
    hub: &dyn Hub,
    from: Time,
    settings: &Settings,
    queue: &Queue,
    waker: &Waker,
    max_bytes: usize,
    part_bytes: usize,
) -> hub::Result<()> {
    loop {
        let (cursor, _) = load(hub).await?;
        let Some(pending) = cursor.pending else {
            return Ok(());
        };
        let name = format!("{PREFIX}{}", pending.item);
        let Some(doc) = hub.doc_get(&name).await? else {
            return Ok(());
        };
        let Ok(mut item) = serde_json::from_value::<Item>(doc.value) else {
            return Ok(());
        };
        if matches!(item.state, ItemState::Sent | ItemState::Dropped) {
            let after = item.digest.as_ref().map_or(cursor.through, |d| d.after);
            let seq = pending.through;
            settle(hub, &item, (after, seq), from, settings, queue, waker).await?;
            queue.drop_entry(&name);
            return Ok(());
        }
        if item.state != ItemState::Unsent {
            return Ok(());
        }
        match prepare_send_bounded(hub, &mut item, from, settings, max_bytes, part_bytes).await? {
            DigestSend::Send => return Ok(()),
            DigestSend::Drop => {
                let after = item.digest.as_ref().map_or(cursor.through, |d| d.after);
                let seq = pending.through;
                item.state = ItemState::Dropped;
                item.next_at = None;
                let value = to_value(&item).expect("an item is JSON");
                match hub.doc_update(&name, value, doc.revision).await {
                    Ok(_) => {
                        queue.bump_epoch();
                        settle(hub, &item, (after, seq), from, settings, queue, waker).await?;
                        queue.drop_entry(&name);
                        return Ok(());
                    }
                    Err(HubError::Conflict { .. }) => continue,
                    Err(e) => return Err(e),
                }
            }
            DigestSend::Updated(swap) => {
                let value = to_value(&item).expect("an item is JSON");
                match hub.doc_update(&name, value, doc.revision).await {
                    Ok(_) => {
                        queue.bump_epoch();
                        swap.finish(hub, &item.id, true).await;
                        return Ok(());
                    }
                    Err(HubError::Conflict { .. }) => {
                        swap.finish(hub, &item.id, false).await;
                    }
                    // Uncertain outcome (e.g. write timeout): keep new shards until
                    // settlement or startup `restore` reconciles references.
                    Err(e) => return Err(e),
                }
            }
        }
    }
}

/// Remove questions resolved after the last checked place through the current tail.
async fn prune_questions_evt(
    hub: &dyn Hub,
    questions: &mut Vec<Question>,
    at: &mut u64,
    limit: std::num::NonZeroUsize,
) -> hub::Result<()> {
    if questions.is_empty() {
        return Ok(());
    }
    let tail = hub.events_tail().await?.seq;
    let filters = [ANSWER.to_owned(), QUESTION.to_owned()];
    walk_events(hub, &filters, at, tail, limit, |step| {
        if let EventStep::Event(m) = step {
            questions.retain(|q| {
                let asked = Asked {
                    ask: q.id.clone(),
                    seat: q.seat.clone(),
                };
                !resolves_question(m, &asked)
            });
        }
        questions.is_empty()
    })
    .await?;
    Ok(())
}

/// Remove questions that are closed in `doc.owner.thread.<id>` or already answered/withdrawn
/// in `EVT` after `after_seq`.
async fn prune_questions(
    hub: &dyn Hub,
    questions: &mut Vec<Question>,
    mut after_seq: u64,
    limit: std::num::NonZeroUsize,
) -> hub::Result<()> {
    let mut open = Vec::with_capacity(questions.len());
    for q in questions.drain(..) {
        if !thread_closed(hub, &q.id).await? {
            open.push(q);
        }
    }
    *questions = open;
    prune_questions_evt(hub, questions, &mut after_seq, limit).await
}

struct QuestionScan {
    open: Vec<Question>,
    gapped: bool,
}

async fn scan_window(
    hub: &dyn Hub,
    filters: &[String],
    after_seq: u64,
    through_seq: u64,
    from: Time,
    limit: std::num::NonZeroUsize,
) -> hub::Result<(Scan, bool)> {
    let mut at = after_seq;
    let mut scan = Scan::default();
    let mut gapped = false;
    walk_events(hub, filters, &mut at, through_seq, limit, |step| {
        match step {
            EventStep::Gap { .. } => gapped = true,
            EventStep::Event(m) if after_seq != 0 || m.accepted_at().is_none_or(|t| t >= from) => {
                scan.take(m)
            }
            _ => {}
        }
        false
    })
    .await?;
    Ok((scan, gapped))
}

/// Re-scan only the `p2` questions in `(after_seq, through_seq]` (fallback for pre-upgrade
/// items without sharded overflow documents).
async fn assemble_questions(
    hub: &dyn Hub,
    after_seq: u64,
    through_seq: u64,
    from: Time,
    limit: std::num::NonZeroUsize,
) -> hub::Result<QuestionScan> {
    let filters = [QUESTION.to_owned(), ANSWER.to_owned()];
    let (mut scan, gapped) =
        scan_window(hub, &filters, after_seq, through_seq, from, limit).await?;
    let mut questions = Vec::new();
    for id in scan.p2_order {
        let Some((event_id, seat, title)) = scan.p2_map.remove(&id) else {
            continue;
        };
        if has_item(hub, &event_id).await? {
            continue;
        }
        questions.push(Question { id, seat, title });
    }
    prune_questions(hub, &mut questions, through_seq, limit).await?;
    Ok(QuestionScan {
        open: questions,
        gapped,
    })
}

struct HubStoreScan {
    hub_stores: Vec<HubStore>,
    gapped: bool,
}

async fn filter_hub_stores(
    hub: &dyn Hub,
    entries: &[(String, String, HubStore)],
) -> hub::Result<Vec<HubStore>> {
    let mut excluded = HashSet::new();
    for (event_id, told, _) in entries {
        if !excluded.contains(told.as_str())
            && (hub.doc_get(told).await?.is_some() || has_item(hub, event_id).await?)
        {
            excluded.insert(told.as_str());
        }
    }
    let mut out = Vec::new();
    let mut crossings = HashSet::new();
    for (_, told, store) in entries {
        if !excluded.contains(told.as_str()) && crossings.insert(told.as_str()) {
            out.push(store.clone());
        }
    }
    Ok(out)
}

async fn assemble_hub_stores(
    hub: &dyn Hub,
    after_seq: u64,
    through_seq: u64,
    from: Time,
    limit: std::num::NonZeroUsize,
) -> hub::Result<HubStoreScan> {
    let filters = [stall::KIND.to_owned()];
    let (scan, gapped) = scan_window(hub, &filters, after_seq, through_seq, from, limit).await?;
    let hub_stores = filter_hub_stores(hub, &scan.hub_stores).await?;
    Ok(HubStoreScan { hub_stores, gapped })
}

/// One in-process prefix, also usable by a later tick if this one expires.
/// It has no authority to settle an item or advance the durable cursor.
pub(crate) struct Progress {
    after: u64,
    hub_store_after: u64,
    hub_store_at: u64,
    from: Time,
    at: u64,
    scan: Scan,
    suffix: Option<Suffix>,
}

/// Post-tick answers and withdrawals affect only this tick's candidates.
/// Keep the surviving questions and their checked place together.
struct Suffix {
    at: u64,
    open: Vec<Question>,
}

impl Suffix {
    fn new(scan: &Scan, at: u64) -> Self {
        let mut candidates = scan.p2_map.clone();
        let open = scan
            .p2_order
            .iter()
            .filter_map(|id| {
                let (_, seat, title) = candidates.remove(id)?;
                Some(Question {
                    id: id.clone(),
                    seat,
                    title,
                })
            })
            .collect();
        Self { at, open }
    }
}

/// Release the accumulated events once the item or empty window is durable.
fn forget_scan(queue: &Queue, through: u64) {
    if let Ok(mut saved) = queue.digest_scan.try_lock()
        && saved.as_ref().is_some_and(|p| p.at <= through)
    {
        *saved = None;
    }
}

/// Scan `EVT` by place from `(after_seq, through_seq]`, skip events that already had their
/// own immediate `doc.notifier.item.<id>` when handled, read set-aside items from
/// `doc.state.unit.*`, and compact into a bounded [`DigestItem`] plus any omitted open
/// questions to store in sharded overflow documents.
#[allow(clippy::too_many_arguments)]
async fn assemble_item(
    hub: &dyn Hub,
    after_seq: u64,
    hub_store_after: Option<u64>,
    through_seq: u64,
    from: Time,
    tuning: &Tuning,
    queue: &Queue,
    max_bytes: usize,
) -> hub::Result<PreparedDigest> {
    let hub_store_start = hub_store_after.unwrap_or(after_seq).min(after_seq);
    let filters = SCAN_FILTERS.map(str::to_owned);
    let mut saved = queue.digest_scan.lock().await;
    if saved.as_ref().is_none_or(|p| {
        p.after != after_seq
            || p.hub_store_after != hub_store_start
            || p.from != from
            || p.at > through_seq
    }) {
        *saved = Some(Progress {
            after: after_seq,
            hub_store_after: hub_store_start,
            hub_store_at: hub_store_start,
            from,
            at: after_seq,
            scan: Scan::default(),
            suffix: None,
        });
    }
    let Progress {
        hub_store_at,
        at,
        scan,
        suffix,
        ..
    } = saved.as_mut().expect("initialized above");
    if *at < through_seq {
        // A later tick must include all event kinds up to its own boundary.
        *suffix = None;
    }
    if *hub_store_at < after_seq {
        let stall_filter = [stall::KIND.to_owned()];
        walk_events(
            hub,
            &stall_filter,
            hub_store_at,
            after_seq,
            tuning.batch(),
            |step| {
                if let EventStep::Event(m) = step
                    && (hub_store_start != 0 || m.accepted_at().is_none_or(|t| t >= from))
                {
                    scan.take_hub_store(m);
                }
                false
            },
        )
        .await?;
    }
    walk_events(hub, &filters, at, through_seq, tuning.batch(), |step| {
        if let EventStep::Event(m) = step
            && (after_seq != 0 || m.accepted_at().is_none_or(|t| t >= from))
        {
            scan.take(m);
        }
        false
    })
    .await?;

    let suffix = suffix.get_or_insert_with(|| Suffix::new(scan, through_seq));
    // Recheck live documents on each attempt. Only EVT resolutions are
    // permanent for this window. An existing item preserves urgent routing.
    let mut excluded = HashSet::new();
    for q in &suffix.open {
        let (event_id, _, _) = &scan.p2_map[&q.id];
        if has_item(hub, event_id).await? || thread_closed(hub, &q.id).await? {
            excluded.insert(q.id.clone());
        }
    }
    let questions = if excluded.len() == suffix.open.len() {
        Vec::new()
    } else {
        prune_questions_evt(hub, &mut suffix.open, &mut suffix.at, tuning.batch()).await?;
        suffix
            .open
            .iter()
            .filter(|q| !excluded.contains(&q.id))
            .cloned()
            .collect()
    };

    let hub_stores = filter_hub_stores(hub, &scan.hub_stores).await?;
    let active_stalls = if scan.buckets.is_empty() && scan.held_trains.is_empty() {
        BTreeSet::new()
    } else {
        match stall::load(hub).await {
            Ok((ledger, _)) => ledger.active.into_keys().collect(),
            Err(HubError::Invalid(why)) => {
                tracing::error!("{why}");
                BTreeSet::new()
            }
            Err(e) => return Err(e),
        }
    };
    let buckets = filter_stalls(hub, &scan.buckets, &active_stalls).await?;
    let held_trains = filter_stalls(hub, &scan.held_trains, &active_stalls).await?;

    let mut landings = Vec::new();
    for (event_id, line) in &scan.landings {
        if !has_item(hub, event_id).await? {
            landings.push(line.clone());
        }
    }

    let mut override_counts: BTreeMap<(String, String), (u64, u64)> = BTreeMap::new();
    for (event_id, unit, way, refused) in &scan.overrides {
        if has_item(hub, event_id).await? {
            continue;
        }
        let entry = override_counts
            .entry((unit.clone(), way.clone()))
            .or_insert((0, 0));
        entry.0 += 1;
        if *refused {
            entry.1 += 1;
        }
    }
    let overrides = override_counts
        .into_iter()
        .map(|((unit, way), (count, refused))| OverrideCount {
            unit,
            way,
            count,
            refused,
        })
        .collect();
    let aside = read_asides(hub).await?;
    let mut summary = Summary {
        questions,
        hub_stores,
        buckets,
        held_trains,
        landings,
        overrides,
        aside,
        ..Summary::default()
    };
    let omitted = if summary.is_empty() {
        Vec::new()
    } else {
        summary.compact_with(tuning.title_chars as usize, tuning, max_bytes)
    };
    let meta = DigestItem {
        after: after_seq,
        hub_store_after: (hub_store_start < after_seq).then_some(hub_store_start),
        through: through_seq,
        summary,
        shown_hub_stores: 0,
        overflow_id: String::new(),
        overflow_parts: 0,
    };
    Ok(PreparedDigest { meta, omitted })
}

async fn has_item(hub: &dyn Hub, event_id: &str) -> hub::Result<bool> {
    Ok(hub.doc_get(&format!("{PREFIX}{event_id}")).await?.is_some())
}

async fn filter_stalls<T: Clone>(
    hub: &dyn Hub,
    entries: &[(String, String, T)],
    active_stalls: &BTreeSet<String>,
) -> hub::Result<Vec<T>> {
    let mut excluded: HashSet<&str> = active_stalls.iter().map(String::as_str).collect();
    for (event_id, key, _) in entries {
        if !excluded.contains(key.as_str()) && has_item(hub, event_id).await? {
            excluded.insert(key.as_str());
        }
    }
    let mut order: Vec<&str> = Vec::new();
    let mut latest: BTreeMap<&str, &T> = BTreeMap::new();
    for (_, key, value) in entries {
        if excluded.contains(key.as_str()) {
            continue;
        }
        if !latest.contains_key(key.as_str()) {
            order.push(key.as_str());
        }
        latest.insert(key.as_str(), value);
    }
    Ok(order.into_iter().map(|k| latest[k].clone()).collect())
}

#[derive(Default)]
struct Scan {
    seen: HashSet<String>,
    p2_order: Vec<String>,
    p2_map: BTreeMap<String, (String, String, String)>,
    /// The event's ID, the name of the record of its crossing, and what is shown.
    hub_stores: Vec<(String, String, HubStore)>,
    /// The event's ID, its stall key, and its display line.
    buckets: Vec<(String, String, String)>,
    /// The event's ID, its stall key, and what is shown.
    held_trains: Vec<(String, String, HeldTrain)>,
    landings: Vec<(String, String)>,
    overrides: Vec<(String, String, String, bool)>,
}

impl Scan {
    fn take_hub_store(&mut self, m: &Message) {
        if m.env.kind == stall::KIND
            && m.body["kind"] == stall::HUB_STORE
            && report::accepts_event(m)
            && self.seen.insert(m.env.id.clone())
        {
            let told = stall::told_name(&m.body);
            let store = HubStore::of(m);
            self.hub_stores.push((m.env.id.clone(), told, store));
        }
    }

    fn take(&mut self, m: &Message) {
        let kind = m.env.kind.as_str();
        if kind == stall::KIND {
            if !report::accepts_event(m) {
                return;
            }
            match m.body["kind"].as_str() {
                Some(stall::HUB_STORE) if self.seen.insert(m.env.id.clone()) => {
                    let told = stall::told_name(&m.body);
                    let store = HubStore::of(m);
                    self.hub_stores.push((m.env.id.clone(), told, store));
                }
                Some(stall::BUCKET) if self.seen.insert(m.env.id.clone()) => {
                    let key = stall::key(&m.body);
                    let line = stall::bucket_detail(&m.body);
                    self.buckets.push((m.env.id.clone(), key, line));
                }
                Some(stall::TRAIN_HELD) if self.seen.insert(m.env.id.clone()) => {
                    let key = stall::key(&m.body);
                    let held = HeldTrain::of(m);
                    self.held_trains.push((m.env.id.clone(), key, held));
                }
                _ => {}
            }
            return;
        }
        if m.env.v != 1 {
            return;
        }
        match kind {
            QUESTION => {
                if !schema::accepts("evt.roles.question.v1", &m.body)
                    || !self.seen.insert(m.env.id.clone())
                {
                    return;
                }
                match m.body["type"].as_str() {
                    Some("ask") if m.body["priority"] == "p2" => {
                        if let Some(asked) = Asked::of(m)
                            && !self.p2_map.contains_key(&asked.ask)
                        {
                            let title = m.body["title"].as_str().unwrap_or_default().to_owned();
                            self.p2_order.push(asked.ask.clone());
                            self.p2_map
                                .insert(asked.ask, (m.env.id.clone(), asked.seat, title));
                        }
                    }
                    Some("withdraw") => {
                        if let Some(by) = Asked::of(m)
                            && self
                                .p2_map
                                .get(&by.ask)
                                .is_some_and(|(_, seat, _)| seat == &by.seat)
                        {
                            self.p2_map.remove(&by.ask);
                        }
                    }
                    _ => {}
                }
            }
            ANSWER => {
                if m.env.sender != "owner"
                    || !schema::accepts("evt.owner.answer.v1", &m.body)
                    || !self.seen.insert(m.env.id.clone())
                {
                    return;
                }
                if let Some(id) = m.body["id"].as_str() {
                    self.p2_map.remove(id);
                }
            }
            LANDED => {
                if !schema::accepts("evt.lander.landed.v1", &m.body)
                    || has_zero_head(m)
                    || !self.seen.insert(m.env.id.clone())
                {
                    return;
                }
                self.landings.push((m.env.id.clone(), landing_line(m)));
            }
            kind if kind.starts_with("evt.") && kind.ends_with(".override") => {
                if !schema::accepts("override-record.v1", &m.body)
                    || !self.seen.insert(m.env.id.clone())
                {
                    return;
                }
                let unit = kind.split('.').nth(1).unwrap_or_default().to_owned();
                let way = m.body["way"].as_str().unwrap_or_default().to_owned();
                let refused = m.body["outcome"] == "refused";
                self.overrides.push((m.env.id.clone(), unit, way, refused));
            }
            _ => {}
        }
    }
}

/// `evt.lander.landed.v1`: an all-zero `env.about.head` is refused like merge commits.
pub(crate) fn has_zero_head(msg: &Message) -> bool {
    let head = msg.env.about.as_ref().and_then(|a| a.head.as_deref());
    head.is_some_and(|h| h.bytes().all(|b| b == b'0'))
}

fn landing_line(msg: &Message) -> String {
    let on = about(msg.env.about.as_ref());
    let raw = msg.body["units"].as_array();
    let units: Vec<&str> = raw
        .map(|arr| arr.iter().filter_map(|u| u["unit"].as_str()).collect())
        .unwrap_or_default();
    let mark = msg.body["mark"].as_str().unwrap_or("rules");
    let mut detail = Vec::new();
    if !units.is_empty() {
        detail.push(units.join(", "));
    }
    if mark != "rules" {
        detail.push(mark.to_owned());
    }
    if detail.is_empty() {
        on
    } else {
        format!("{on} ({})", detail.join("; "))
    }
}

/// Read every currently set-aside message from `doc.state.unit.*`, handling multi-part sets
/// and withdrawn documents per `doc.state.unit.v1`.
pub(crate) async fn read_asides(hub: &dyn Hub) -> hub::Result<Vec<Aside>> {
    let keys = hub.doc_keys(STATE_UNIT_PREFIX).await?;
    let mut out = Vec::new();
    for key in keys {
        let Some(rest) = key.strip_prefix(STATE_UNIT_PREFIX) else {
            continue;
        };
        // Part 1 is `doc.state.unit.<unit>`; later parts are `doc.state.unit.<unit>.<n>`.
        if rest.is_empty() || rest.contains('.') {
            continue;
        }
        out.extend(read_unit_asides(hub, &key).await?);
    }
    Ok(out)
}

async fn read_unit_asides(hub: &dyn Hub, root: &str) -> hub::Result<Vec<Aside>> {
    for _ in 0..MAX_UNIT_RETRIES {
        let Some(doc) = hub.doc_get(root).await? else {
            return Ok(Vec::new());
        };
        if doc.value["withdrawn"] == true {
            return Ok(Vec::new());
        }
        if !schema::accepts("doc.state.unit.v1", &doc.value) || doc.value.get("part").is_some() {
            return Err(HubError::Invalid(format!(
                "{root} is not doc.state.unit.v1"
            )));
        }
        let unit = doc.value["unit"].as_str().unwrap_or_default().to_owned();
        let mut items = Vec::new();
        push_asides(&unit, &doc.value, &mut items);
        let Some(parts) = doc.value["parts"].as_u64() else {
            return Ok(items);
        };
        let set_id = doc.value["set_id"].as_str();
        let folded = &doc.value["folded"];
        let mut complete = set_id.is_some();
        if complete {
            for n in 2..=parts {
                let key = format!("{root}.{n}");
                let Some(part) = hub.doc_get(&key).await? else {
                    complete = false;
                    break;
                };
                let fits = schema::accepts("doc.state.unit.v1", &part.value)
                    && part.value["withdrawn"] != true
                    && part.value["part"].as_u64() == Some(n)
                    && part.value["unit"] == doc.value["unit"]
                    && part.value["folded"] == *folded
                    && part.value["set_id"].as_str() == set_id;
                if !fits {
                    complete = false;
                    break;
                }
                push_asides(&unit, &part.value, &mut items);
            }
        }
        if complete {
            return Ok(items);
        }
    }
    Err(HubError::Invalid(format!(
        "parts of {root} do not fit together"
    )))
}

fn push_asides(unit: &str, doc: &Value, out: &mut Vec<Aside>) {
    let Some(aside) = doc.get("aside").and_then(Value::as_array) else {
        return;
    };
    for entry in aside {
        let env = &entry["message"]["env"];
        let (Some(id), Some(kind)) = (env["id"].as_str(), env["kind"].as_str()) else {
            continue;
        };
        out.push(Aside {
            unit: unit.to_owned(),
            id: id.to_owned(),
            kind: kind.to_owned(),
        });
    }
}

struct Limits {
    chars: usize,
    /// Of the name of a stream.
    names: usize,
    questions: usize,
    listed: usize,
}

impl Limits {
    fn shrink(&mut self) -> bool {
        if self.chars > LEAST_CHARS {
            self.chars = (self.chars / 2).max(LEAST_CHARS);
        } else if self.questions > 1 {
            self.questions -= (self.questions / 16).max(1);
        } else if self.listed > 1 {
            self.listed -= (self.listed / 16).max(1);
        } else if self.names > LEAST_CHARS {
            self.names = (self.names / 2).max(LEAST_CHARS);
        } else {
            return false;
        }
        true
    }
}

/// Format a non-empty digest summary into `(title, priority, link)` bounded to fit a channel
/// (`release::MOST_BYTES`), with all untrusted strings redacted and v3 console hash links.
pub fn render(summary: &Summary, settings: &Settings) -> (String, Priority, String) {
    let (text, priority, link, _) = render_counted(summary, settings);
    (text, priority, link)
}

fn render_counted(summary: &Summary, settings: &Settings) -> (String, Priority, String, usize) {
    let total_questions = summary.questions.len() + summary.extra_questions;
    let priority = if total_questions == 0 {
        Priority::Normal
    } else {
        Priority::High
    };
    let single_question = total_questions == 1
        && summary.questions.len() == 1
        && summary.hub_stores.is_empty()
        && summary.extra_hub_stores == 0
        && summary.buckets.is_empty()
        && summary.extra_buckets == 0
        && summary.held_trains.is_empty()
        && summary.extra_held_trains == 0
        && summary.landings.is_empty()
        && summary.extra_landings == 0
        && summary.overrides.is_empty()
        && summary.extra_override_groups == 0
        && summary.extra_override_count == 0
        && summary.aside.is_empty()
        && summary.extra_aside == 0;
    let console = settings.console_url.as_deref();
    let mut link = if single_question {
        let id = &summary.questions[0].id;
        console
            .map(|url| format!("{url}/#thread/{id}"))
            .unwrap_or_default()
    } else if total_questions > 0 {
        console
            .map(|url| format!("{url}/#questions"))
            .unwrap_or_default()
    } else {
        settings.link(None)
    };
    if link.len() > LINK_BYTES {
        link.clear();
    }
    let mut limits = Limits {
        chars: settings.tuning.title_chars as usize,
        names: if summary.hub_stores.is_empty() {
            LEAST_CHARS
        } else {
            NAME_CHARS
        },
        questions: (settings.tuning.digest_questions as usize)
            .min(summary.questions.len())
            .min(release::MOST_BYTES),
        listed: (settings.tuning.digest_listed as usize)
            .min(
                summary
                    .landings
                    .len()
                    .max(summary.hub_stores.len())
                    .max(summary.buckets.len())
                    .max(summary.held_trains.len())
                    .max(summary.overrides.len())
                    .max(summary.aside.len()),
            )
            .min(release::MOST_BYTES),
    };
    let (mut text, hub_store_ends) = loop {
        let (text, ends) = within(&limits, summary, single_question);
        if text.len() + link.len() <= release::MOST_BYTES || !limits.shrink() {
            break (text, ends);
        }
    };
    let max_text = release::MOST_BYTES.saturating_sub(link.len());
    let kept_bytes = if text.len() > max_text {
        let clipped = bound(text, max_text);
        let prefix = if max_text >= 3 {
            clipped.len().saturating_sub(3)
        } else {
            clipped.len()
        };
        text = clipped;
        prefix
    } else {
        text.len()
    };
    let shown_hub_stores = if single_question {
        0
    } else {
        hub_store_ends
            .into_iter()
            .zip(&summary.hub_stores)
            .take_while(|&(end, store)| end <= kept_bytes && !store.is_shortened(limits.names))
            .count()
    };
    (text, priority, link, shown_hub_stores)
}

fn question_label(q: &Question) -> &str {
    if q.title.is_empty() { &q.id } else { &q.title }
}

/// A section of the digest: its heading, `most` of `items`, and how many more of `total` there are.
fn list<T>(
    lines: &mut Vec<String>,
    heading: &str,
    items: &[T],
    most: usize,
    total: usize,
    show: impl Fn(&T) -> String,
) {
    if total == 0 {
        return;
    }
    lines.push(heading.into());
    let displayed = items.len().min(most);
    lines.extend(items[..displayed].iter().map(|x| format!("- {}", show(x))));
    let rest = total.saturating_sub(displayed);
    if rest > 0 {
        lines.push(format!("and {rest} more"));
    }
}

fn within(limits: &Limits, summary: &Summary, single_question: bool) -> (String, Vec<usize>) {
    if single_question {
        let title = format!("p2 question: {}", question_label(&summary.questions[0]));
        return (shown(&title, limits.chars), Vec::new());
    }
    let total_questions = summary.questions.len() + summary.extra_questions;
    let total_hub_stores = summary.hub_stores.len() + summary.extra_hub_stores;
    let total_buckets = summary.buckets.len() + summary.extra_buckets;
    let total_held_trains = summary.held_trains.len() + summary.extra_held_trains;
    let total_landings = summary.landings.len() + summary.extra_landings;
    let listed_overrides: u64 = summary.overrides.iter().map(|o| o.count).sum();
    let total_overrides = listed_overrides + summary.extra_override_count;
    let total_override_groups = summary.overrides.len() + summary.extra_override_groups;
    let total_aside = summary.aside.len() + summary.extra_aside;

    let mut parts = Vec::new();
    if total_questions > 0 {
        parts.push(if total_questions == 1 {
            "1 p2 question".into()
        } else {
            format!("{total_questions} p2 questions")
        });
    }
    if total_hub_stores > 0 {
        parts.push(if total_hub_stores == 1 {
            "1 hub store warning".into()
        } else {
            format!("{total_hub_stores} hub store warnings")
        });
    }
    if total_buckets > 0 {
        parts.push(if total_buckets == 1 {
            "1 large bucket".into()
        } else {
            format!("{total_buckets} large buckets")
        });
    }
    if total_held_trains > 0 {
        parts.push(if total_held_trains == 1 {
            "1 held train".into()
        } else {
            format!("{total_held_trains} held trains")
        });
    }
    if total_landings > 0 {
        parts.push(format!("{total_landings} landed"));
    }
    if total_overrides > 0 {
        parts.push(if total_overrides == 1 {
            "1 override".into()
        } else {
            format!("{total_overrides} overrides")
        });
    }
    if total_aside > 0 {
        parts.push(format!("{total_aside} set aside"));
    }
    let head = format!("Digest: {}", parts.join(", "));
    let mut lines = vec![shown(&head, limits.chars)];

    let (chars, listed) = (limits.chars, limits.listed);
    list(
        &mut lines,
        "Questions (p2):",
        &summary.questions,
        limits.questions,
        total_questions,
        |q| shown(question_label(q), chars),
    );
    let hub_start = lines.len();
    list(
        &mut lines,
        "Hub store:",
        &summary.hub_stores,
        listed,
        total_hub_stores,
        |h| h.show(chars, limits.names),
    );
    let displayed_hub = summary.hub_stores.len().min(listed);
    let hub_store_ends = if total_hub_stores == 0 {
        Vec::new()
    } else {
        let mut offset = lines[..=hub_start].iter().map(String::len).sum::<usize>() + hub_start;
        lines[hub_start + 1..hub_start + 1 + displayed_hub]
            .iter()
            .map(|line| {
                offset += 1 + line.len();
                offset
            })
            .collect()
    };
    list(
        &mut lines,
        "Large buckets:",
        &summary.buckets,
        listed,
        total_buckets,
        |b| shown(b, chars),
    );
    list(
        &mut lines,
        "Held trains:",
        &summary.held_trains,
        listed,
        total_held_trains,
        |t| t.show(chars),
    );
    list(
        &mut lines,
        "Landed:",
        &summary.landings,
        listed,
        total_landings,
        |landing| shown(landing, chars),
    );
    list(
        &mut lines,
        "Overrides:",
        &summary.overrides,
        listed,
        total_override_groups,
        |ov| {
            let mut line = format!("{} {}: {}", ov.unit, ov.way, ov.count);
            if ov.refused > 0 {
                line += &format!(" ({} refused)", ov.refused);
            }
            shown(&line, chars)
        },
    );
    list(
        &mut lines,
        "Set aside:",
        &summary.aside,
        listed,
        total_aside,
        |a| shown(&format!("{}: {} {}", a.unit, a.kind, a.id), chars),
    );
    (lines.join("\n"), hub_store_ends)
}

/// Health check for the scheduled digest cursor.
pub(crate) async fn check(hub: &dyn Hub) -> Check {
    match load(hub).await {
        Err(e) => Check::warn(
            "digest",
            e.to_string(),
            "check doc.notifier.digest on the hub",
        ),
        Ok((cursor, None)) => {
            let detail = format!("no digest sent yet (through {})", cursor.through);
            Check::ok("digest", detail)
        }
        Ok((cursor, Some(_))) => {
            let mut detail = format!("settled through {}", cursor.through);
            if let Some(pending) = cursor.pending {
                let (id, seq) = (&pending.item, pending.through);
                detail += &format!("; {id} pending through {seq}");
            }
            if let Some(deferred) = cursor.deferred {
                let (id, seq) = (&deferred.item, deferred.through);
                detail += &format!("; {id} deferred through {seq}");
            }
            if cursor.missed > cursor.through {
                detail += &format!("; skipped expired tick at {}", cursor.missed);
                return Check::warn("digest", detail, "check the digest schedule and hub reads");
            }
            Check::ok("digest", detail)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings() -> Settings {
        Settings {
            console_url: Some("https://console.example".into()),
            ..Settings::default()
        }
    }

    #[test]
    fn a_single_p2_question_links_to_its_thread_at_high_priority() {
        let summary = Summary {
            questions: vec![Question {
                id: "q-00000002".into(),
                seat: "seat-a".into(),
                title: "Pick a token=SECRET".into(),
            }],
            ..Summary::default()
        };
        let (title, priority, link) = render(&summary, &settings());
        assert_eq!(title, "p2 question: Pick a [redacted]");
        assert_eq!(priority, Priority::High);
        assert_eq!(link, "https://console.example/#thread/q-00000002");
    }

    #[test]
    fn a_full_digest_lists_all_sections_and_stays_within_channel_bounds() {
        let summary = Summary {
            questions: (1..=10)
                .map(|n| Question {
                    id: format!("q-{n:08x}"),
                    seat: "seat-a".into(),
                    title: format!("Question {n}"),
                })
                .collect(),
            landings: vec!["hgl-ai#365 (contracts)".into()],
            overrides: vec![OverrideCount {
                unit: "forge".into(),
                way: "skip".into(),
                count: 2,
                refused: 1,
            }],
            aside: vec![Aside {
                unit: "forge".into(),
                id: "merged-1".into(),
                kind: "evt.lander.landed".into(),
            }],
            ..Summary::default()
        };
        let (title, priority, link) = render(&summary, &settings());
        assert_eq!(priority, Priority::High);
        assert_eq!(link, "https://console.example/#questions");
        assert!(
            title.starts_with("Digest: 10 p2 questions, 1 landed, 2 overrides, 1 set aside\n"),
            "{title}"
        );
        assert!(title.contains("and 2 more\nLanded:\n- hgl-ai#365 (contracts)\n"));
        assert!(title.contains("Overrides:\n- forge skip: 2 (1 refused)\n"));
        assert!(title.contains("Set aside:\n- forge: evt.lander.landed merged-1"));
        assert!(title.len() + link.len() <= release::MOST_BYTES);
    }

    #[test]
    fn a_digest_without_questions_has_normal_priority_and_console_link() {
        let summary = Summary {
            landings: vec!["demo#12 (notifier)".into()],
            ..Summary::default()
        };
        let (title, priority, link) = render(&summary, &settings());
        assert_eq!(priority, Priority::Normal);
        assert_eq!(link, "https://console.example/");
        assert_eq!(title, "Digest: 1 landed\nLanded:\n- demo#12 (notifier)");
    }

    #[test]
    fn a_huge_digest_and_oversized_console_url_stay_within_channel_limit() {
        let long = "\u{1f600}".repeat(500);
        let summary = Summary {
            questions: (0..20)
                .map(|n| Question {
                    id: format!("q-{n:08x}"),
                    seat: "seat-a".into(),
                    title: long.clone(),
                })
                .collect(),
            landings: vec![long.clone(); 20],
            overrides: (0..20)
                .map(|n| OverrideCount {
                    unit: format!("unit-{n}"),
                    way: long.clone(),
                    count: 1,
                    refused: 0,
                })
                .collect(),
            aside: (0..20)
                .map(|n| Aside {
                    unit: format!("unit-{n}"),
                    id: long.clone(),
                    kind: "evt.lander.landed".into(),
                })
                .collect(),
            ..Summary::default()
        };
        let mut s = settings();
        s.tuning.title_chars = 1000;
        let (title, _, link) = render(&summary, &s);
        assert!(title.len() + link.len() <= release::MOST_BYTES);
        assert!(title.contains("and 19 more"));

        // An oversized `console_url` (> LINK_BYTES) is omitted rather than breaking the bound.
        s.console_url = Some(format!("https://console.example/{}", "a".repeat(5000)));
        let (title, _, link) = render(&summary, &s);
        assert!(link.is_empty(), "{link}");
        assert!(title.len() + link.len() <= release::MOST_BYTES);
    }

    #[test]
    fn compact_keeps_1500_four_byte_p2_questions_well_below_hub_doc_limit() {
        let long = "\u{1f600}".repeat(200);
        let mut summary = Summary {
            questions: (0..1500)
                .map(|n| Question {
                    id: format!("q-{n:08x}"),
                    seat: "seat-a".into(),
                    title: long.clone(),
                })
                .collect(),
            landings: (0..25).map(|n| format!("demo#{n}")).collect(),
            ..Summary::default()
        };
        // Uncompacted JSON exceeds the 1 MiB hub document limit.
        assert!(json_bytes(&summary) > 1_048_576);
        summary.compact(200, SUMMARY_BYTES);
        assert!(json_bytes(&summary) <= SUMMARY_BYTES);
        assert_eq!(summary.questions.len() + summary.extra_questions, 1500);
        assert_eq!(
            summary.landings.len(),
            Tuning::default().digest_listed as usize
        );
        assert_eq!(summary.extra_landings, 15);
        let (title, priority, link) = render(&summary, &settings());
        assert_eq!(priority, Priority::High);
        assert!(title.starts_with("Digest: 1500 p2 questions, 25 landed\n"));
        assert!(title.len() + link.len() <= release::MOST_BYTES);
    }

    #[test]
    fn oversized_lists_leave_room_for_displayable_questions() {
        let tuning = Tuning {
            digest_listed: 100,
            digest_questions: 2,
            ..Tuning::default()
        };
        let mut summary = Summary {
            questions: (0..4)
                .map(|id| Question {
                    id: id.to_string(),
                    seat: "seat-a".into(),
                    title: format!("Question {id}"),
                })
                .collect(),
            landings: vec!["x".repeat(100); 100],
            ..Summary::default()
        };
        let omitted = summary.compact_with(200, &tuning, 512);
        assert!(json_bytes(&summary) <= 512);
        assert_eq!(summary.questions.len() + omitted.len(), 4);
        assert_eq!(summary.questions[0].title, "Question 0");
        assert_eq!(summary.questions[1].title, "Question 1");
        assert_eq!(summary.landings.len() + summary.extra_landings, 100);
    }

    async fn compact_item(
        hub: &dyn Hub,
        tick_id: &str,
        through: u64,
        now: Time,
        part_bytes: usize,
    ) -> DigestItem {
        let prepared = assemble_item(
            hub,
            0,
            None,
            through,
            now,
            &Tuning::default(),
            &Queue::default(),
            180,
        )
        .await;
        let prepared = prepared.unwrap();
        let mut meta = prepared.meta;
        let (oid, parts) = write_overflow(hub, tick_id, &prepared.omitted, part_bytes)
            .await
            .unwrap();
        meta.overflow_id = oid;
        meta.overflow_parts = parts;
        meta
    }

    async fn publish_three_questions(bridge: &dyn Hub) -> u64 {
        use hgl_ai_kit::{About, Draft};
        use serde_json::json;

        let mut last_seq = 0;
        for (i, id) in [(1, "q-00000001"), (2, "q-00000002"), (3, "q-00000003")] {
            let body = json!({
                "type": "ask",
                "title": format!("Question {i}"),
                "priority": "p2",
                "question": "Which?",
            });
            let about = About {
                ask: Some(id.into()),
                ..About::default()
            };
            let draft = Draft::new(QUESTION, body)
                .id(format!("ask-{i}"))
                .about(about)
                .from_seat("seat-a", "implementor");
            last_seq = bridge.publish(draft).await.unwrap().place.seq;
        }
        last_seq
    }

    #[tokio::test]
    async fn prepare_send_rescans_when_extra_questions_were_omitted_by_compaction() {
        use hgl_ai_kit::{Clock as _, Draft, hub::memory::MemoryHub};
        use serde_json::json;

        let (bus, clock) = MemoryHub::scripted();
        bus.unit("bridge", "bridge", true);
        bus.grant("bridge", "evt.roles.>");
        let bridge = bus.connect("bridge.host-a");
        let owner = bus.connect("owner");
        let hub = bus.connect("notifier");

        let last_seq = publish_three_questions(&bridge).await;

        // Force ID truncation (`extra_questions > 0`) while retaining the first question.
        let now = clock.now();
        let meta = compact_item(&hub, "tick-1", last_seq, now, OVERFLOW_PART_BYTES).await;
        assert_eq!(meta.summary.questions.len(), 1, "{meta:?}");
        assert_eq!(meta.summary.extra_questions, 2, "{meta:?}");
        assert_eq!(meta.overflow_parts, 1);

        let s = settings();
        let (title, priority, link) = render(&meta.summary, &s);
        let mut item = Item::digest_at("tick-1", meta, title, priority, link, now);

        // Answer every omitted question while keeping the retained first question open.
        for (i, id) in [(2, "q-00000002"), (3, "q-00000003")] {
            let body = json!({
                "id": id,
                "type": "answer",
                "user": "github:owner",
                "choice": "accept",
            });
            let draft = Draft::new(ANSWER, body).id(format!("ans-{i}"));
            owner.publish(draft).await.unwrap();
        }

        let res = prepare_send(&hub, &mut item, now, &s).await.unwrap();
        let DigestSend::Updated(swap) = res else {
            panic!("expected Updated");
        };
        swap.finish(&hub, &item.id, true).await;
        let meta = item.digest.as_ref().unwrap();
        assert_eq!(meta.summary.extra_questions, 0);
        assert_eq!(meta.overflow_parts, 0);
        assert_eq!(meta.summary.questions.len(), 1);
        assert_eq!(item.title, "p2 question: Question 1");
        assert_eq!(item.link, "https://console.example/#thread/q-00000001");
        let res = prepare_send(&hub, &mut item, now, &s).await.unwrap();
        assert!(matches!(res, DigestSend::Send));
    }

    #[tokio::test]
    async fn prepare_send_preserves_retained_questions_when_compacted_evt_window_has_gap() {
        use hgl_ai_kit::{About, Clock as _, Draft, hub::memory::MemoryHub};
        use serde_json::json;

        let (bus, clock) = MemoryHub::scripted();
        bus.unit("bridge", "bridge", true);
        bus.grant("bridge", "evt.roles.>");
        let bridge = bus.connect("bridge.host-a");
        let owner = bus.connect("owner");
        let hub = bus.connect("notifier");

        let mut places = Vec::new();
        for (i, id) in [(1, "q-00000001"), (2, "q-00000002"), (3, "q-00000003")] {
            let body = json!({
                "type": "ask",
                "title": format!("Question {i}"),
                "priority": "p2",
                "question": "Which?",
            });
            let about = About {
                ask: Some(id.into()),
                ..About::default()
            };
            let draft = Draft::new(QUESTION, body)
                .id(format!("ask-{i}"))
                .about(about)
                .from_seat("seat-a", "implementor");
            places.push(bridge.publish(draft).await.unwrap().place);
        }
        let last_seq = places.last().unwrap().seq;
        let now = clock.now();
        let meta = compact_item(&hub, "tick-1", last_seq, now, OVERFLOW_PART_BYTES).await;
        assert_eq!(meta.summary.questions.len(), 1);
        assert_eq!(meta.summary.extra_questions, 2);

        let s = settings();
        let (title, priority, link) = render(&meta.summary, &s);
        let mut item = Item::digest_at("tick-1", meta, title, priority, link, now);

        // Expire every ask event in the window while the retained question is still open.
        for place in places {
            bus.remove(&place);
        }

        let res = prepare_send(&hub, &mut item, now, &s).await.unwrap();
        assert!(matches!(res, DigestSend::Send));
        assert_eq!(item.digest.as_ref().unwrap().summary.questions.len(), 1);
        assert_eq!(item.digest.as_ref().unwrap().summary.extra_questions, 2);

        // Answering the retained question promotes the remaining open overflow questions.
        let doc = json!({
            "id": "q-00000001",
            "kind": "question",
            "title": "Question 1",
            "priority": "p2",
            "state": "answered",
            "seat": "seat-a",
            "created_at": "20261218T000000Z",
            "updated_at": "20261218T000000Z",
            "seq": 1,
        });
        owner
            .doc_create("doc.owner.thread.q-00000001", doc)
            .await
            .unwrap();
        let res = prepare_send(&hub, &mut item, now, &s).await.unwrap();
        let DigestSend::Updated(swap) = res else {
            panic!("expected Updated");
        };
        swap.finish(&hub, &item.id, true).await;
        let meta = item.digest.as_ref().unwrap();
        let ids: Vec<&str> = meta
            .summary
            .questions
            .iter()
            .map(|q| q.id.as_str())
            .collect();
        assert_eq!(ids, vec!["q-00000002", "q-00000003"]);
        assert_eq!(meta.summary.extra_questions, 0);
        assert_eq!(meta.overflow_parts, 0);
    }

    #[tokio::test]
    async fn prepare_send_accounts_for_resolved_omitted_questions_across_partial_gap() {
        use hgl_ai_kit::{About, Clock as _, Draft, hub::memory::MemoryHub};
        use serde_json::json;

        let (bus, clock) = MemoryHub::scripted();
        bus.unit("bridge", "bridge", true);
        bus.grant("bridge", "evt.roles.>");
        let bridge = bus.connect("bridge.host-a");
        let owner = bus.connect("owner");
        let hub = bus.connect("notifier");

        let mut places = Vec::new();
        for (i, id) in [(1, "q-00000001"), (2, "q-00000002"), (3, "q-00000003")] {
            let body = json!({
                "type": "ask",
                "title": format!("Question {i}"),
                "priority": "p2",
                "question": "Which?",
            });
            let about = About {
                ask: Some(id.into()),
                ..About::default()
            };
            let draft = Draft::new(QUESTION, body)
                .id(format!("ask-{i}"))
                .about(about)
                .from_seat("seat-a", "implementor");
            places.push(bridge.publish(draft).await.unwrap().place);
        }
        let last_seq = places.last().unwrap().seq;
        let now = clock.now();
        let meta = compact_item(&hub, "tick-1", last_seq, now, OVERFLOW_PART_BYTES).await;
        assert_eq!(meta.summary.questions.len(), 1);
        assert_eq!(meta.summary.extra_questions, 2);

        let s = settings();
        let (title, priority, link) = render(&meta.summary, &s);
        let mut item = Item::digest_at("tick-1", meta, title, priority, link, now);
        let mut item_all = item.clone();

        // Expire only the first (retained) ask while answering the two readable omitted asks.
        bus.remove(&places[0]);
        for (i, id) in [(2, "q-00000002"), (3, "q-00000003")] {
            let body = json!({
                "id": id,
                "type": "answer",
                "user": "github:owner",
                "choice": "accept",
            });
            let draft = Draft::new(ANSWER, body).id(format!("ans-{i}"));
            owner.publish(draft).await.unwrap();
        }

        let res = prepare_send(&hub, &mut item, now, &s).await.unwrap();
        assert!(matches!(res, DigestSend::Updated(_)));
        let meta = item.digest.as_ref().unwrap();
        assert_eq!(meta.summary.extra_questions, 0);
        assert_eq!(meta.summary.questions.len(), 1);
        assert_eq!(item.title, "p2 question: Question 1");
        assert_eq!(item.link, "https://console.example/#thread/q-00000001");
        let res = prepare_send(&hub, &mut item, now, &s).await.unwrap();
        assert!(matches!(res, DigestSend::Send));

        // Answering the retained question too drops the digest instead of sending phantom extras.
        let doc = json!({
            "id": "q-00000001",
            "kind": "question",
            "title": "Question 1",
            "priority": "p2",
            "state": "answered",
            "seat": "seat-a",
            "created_at": "20261218T000000Z",
            "updated_at": "20261218T000000Z",
            "seq": 1,
        });
        owner
            .doc_create("doc.owner.thread.q-00000001", doc)
            .await
            .unwrap();
        let res = prepare_send(&hub, &mut item_all, now, &s).await.unwrap();
        assert!(matches!(res, DigestSend::Drop));

        // Expire omitted q-00000012; answering q-00000011 and q-00000013 promotes q-00000012
        // across repeated passes, and answering q-00000012 too drops it even with its ask gone.
        let (bus, clock) = MemoryHub::scripted();
        bus.unit("bridge", "bridge", true);
        bus.grant("bridge", "evt.roles.>");
        let bridge = bus.connect("bridge.host-a");
        let owner = bus.connect("owner");
        let hub = bus.connect("notifier");

        let mut places = Vec::new();
        for (i, id) in [(1, "q-00000011"), (2, "q-00000012"), (3, "q-00000013")] {
            let body = json!({
                "type": "ask",
                "title": format!("Question {i}"),
                "priority": "p2",
                "question": "Which?",
            });
            let about = About {
                ask: Some(id.into()),
                ..About::default()
            };
            let draft = Draft::new(QUESTION, body)
                .id(format!("ask-{i}"))
                .about(about)
                .from_seat("seat-a", "implementor");
            places.push(bridge.publish(draft).await.unwrap().place);
        }
        let last_seq = places.last().unwrap().seq;
        let now = clock.now();
        let meta = compact_item(&hub, "tick-2", last_seq, now, OVERFLOW_PART_BYTES).await;
        assert_eq!(meta.summary.questions.len(), 1);
        assert_eq!(meta.summary.extra_questions, 2);
        let (title, priority, link) = render(&meta.summary, &s);
        let mut item = Item::digest_at("tick-2", meta, title, priority, link, now);
        let mut item_all_three = item.clone();

        bus.remove(&places[1]);
        for (i, id) in [(1, "q-00000011"), (3, "q-00000013")] {
            let body = json!({
                "id": id,
                "type": "answer",
                "user": "github:owner",
                "choice": "accept",
            });
            let draft = Draft::new(ANSWER, body).id(format!("ans-{i}"));
            owner.publish(draft).await.unwrap();
        }
        let res = prepare_send(&hub, &mut item, now, &s).await.unwrap();
        assert!(matches!(res, DigestSend::Updated(_)));
        let meta = item.digest.as_ref().unwrap();
        assert_eq!(meta.summary.questions.len(), 1);
        assert_eq!(meta.summary.questions[0].id, "q-00000012");
        assert_eq!(meta.summary.extra_questions, 0);
        assert_eq!(item.title, "p2 question: Question 2");
        assert_eq!(item.link, "https://console.example/#thread/q-00000012");

        // Second pass and further ask expiries stay stable.
        let res = prepare_send(&hub, &mut item, now, &s).await.unwrap();
        assert!(matches!(res, DigestSend::Send));
        bus.remove(&places[0]);
        bus.remove(&places[2]);
        let res = prepare_send(&hub, &mut item, now, &s).await.unwrap();
        assert!(matches!(res, DigestSend::Send));

        // Answering expired omitted q-00000012 clears it on both the promoted and original items.
        let ans2 = json!({
            "id": "q-00000012",
            "type": "answer",
            "user": "github:owner",
            "choice": "accept",
        });
        owner
            .publish(Draft::new(ANSWER, ans2).id("ans-2"))
            .await
            .unwrap();
        let res = prepare_send(&hub, &mut item, now, &s).await.unwrap();
        assert!(matches!(res, DigestSend::Drop));
        let res = prepare_send(&hub, &mut item_all_three, now, &s)
            .await
            .unwrap();
        assert!(matches!(res, DigestSend::Drop));
    }

    #[tokio::test]
    async fn prepare_send_handles_large_compacted_window_with_partial_gap_without_saturation() {
        use hgl_ai_kit::{About, Clock as _, Draft, hub::memory::MemoryHub};
        use serde_json::json;

        let (bus, clock) = MemoryHub::scripted();
        bus.unit("bridge", "bridge", true);
        bus.grant("bridge", "evt.roles.>");
        let bridge = bus.connect("bridge.host-a");
        let owner = bus.connect("owner");
        let hub = bus.connect("notifier");

        let total = 300usize;
        let mut places = Vec::with_capacity(total);
        for i in 1..=total {
            let id = format!("q-{i:08x}");
            let body = json!({
                "type": "ask",
                "title": format!("Question {i}"),
                "priority": "p2",
                "question": "Which?",
            });
            let about = About {
                ask: Some(id),
                ..About::default()
            };
            let draft = Draft::new(QUESTION, body)
                .id(format!("ask-{i}"))
                .about(about)
                .from_seat("seat-a", "implementor");
            places.push(bridge.publish(draft).await.unwrap().place);
        }
        let last_seq = places.last().unwrap().seq;
        let now = clock.now();
        // Force multi-shard overflow with a 256-byte shard cap.
        let meta = compact_item(&hub, "tick-one", last_seq, now, 256).await;
        assert_eq!(meta.summary.questions.len(), 1);
        assert_eq!(meta.summary.extra_questions, total - 1);
        assert!(meta.overflow_parts > 10, "multi-shard overflow");

        let s = settings();
        let (title, priority, link) = render(&meta.summary, &s);
        let mut item = Item::digest_at("tick-one", meta, title, priority, link, now);

        // Expire the retained ask and one omitted ask; answer 290 so 10 stay open across shards.
        bus.remove(&places[0]);
        bus.remove(&places[1]);
        for i in 1..=total {
            if (2..=11).contains(&i) {
                continue;
            }
            let body = json!({
                "id": format!("q-{i:08x}"),
                "type": "answer",
                "user": "github:owner",
                "choice": "accept",
            });
            let draft = Draft::new(ANSWER, body).id(format!("ans-{i}"));
            owner.publish(draft).await.unwrap();
        }

        let res = prepare_send_bounded(&hub, &mut item, now, &s, 180, 256)
            .await
            .unwrap();
        let DigestSend::Updated(swap) = res else {
            panic!("expected Updated");
        };
        swap.finish(&hub, &item.id, true).await;
        let meta = item.digest.as_ref().unwrap();
        assert_eq!(meta.summary.questions.len(), 1);
        assert_eq!(meta.summary.questions[0].id, "q-00000002");
        assert_eq!(meta.summary.extra_questions, 9);
        assert!(meta.overflow_parts >= 2);
        let keys = hub.doc_keys(OVERFLOW_PREFIX).await.unwrap();
        assert_eq!(keys.len(), meta.overflow_parts);

        // Second pass with identical state is idempotent.
        let res = prepare_send_bounded(&hub, &mut item, now, &s, 180, 256)
            .await
            .unwrap();
        assert!(matches!(res, DigestSend::Send));

        // Answer all remaining 10 (including expired q-00000002) -> drops cleanly.
        for i in 2..=11 {
            let body = json!({
                "id": format!("q-{i:08x}"),
                "type": "answer",
                "user": "github:owner",
                "choice": "accept",
            });
            let draft = Draft::new(ANSWER, body).id(format!("ans-{i}"));
            owner.publish(draft).await.unwrap();
        }
        let res = prepare_send_bounded(&hub, &mut item, now, &s, 180, 256)
            .await
            .unwrap();
        assert!(matches!(res, DigestSend::Drop));
    }

    #[tokio::test]
    async fn prepare_send_distinguishes_pre_assembly_resolved_candidates_across_partial_gap() {
        use hgl_ai_kit::{About, Clock as _, Draft, hub::memory::MemoryHub};
        use serde_json::json;

        let s = settings();

        // 1. Round 9 interleaving 1: gate `get:doc.owner.thread.q-00000002` during assembly;
        // while paused, close q2 then q3 in thread docs so assembly sees q2 open and q3 closed.
        // Expiring q3's ask and answering q1 and q4 must drop (q2's thread closure still prunes).
        let (bus, clock) = MemoryHub::scripted();
        bus.unit("bridge", "bridge", true);
        bus.grant("bridge", "evt.roles.>");
        let bridge = bus.connect("bridge.host-a");
        let owner = bus.connect("owner");
        let hub = bus.connect("notifier");

        let mut places = Vec::new();
        for (i, id) in [
            (1, "q-00000001"),
            (2, "q-00000002"),
            (3, "q-00000003"),
            (4, "q-00000004"),
        ] {
            let body = json!({
                "type": "ask",
                "title": format!("Question {i}"),
                "priority": "p2",
                "question": "Which?",
            });
            let about = About {
                ask: Some(id.into()),
                ..About::default()
            };
            let draft = Draft::new(QUESTION, body)
                .id(format!("ask-{i}"))
                .about(about)
                .from_seat("seat-a", "implementor");
            places.push(bridge.publish(draft).await.unwrap().place);
        }
        let through = places.last().unwrap().seq;
        let now = clock.now();
        let gate = bus.gate("get:doc.owner.thread.q-00000002");
        let hub_bg = bus.connect("notifier");
        let task = tokio::spawn(async move {
            compact_item(&hub_bg, "tick-race", through, now, OVERFLOW_PART_BYTES).await
        });
        gate.reached().await;
        for (seq, id) in [(2, "q-00000002"), (3, "q-00000003")] {
            let doc = json!({
                "id": id,
                "kind": "question",
                "title": format!("Question {seq}"),
                "priority": "p2",
                "state": "answered",
                "seat": "seat-a",
                "created_at": "20261218T000000Z",
                "updated_at": "20261218T000000Z",
                "seq": seq,
            });
            owner
                .doc_create(&format!("doc.owner.thread.{id}"), doc)
                .await
                .unwrap();
        }
        gate.open();
        let meta = task.await.unwrap();
        assert_eq!(meta.summary.questions.len(), 1);
        assert_eq!(meta.summary.extra_questions, 2);
        let (title, priority, link) = render(&meta.summary, &s);
        let mut item = Item::digest_at("tick-race", meta, title, priority, link, now);

        bus.remove(&places[2]);
        for (i, id) in [(1, "q-00000001"), (4, "q-00000004")] {
            let body = json!({
                "id": id,
                "type": "answer",
                "user": "github:owner",
                "choice": "accept",
            });
            owner
                .publish(Draft::new(ANSWER, body).id(format!("ans-{i}")))
                .await
                .unwrap();
        }
        let res = prepare_send(&hub, &mut item, now, &s).await.unwrap();
        assert!(matches!(res, DigestSend::Drop));

        // 2. Round 9 interleaving 2: q3 already closed in doc.owner.thread before assembly,
        // then updated again after assembly keeping state answered; with q2 expired and open
        // and q1, q4 answered, q2 must stay open instead of being dropped.
        let (bus, clock) = MemoryHub::scripted();
        bus.unit("bridge", "bridge", true);
        bus.grant("bridge", "evt.roles.>");
        let bridge = bus.connect("bridge.host-a");
        let owner = bus.connect("owner");
        let hub = bus.connect("notifier");

        let mut places = Vec::new();
        for (i, id) in [
            (1, "q-00000021"),
            (2, "q-00000022"),
            (3, "q-00000023"),
            (4, "q-00000024"),
        ] {
            let body = json!({
                "type": "ask",
                "title": format!("Question {i}"),
                "priority": "p2",
                "question": "Which?",
            });
            let about = About {
                ask: Some(id.into()),
                ..About::default()
            };
            let draft = Draft::new(QUESTION, body)
                .id(format!("ask-{i}"))
                .about(about)
                .from_seat("seat-a", "implementor");
            places.push(bridge.publish(draft).await.unwrap().place);
        }
        let through = places.last().unwrap().seq;
        let doc3 = json!({
            "id": "q-00000023",
            "kind": "question",
            "title": "Question 3",
            "priority": "p2",
            "state": "answered",
            "seat": "seat-a",
            "created_at": "20261218T000000Z",
            "updated_at": "20261218T000000Z",
            "seq": 3,
        });
        let rev3 = owner
            .doc_create("doc.owner.thread.q-00000023", doc3.clone())
            .await
            .unwrap();

        let now = clock.now();
        let meta = compact_item(&hub, "tick-mid-b", through, now, OVERFLOW_PART_BYTES).await;
        assert_eq!(meta.summary.questions.len(), 1);
        assert_eq!(meta.summary.extra_questions, 2);
        let (title, priority, link) = render(&meta.summary, &s);
        let mut item = Item::digest_at("tick-mid-b", meta, title, priority, link, now);

        // Update q3's already-answered thread doc after assembly, bumping its revision.
        owner
            .doc_update("doc.owner.thread.q-00000023", doc3, rev3)
            .await
            .unwrap();
        bus.remove(&places[1]);
        for (i, id) in [(1, "q-00000021"), (4, "q-00000024")] {
            let body = json!({
                "id": id,
                "type": "answer",
                "user": "github:owner",
                "choice": "accept",
            });
            owner
                .publish(Draft::new(ANSWER, body).id(format!("ans-{i}")))
                .await
                .unwrap();
        }
        let res = prepare_send(&hub, &mut item, now, &s).await.unwrap();
        let DigestSend::Updated(swap) = res else {
            panic!("expected Updated");
        };
        swap.finish(&hub, &item.id, true).await;
        let meta = item.digest.as_ref().unwrap();
        assert_eq!(meta.summary.questions.len(), 1);
        assert_eq!(meta.summary.questions[0].id, "q-00000022");
        assert_eq!(meta.summary.extra_questions, 0);
        assert_eq!(item.title, "p2 question: Question 2");
        assert_eq!(item.link, "https://console.example/#thread/q-00000022");

        let res = prepare_send(&hub, &mut item, now, &s).await.unwrap();
        assert!(matches!(res, DigestSend::Send));
    }

    use crate::test_hub;

    struct LostReplyHooks {
        reads: std::sync::Mutex<Vec<u64>>,
        interrupt_reads: bool,
        history: std::sync::Mutex<Vec<String>>,
        drop_create: std::sync::Mutex<Option<String>>,
        drop_update: std::sync::Mutex<Option<String>>,
    }

    impl LostReplyHooks {
        fn interrupt(&self, seq: u64) -> bool {
            let mut reads = self.reads.lock().unwrap();
            reads.push(seq);
            self.interrupt_reads && reads.len() == 2
        }
    }

    impl test_hub::Hooks for LostReplyHooks {
        fn before_event_batch(&self, after: &Place) -> hub::Result<()> {
            if self.interrupt(after.seq) {
                return Err(HubError::Invalid("interrupted read".into()));
            }
            Ok(())
        }

        fn before_doc_get(&self, name: &str) -> hub::Result<()> {
            if name.starts_with("doc.builder.build.") || name.starts_with("doc.tester.run.") {
                self.history.lock().unwrap().push(name.into());
            }
            Ok(())
        }

        fn after_doc_create(&self, name: &str) -> hub::Result<()> {
            let mut drop_it = self.drop_create.lock().unwrap();
            if drop_it.as_deref() == Some(name) {
                *drop_it = None;
                return Err(HubError::Unreachable {
                    url: "test".into(),
                    reason: "lost create reply".into(),
                });
            }
            Ok(())
        }

        fn after_doc_update(&self, name: &str) -> hub::Result<()> {
            let mut drop_it = self.drop_update.lock().unwrap();
            if drop_it.as_deref() == Some(name) {
                *drop_it = None;
                return Err(HubError::Unreachable {
                    url: "test".into(),
                    reason: "lost update reply".into(),
                });
            }
            Ok(())
        }

        fn on_doc_hold_keys(&self, prefix: &str) {
            self.history.lock().unwrap().push(prefix.into());
        }

        fn on_doc_keys(&self, prefix: &str) {
            if matches!(prefix, "doc.builder.build." | "doc.tester.run.") {
                self.history.lock().unwrap().push(prefix.into());
            }
        }
    }

    type LostReplyHub = test_hub::FaultHub<LostReplyHooks>;

    impl LostReplyHub {
        fn new(
            inner: std::sync::Arc<dyn Hub>,
            drop_create: Option<&str>,
            drop_update: Option<&str>,
        ) -> Self {
            test_hub::FaultHub::wrap(
                inner,
                LostReplyHooks {
                    reads: Default::default(),
                    interrupt_reads: false,
                    history: Default::default(),
                    drop_create: std::sync::Mutex::new(drop_create.map(str::to_owned)),
                    drop_update: std::sync::Mutex::new(drop_update.map(str::to_owned)),
                },
            )
        }
    }

    #[tokio::test]
    async fn history_reads_while_waiting_for_a_release() {
        use crate::build_speed::{History, Windows};
        use hgl_ai_kit::hub::memory::MemoryHub;
        use serde_json::json;

        let (bus, _) = MemoryHub::scripted();
        let hub = LostReplyHub::new(std::sync::Arc::new(bus.connect("notifier")), None, None);
        let end = parse_stamp("20261218T100000Z").unwrap();
        let repos = ["demo".to_owned()];
        for (id, status) in [
            ("20261218-090000-000001", "pass"),
            ("20261218-090000-000002", "fail"),
        ] {
            bus.connect("builder")
                .doc_create(
                    &format!("doc.builder.build.{id}"),
                    json!({"id":id,"repo":"demo","platform":"linux","host":"a","status":status,
                "purpose":"gate","ended_at":"20261218T093000Z","wall_ms":100}),
                )
                .await
                .unwrap();
        }
        let assert_awaiting = async |history: &mut History| {
            let target = Tuning::default().target_ms;
            assert!(
                history
                    .read(&hub, Windows::hour(end), end, &repos, target)
                    .await
                    .unwrap()
                    .awaiting()
            );
        };
        let mut history = History::default();
        for _ in 0..2 {
            assert_awaiting(&mut history).await;
        }
        assert_eq!(hub.history.lock().unwrap().len(), 4);
        let id = "20261218-094000-000003";
        let name = format!("doc.tester.run.{id}");
        let tester = bus.connect("tester");
        let mut run = json!({"id":id,"repo":"demo","platform":"linux","host":"a","status":"running",
            "purpose":"gate","kind":"release","build":"20261218-090000-000001"});
        let rev = tester.doc_create(&name, run.clone()).await.unwrap();
        assert_awaiting(&mut history).await;
        run["status"] = json!("pass");
        run["ended_at"] = json!("20261218T095000Z");
        run["wall_ms"] = json!(100);
        tester.doc_update(&name, run, rev).await.unwrap();
        let report = history
            .read(&hub, Windows::hour(end), end, &repos, 800_000)
            .await
            .unwrap();
        assert!(!report.awaiting());
        assert!(report.markdown().contains("| demo | linux | 2 |"));
        assert!(report.markdown().contains("Target <800000 ms."));
        assert_eq!(hub.history.lock().unwrap()[4..], [name.clone(), name]);
    }

    #[tokio::test]
    async fn interrupted_pruning_resumes_after_the_first_withdrawal() {
        use hgl_ai_kit::{About, Clock as _, Draft, hub::memory::MemoryHub};
        use serde_json::json;

        let (bus, clock) = MemoryHub::scripted();
        bus.unit("bridge", "bridge", true);
        bus.grant("bridge", "evt.roles.>");
        let bridge = bus.connect("bridge.host-a");
        let tick = publish_three_questions(&bridge).await;
        let mut probe = LostReplyHub::new(std::sync::Arc::new(bus.connect("notifier")), None, None);
        let queue = Queue::default();
        let mut s = settings();
        s.tuning.event_batch = 1;
        let now = clock.now();
        // Finish the prefix before injecting a failure in the suffix.
        assemble_item(&probe, 0, None, tick, now, &s.tuning, &queue, SUMMARY_BYTES)
            .await
            .unwrap();
        probe.reads.lock().unwrap().clear();
        probe.interrupt_reads = true;
        for id in ["q-00000001", "q-00000002"] {
            let draft = Draft::new(QUESTION, json!({"type":"withdraw","reason":"obsolete"}))
                .id(format!("withdraw-{id}"))
                .about(About {
                    ask: Some(id.into()),
                    ..About::default()
                })
                .from_seat("seat-a", "implementor");
            bridge.publish(draft).await.unwrap();
        }
        let attempt =
            || assemble_item(&probe, 0, None, tick, now, &s.tuning, &queue, SUMMARY_BYTES);
        assert!(attempt().await.is_err());
        assert_eq!(load(&probe).await.unwrap().0.through, 0);
        let questions = attempt().await.unwrap().meta.summary.questions;
        assert_eq!(probe.reads.lock().unwrap()[..], [tick, tick + 1, tick + 1]);
        assert_eq!(questions.len(), 1);
        assert_eq!(questions[0].id, "q-00000003");
        assert_eq!(load(&probe).await.unwrap().0.through, 0);
    }

    #[tokio::test]
    async fn interrupted_reads_resume_without_settling() {
        use hgl_ai_kit::{Clock as _, Draft, hub::memory::MemoryHub};
        use serde_json::json;
        use std::sync::Arc;
        let (bus, clock) = MemoryHub::scripted();
        bus.unit("bridge", "bridge", true);
        bus.grant("bridge", "evt.roles.>");
        let bridge = bus.connect("bridge.host-a");

        let hub: Arc<dyn Hub> = Arc::new(bus.connect("notifier"));

        let last_seq = publish_three_questions(&bridge).await;
        let now = clock.now();

        let mut probe = LostReplyHub::new(hub, None, None);
        probe.interrupt_reads = true;
        let queue = Queue::default();
        let mut s = settings();
        s.tuning.event_batch = 1;
        let attempt = || {
            assemble_item(
                &probe,
                0,
                None,
                last_seq,
                now,
                &s.tuning,
                &queue,
                SUMMARY_BYTES,
            )
        };
        assert!(attempt().await.is_err());
        assert_eq!(load(&probe).await.unwrap().0.through, 0);
        assert_eq!(attempt().await.unwrap().meta.summary.questions.len(), 3);
        assert_eq!(probe.reads.lock().unwrap()[..3], [0, 1, 1]);
        probe.reads.lock().unwrap().clear();

        let asked = Asked {
            ask: "q-00000001".into(),
            seat: "seat-a".into(),
        };
        let mut at = 1;
        let check = crate::item::question_resolved;
        assert!(
            check(&probe, &asked, &mut at, s.tuning.batch())
                .await
                .is_err()
        );
        assert!(
            !check(&probe, &asked, &mut at, s.tuning.batch())
                .await
                .unwrap()
        );
        assert_eq!(probe.reads.lock().unwrap()[..], [1, 2, 2]);
        assert_eq!(at, last_seq);
        assert!(
            !check(&probe, &asked, &mut at, s.tuning.batch())
                .await
                .unwrap()
        );
        assert_eq!(probe.reads.lock().unwrap().len(), 3);
        let body = json!({"id":asked.ask,"type":"answer","user":"github:owner","choice":"accept"});
        let answer = bus
            .connect("owner")
            .publish(Draft::new(ANSWER, body).id("ans-1"))
            .await
            .unwrap();
        assert!(
            check(&probe, &asked, &mut at, s.tuning.batch())
                .await
                .unwrap()
        );
        assert_eq!(at, last_seq);
        let later = assemble_item(
            &probe,
            0,
            None,
            answer.place.seq,
            now,
            &s.tuning,
            &queue,
            SUMMARY_BYTES,
        )
        .await
        .unwrap();
        assert_eq!(later.meta.summary.questions.len(), 2);
        assert_eq!(probe.reads.lock().unwrap()[3..], [last_seq, last_seq]);
        assert_eq!(load(&probe).await.unwrap().0.through, 0);
    }

    #[tokio::test]
    async fn overflow_shards_survive_lost_write_replies_and_missing_part_blocks_dispatch() {
        use std::sync::Arc;

        use hgl_ai_kit::{About, Clock as _, Draft, hub::memory::MemoryHub};
        use serde_json::json;

        let s = settings();

        // 1. Committed `doc_create` with lost reply: shard stays intact across replay/restart.
        let (bus, clock) = MemoryHub::scripted();
        bus.unit("bridge", "bridge", true);
        bus.grant("bridge", "evt.roles.>");
        let bridge = bus.connect("bridge.host-a");
        let owner = bus.connect("owner");
        let hub: Arc<dyn Hub> = Arc::new(bus.connect("notifier"));

        let last_seq = publish_three_questions(&bridge).await;
        let now = clock.now();
        let prepared = assemble_item(
            hub.as_ref(),
            0,
            None,
            last_seq,
            now,
            &Tuning::default(),
            &Queue::default(),
            180,
        )
        .await
        .unwrap();
        assert_eq!(prepared.meta.summary.questions.len(), 1);
        assert_eq!(prepared.meta.summary.extra_questions, 2);

        let lost = LostReplyHub::new(hub.clone(), Some("doc.notifier.item.tick-lost-1"), None);
        let queue = Queue::default();
        let err = create_item(&lost, "tick-lost-1", prepared, &s, &queue, None)
            .await
            .unwrap_err();
        assert!(matches!(err, HubError::Unreachable { .. }));

        // Simulate restart: item committed on hub, recover_unsent claims it, prune_overflow
        // retains its shard, and answering all three drops cleanly with no phantom count.
        let doc = hub
            .doc_get("doc.notifier.item.tick-lost-1")
            .await
            .unwrap()
            .unwrap();
        let mut item: Item = serde_json::from_value(doc.value).unwrap();
        assert_eq!(item.digest.as_ref().unwrap().overflow_parts, 1);
        assert!(recover_unsent(hub.as_ref(), &item).await.unwrap());
        let mut keep = BTreeSet::new();
        keep.insert(overflow_prefix(&item).unwrap());
        prune_overflow(hub.as_ref(), &keep).await.unwrap();

        for (i, id) in [(1, "q-00000001"), (2, "q-00000002"), (3, "q-00000003")] {
            let body = json!({
                "id": id,
                "type": "answer",
                "user": "github:owner",
                "choice": "accept",
            });
            owner
                .publish(Draft::new(ANSWER, body).id(format!("ans-{i}")))
                .await
                .unwrap();
        }
        let res = prepare_send(hub.as_ref(), &mut item, now, &s)
            .await
            .unwrap();
        assert!(matches!(res, DigestSend::Drop));

        // 2. Committed replacement `doc_update` with lost reply: new shard stays intact across
        // restart reconciliation and clears when the remaining questions are answered.
        let (bus, clock) = MemoryHub::scripted();
        bus.unit("bridge", "bridge", true);
        bus.grant("bridge", "evt.roles.>");
        let bridge = bus.connect("bridge.host-a");
        let owner = bus.connect("owner");
        let hub: Arc<dyn Hub> = Arc::new(bus.connect("notifier"));

        let mut last_seq = 0;
        for (i, id) in [
            (1, "q-00000011"),
            (2, "q-00000012"),
            (3, "q-00000013"),
            (4, "q-00000014"),
        ] {
            let body = json!({
                "type": "ask",
                "title": format!("Question {i}"),
                "priority": "p2",
                "question": "Which?",
            });
            let about = About {
                ask: Some(id.into()),
                ..About::default()
            };
            let draft = Draft::new(QUESTION, body)
                .id(format!("ask-{i}"))
                .about(about)
                .from_seat("seat-a", "implementor");
            last_seq = bridge.publish(draft).await.unwrap().place.seq;
        }
        let now = clock.now();
        let prepared = assemble_item(
            hub.as_ref(),
            0,
            None,
            last_seq,
            now,
            &Tuning::default(),
            &Queue::default(),
            180,
        )
        .await
        .unwrap();
        assert_eq!(prepared.meta.summary.questions.len(), 1);
        assert_eq!(prepared.meta.summary.extra_questions, 3);
        let queue = Queue::default();
        assert!(
            create_item(hub.as_ref(), "tick-lost-2", prepared, &s, &queue, None)
                .await
                .unwrap()
        );
        let doc = hub
            .doc_get("doc.notifier.item.tick-lost-2")
            .await
            .unwrap()
            .unwrap();
        let before_item: Item = serde_json::from_value(doc.value).unwrap();
        let old_oid = before_item.digest.as_ref().unwrap().overflow_id.clone();

        let ans1 = json!({
            "id": "q-00000011",
            "type": "answer",
            "user": "github:owner",
            "choice": "accept",
        });
        owner
            .publish(Draft::new(ANSWER, ans1).id("ans-1"))
            .await
            .unwrap();
        let lost = LostReplyHub::new(hub.clone(), None, Some("doc.notifier.item.tick-lost-2"));
        let waker = Waker {
            hub: hub.clone(),
            live: Arc::new(crate::settings::Live::fixed(s.clone())),
            stir: Arc::default(),
            hold_lock: tokio::sync::Mutex::new(()),
            pending: std::sync::Mutex::default(),
        };
        let err = prune_pending_bounded(&lost, now, &s, &queue, &waker, 180, OVERFLOW_PART_BYTES)
            .await
            .unwrap_err();
        assert!(matches!(err, HubError::Unreachable { .. }));

        // Restart reconciliation drops the superseded shard and preserves the committed one.
        let doc = hub
            .doc_get("doc.notifier.item.tick-lost-2")
            .await
            .unwrap()
            .unwrap();
        let mut item: Item = serde_json::from_value(doc.value).unwrap();
        let new_oid = item.digest.as_ref().unwrap().overflow_id.clone();
        assert_ne!(new_oid, old_oid);
        assert_eq!(item.digest.as_ref().unwrap().overflow_parts, 1);
        let mut keep = BTreeSet::new();
        keep.insert(overflow_prefix(&item).unwrap());
        prune_overflow(hub.as_ref(), &keep).await.unwrap();
        assert_eq!(hub.doc_keys(OVERFLOW_PREFIX).await.unwrap().len(), 1);

        for (i, id) in [(2, "q-00000012"), (3, "q-00000013"), (4, "q-00000014")] {
            let body = json!({
                "id": id,
                "type": "answer",
                "user": "github:owner",
                "choice": "accept",
            });
            owner
                .publish(Draft::new(ANSWER, body).id(format!("ans-{i}")))
                .await
                .unwrap();
        }
        let res = prepare_send_bounded(hub.as_ref(), &mut item, now, &s, 180, OVERFLOW_PART_BYTES)
            .await
            .unwrap();
        assert!(matches!(res, DigestSend::Drop));

        // 3. A missing referenced overflow shard refuses dispatch rather than sending unverified.
        let mut missing_item = before_item;
        delete_item_overflow(hub.as_ref(), "tick-lost-2").await;
        let err = prepare_send(hub.as_ref(), &mut missing_item, now, &s).await;
        assert!(matches!(err, Err(HubError::Invalid(_))));
    }

    #[test]
    fn clipped_hub_store_is_not_counted_as_shown_and_carries_forward() {
        let mut s = settings();
        // Long allowed console URL leaves ~3039 bytes for text after link.
        s.console_url = Some(format!("https://console.example/{}", "p".repeat(920)));
        let wide = "🦀".repeat(100);
        let summary = Summary {
            questions: vec![Question {
                id: "q-00000001".into(),
                seat: "seat-a".into(),
                title: wide.clone(),
            }],
            hub_stores: vec![HubStore {
                key: "hub_store:file:high".into(),
                since: "20270102T000000Z".into(),
                seq: 5,
                line: "hub file store high: 70% of 68.7 GB used, grows 2.1 GB an hour, 9h left"
                    .into(),
                streams: vec![(wide.clone(), "21.5 GB".into()); 8],
            }],
            ..Summary::default()
        };
        let (text, _, link, shown) = render_counted(&summary, &s);
        assert!(text.len() + link.len() <= release::MOST_BYTES);
        assert!(
            text.ends_with('…'),
            "expected final byte bound to clip text"
        );
        assert_eq!(
            shown, 0,
            "clipped hub_store entry must not be counted shown"
        );
        let meta = DigestItem {
            after: 2,
            hub_store_after: None,
            through: 10,
            summary,
            shown_hub_stores: shown,
            overflow_id: String::new(),
            overflow_parts: 0,
        };
        assert_eq!(meta.next_hub_store_after(true), Some(2));
    }

    #[test]
    fn shortened_hub_store_row_is_not_counted_as_shown() {
        let mut s = settings();
        s.console_url = Some(format!("https://console.example/{}", "p".repeat(920)));
        let wide = "🦀".repeat(100);
        let long_name = format!("{}end", "s".repeat(252));
        let summary = Summary {
            questions: vec![Question {
                id: "q-00000001".into(),
                seat: "seat-a".into(),
                title: wide.clone(),
            }],
            buckets: vec![wide.clone()],
            held_trains: vec![HeldTrain {
                line: wide.clone(),
                command: format!("hgl-ai {}", "x".repeat(100)),
            }],
            landings: vec![wide.clone()],
            overrides: vec![OverrideCount {
                unit: wide.clone(),
                way: wide.clone(),
                count: 1,
                refused: 0,
            }],
            aside: vec![Aside {
                unit: wide.clone(),
                id: wide.clone(),
                kind: wide.clone(),
            }],
            hub_stores: vec![HubStore {
                key: "hub_store:file:high".into(),
                since: "20270102T000000Z".into(),
                seq: 5,
                line: "hub file store high: 70% of 68.7 GB used, grows 2.1 GB an hour, 9h left"
                    .into(),
                streams: vec![(long_name.clone(), "21.5 GB".into()); 3],
            }],
            ..Summary::default()
        };
        let (text, _, link, shown) = render_counted(&summary, &s);
        assert!(text.len() + link.len() <= release::MOST_BYTES);
        assert!(
            !text.contains(&long_name),
            "expected stream name to be shortened alongside huge other sections"
        );
        assert_eq!(
            shown, 0,
            "shortened hub_store row must not be counted delivered"
        );
    }
}
