//! The scheduled digest (hgl-ai#2400, hgl-ai#5319): on an `evt.scheduler.tick` of the
//! `digest` schedule, reads the events since the last settled digest by place (`event_next`)
//! — open `p2` questions (v2's `p2_batch` / `p2_prune`), `evt.lander.landed`, `evt.<unit>.override`
//! records that were not already delivered as urgent items — together with what
//! `doc.state.unit.*` holds set aside, writes one `doc.notifier.item.<tick id>`, and advances
//! [`RECORD`] only once a channel has taken that item.

use std::collections::{BTreeMap, HashSet};

use hgl_ai_kit::{
    Check, EventStep, Hub, HubError, Message, Place, Revision, Time,
    clock::parse_stamp,
    hub::{self, EVENTS},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, to_value};

use crate::{
    item::{
        ANSWER, Asked, Item, ItemState, PREFIX, QUESTION, about, resolves_question, shown,
        thread_closed, thread_closed_rev,
    },
    notify::Priority,
    redact::bound,
    release, schema,
    sender::Queue,
    service::RULES,
    settings::Settings,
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

/// How many times a multi-part `doc.state.unit.<unit>` read retries if `state` is mid-write.
const MAX_UNIT_RETRIES: usize = 3;
/// Open `p2` questions shown before counting the rest (v2's `crates/owner/src/digest.rs`).
pub const QUESTIONS: usize = 8;
/// Landings, override groups and set-aside items shown before counting the rest.
const LISTED: usize = 10;
/// Characters to which parts are cut before items are left out.
const LEAST_CHARS: usize = 100;
/// Bytes of a digest link; longer addresses are omitted rather than broken (as in `release`).
const LINK_BYTES: usize = 1000;
/// Cap on the serialized `Summary` kept inside a digest `doc.notifier.item.<tick id>`,
/// leaving ample headroom below the hub's 1 MiB document limit (`kit/src/hub/nats.rs`).
const SUMMARY_BYTES: usize = 512 * 1024;

const SCAN_FILTERS: [&str; 4] = [QUESTION, ANSWER, LANDED, OVERRIDES];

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
    pub through: u64,
    pub summary: Summary,
    /// `seq - 1` of the first omitted open question when `summary.compact` truncated overflow
    /// questions (so every omitted open question has `seq > omitted_after`).
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub omitted_after: u64,
    /// `seq` of the last omitted open question (so every omitted open question lies in
    /// `(omitted_after, omitted_through]`).
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub omitted_through: u64,
    /// Exact count of omitted open questions in `(omitted_after, omitted_through]` at assembly
    /// time (excluding any question already resolved before assembly). Constant O(1) size.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub omitted_open: usize,
    /// `EVT` tail seq scanned when pruning at assembly time: any answer or withdraw at
    /// `seq <= assembled_tail` was already reflected in `omitted_open`.
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub assembled_tail: u64,
    /// Highest `doc.owner.thread.*` revision seen already closed in `(omitted_after,
    /// omitted_through]` at assembly time (for doc-only closures without an `EVT` event).
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub assembled_thread_rev: u64,
    /// Count of previously-absorbed omitted questions (`seq > omitted_after`) later pruned from
    /// `summary.questions` after their asks had already expired from `EVT`.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub omitted_expired_pruned: usize,
}

/// One open `p2` question in the digest (v2's `crates/owner/src/digest.rs::Question`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Question {
    pub id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub seat: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub title: String,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub seq: u64,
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

/// Everything assembled for one scheduled digest, bounded to fit safely in a hub document.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Summary {
    #[serde(default)]
    pub questions: Vec<Question>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub extra_questions: usize,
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
        if self.landings.len() > LISTED {
            self.extra_landings += self.landings.len() - LISTED;
            self.landings.truncate(LISTED);
        }
        for line in &mut self.landings {
            *line = shown(line, title_chars);
        }

        if self.overrides.len() > LISTED {
            for ov in self.overrides.drain(LISTED..) {
                self.extra_override_groups += 1;
                self.extra_override_count += ov.count;
            }
        }
        for ov in &mut self.overrides {
            ov.unit = shown(&ov.unit, title_chars);
            ov.way = shown(&ov.way, title_chars);
        }

        if self.aside.len() > LISTED {
            self.extra_aside += self.aside.len() - LISTED;
            self.aside.truncate(LISTED);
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
            return;
        }
        for q in &mut self.questions {
            q.title = shown(&q.title, LEAST_CHARS);
        }
        if json_bytes(self) <= max_bytes {
            return;
        }
        // Keep `id` and `seat` on every question beyond `QUESTIONS` so pruning stays exact.
        for q in self.questions.iter_mut().skip(QUESTIONS) {
            q.title.clear();
        }
        while json_bytes(self) > max_bytes && !self.questions.is_empty() {
            let drop_n = (self.questions.len() / 8).max(1);
            let keep = self.questions.len() - drop_n;
            self.questions.truncate(keep);
            self.extra_questions += drop_n;
        }
    }
}

fn json_bytes(summary: &Summary) -> usize {
    serde_json::to_vec(summary)
        .map(|v| v.len())
        .unwrap_or(usize::MAX)
}

/// Outcome of refreshing a pending digest item right before a send attempt.
pub(crate) enum DigestSend {
    /// Unchanged: send as-is.
    Send,
    /// Updated: caller persists `Item` before sending.
    Updated,
    /// Everything in the digest was pruned (or cursor already settled past it): drop & settle.
    Drop,
}

/// Result of preparing a `digest` schedule tick in the event handler.
pub(crate) enum TickPlan {
    /// Already handled (stale, empty, or already has an item).
    Done { has_item: bool },
    /// Recorded in `deferred`; wake and hold are applied when it materializes on settlement.
    Deferred,
    /// Ready to create a fresh digest item for `(meta.after, meta.through]`.
    Create(DigestItem),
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

/// Advance `through` for an empty window ONLY if no digest is pending and `through` is still
/// at `expected_after`. Never clears an unrelated pending digest.
async fn advance_empty(hub: &dyn Hub, expected_after: u64, through: u64) -> hub::Result<bool> {
    let mut advanced = false;
    update(hub, |cursor| {
        advanced = false;
        if cursor.pending.is_some() || cursor.through != expected_after || through <= cursor.through
        {
            return false;
        }
        cursor.through = through;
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
        if cursor.pending.is_some() || cursor.through != expected_after || through <= cursor.through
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
async fn settle_pending(hub: &dyn Hub, item_id: &str, after: u64, through: u64) -> hub::Result<()> {
    update(hub, |cursor| {
        let mut changed = false;
        if let Some(pending) = cursor.pending.as_ref().filter(|p| p.item == item_id) {
            cursor.through = cursor.through.max(pending.through);
            cursor.pending = None;
            changed = true;
        } else if cursor.pending.is_none() && cursor.through == after && through > cursor.through {
            cursor.through = through;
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
#[allow(clippy::too_many_arguments)]
pub(crate) async fn settle(
    hub: &dyn Hub,
    item_id: &str,
    after: u64,
    through: u64,
    from: Time,
    settings: &Settings,
    queue: &Queue,
    waker: &Waker,
) -> hub::Result<()> {
    settle_pending(hub, item_id, after, through).await?;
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
        let state = match hub.doc_get(&name).await? {
            None => None,
            Some(doc) => match serde_json::from_value::<Item>(doc.value) {
                Ok(item) => Some(item.state),
                Err(e) => {
                    tracing::error!(item = name, "not an item, clearing pending digest: {e}");
                    None
                }
            },
        };
        match state {
            Some(ItemState::Unsent | ItemState::Pending) => cursor,
            Some(ItemState::Sent | ItemState::Dropped) => {
                let (id, after, seq) = (&pending.item, cursor.through, pending.through);
                settle_pending(hub, id, after, seq).await?;
                load(hub).await?.0
            }
            None => clear_missing_pending(hub, &pending.item).await?,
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
    match claim_pending(hub, &item.id, meta.after, meta.through).await? {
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
            Ok(_) => return Ok(()),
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
            let after = item.digest.as_ref().map_or(cursor.through, |d| d.after);
            let seq = msg.place.seq;
            match item.state {
                ItemState::Unsent => match claim_pending(hub, &msg.env.id, after, seq).await? {
                    Claim::Claimed => {
                        let holds = wake::holds(hub).await?;
                        queue.add(&item, now, holds.get(&item.id));
                        return Ok(TickPlan::Done { has_item: true });
                    }
                    Claim::Stale => {
                        drop_unsent_item(hub, &item_name).await?;
                        continue;
                    }
                },
                ItemState::Sent | ItemState::Dropped => {
                    let id = &msg.env.id;
                    settle(hub, id, after, seq, from, settings, queue, waker).await?;
                    return Ok(TickPlan::Done { has_item: true });
                }
                ItemState::Pending => return Ok(TickPlan::Done { has_item: true }),
            }
        }
        if stale {
            return Ok(TickPlan::Done { has_item: false });
        }
        let chars = settings.tuning.title_chars as usize;
        let (after, through) = (cursor.through, msg.place.seq);
        let meta = assemble_item(hub, after, through, from, chars, SUMMARY_BYTES).await?;
        if meta.summary.is_empty() {
            if advance_empty(hub, cursor.through, msg.place.seq).await? {
                return Ok(TickPlan::Done { has_item: false });
            }
            continue;
        }
        return Ok(TickPlan::Create(meta));
    }
}

/// Create the digest item planned by [`prepare_tick`], applying `hold` when a `wakes` row at
/// stage `instead` holds the digest for the deputy.
pub(crate) async fn create_tick(
    hub: &dyn Hub,
    msg: &Message,
    meta: DigestItem,
    settings: &Settings,
    queue: &Queue,
    hold: Option<&Hold>,
) -> hub::Result<bool> {
    create_item(hub, &msg.env.id, meta, settings, queue, hold).await
}

#[allow(clippy::too_many_arguments)]
async fn materialize(
    hub: &dyn Hub,
    tick_id: &str,
    through_seq: u64,
    after_seq: u64,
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
    let chars = settings.tuning.title_chars as usize;
    let meta = assemble_item(hub, after_seq, through_seq, from, chars, SUMMARY_BYTES).await?;
    if meta.summary.is_empty() {
        if let (Some(rules), Some(msg)) = (rules.as_ref(), tick_msg.as_ref()) {
            waker.take(rules, msg, false, false).await?;
        }
        if advance_empty(hub, after_seq, through_seq).await? {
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
        let created = create_item(hub, tick_id, meta, settings, queue, hold.as_ref()).await?;
        waker.finish_hold(tick_id);
        drop(guard);
        waker.stir.notify_one();
        return Ok(created);
    }
    if let (Some(rules), Some(msg)) = (rules.as_ref(), tick_msg.as_ref()) {
        waker.take(rules, msg, true, false).await?;
    }
    let created = create_item(hub, tick_id, meta, settings, queue, None).await?;
    waker.finish_hold(tick_id);
    waker.stir.notify_one();
    Ok(created)
}

async fn create_item(
    hub: &dyn Hub,
    tick_id: &str,
    meta: DigestItem,
    settings: &Settings,
    queue: &Queue,
    hold: Option<&Hold>,
) -> hub::Result<bool> {
    let now = hub.clock().now();
    let item_name = format!("{PREFIX}{tick_id}");
    let (after_seq, through_seq) = (meta.after, meta.through);
    let (title, priority, link) = render(&meta.summary, settings);
    let mut item = Item::digest_at(tick_id, meta, title, priority, link, now);
    if let Some(hold) = hold.filter(|h| h.until > now) {
        item.next_at = Some(hold.until);
    }
    let value = to_value(&item).expect("an item is JSON");
    let stored = match hub.doc_create(&item_name, value).await {
        Ok(_) => Some(item),
        Err(HubError::Conflict { .. }) => {
            let doc = hub.doc_get(&item_name).await?;
            doc.and_then(|d| serde_json::from_value::<Item>(d.value).ok())
        }
        Err(e) => return Err(e),
    };
    match stored {
        Some(item) if item.state == ItemState::Unsent => {
            let claim = claim_pending(hub, tick_id, after_seq, through_seq).await?;
            if claim == Claim::Claimed {
                queue.add(&item, now, hold);
                Ok(true)
            } else {
                drop_unsent_item(hub, &item_name).await?;
                Ok(false)
            }
        }
        Some(item) if matches!(item.state, ItemState::Sent | ItemState::Dropped) => {
            settle_pending(hub, tick_id, after_seq, through_seq).await?;
            Ok(true)
        }
        _ => Ok(false),
    }
}

/// Prune answered/withdrawn `p2` questions from a digest item right before a channel send,
/// using the `DigestItem` stored atomically on `item` itself.
pub(crate) async fn prepare_send(
    hub: &dyn Hub,
    item: &mut Item,
    from: Time,
    settings: &Settings,
) -> hub::Result<DigestSend> {
    let Some(meta) = item.digest.as_ref() else {
        return Ok(DigestSend::Send);
    };
    let (cursor, _) = load(hub).await?;
    if cursor.through >= meta.through {
        return Ok(DigestSend::Drop);
    }
    if meta.summary.questions.is_empty() && meta.summary.extra_questions == 0 {
        return Ok(DigestSend::Send);
    }
    let mut updated = meta.summary.clone();
    let mut expired_pruned = meta.omitted_expired_pruned;
    let absorbed_before: Vec<String> = updated
        .questions
        .iter()
        .filter(|q| meta.omitted_open > 0 && q.seq > meta.omitted_after)
        .map(|q| q.id.clone())
        .collect();
    let prev_remaining_omitted = absorbed_before.len() + updated.extra_questions;
    prune_questions(hub, &mut updated.questions, meta.through).await?;
    let still_open: HashSet<&str> = updated.questions.iter().map(|q| q.id.as_str()).collect();
    let pruned_absorbed: Vec<String> = absorbed_before
        .into_iter()
        .filter(|id| !still_open.contains(id.as_str()))
        .collect();
    let newly_pruned_absorbed = pruned_absorbed.len();

    if updated.extra_questions > 0 {
        if meta.omitted_open > 0 {
            // Scan only the omitted open span `(omitted_after, omitted_through]` and exclude
            // questions already resolved before assembly (`assembled_tail` /
            // `assembled_thread_rev`), keeping omitted accounting exact and O(1).
            let scan = assemble_omitted(hub, meta, from).await?;
            for id in &pruned_absorbed {
                if !scan.resolved.contains(id) {
                    expired_pruned += 1;
                }
            }
            let ids = updated.questions.iter().map(|q| q.id.clone());
            let mut have: HashSet<String> = ids.collect();
            for q in scan.open {
                if have.insert(q.id.clone()) {
                    updated.questions.push(q);
                }
            }
            let open_omitted = updated
                .questions
                .iter()
                .filter(|q| q.seq > meta.omitted_after)
                .count();
            if !scan.gapped {
                updated.extra_questions = 0;
            } else {
                let accounted = open_omitted + scan.resolved.len() + expired_pruned;
                let scan_expired = meta.omitted_open.saturating_sub(accounted);
                let prev_bound = prev_remaining_omitted
                    .saturating_sub(newly_pruned_absorbed)
                    .saturating_sub(open_omitted);
                updated.extra_questions = scan_expired.min(prev_bound);
            }
        } else {
            let scan = assemble_questions(hub, meta.after, meta.through, from).await?;
            if !scan.gapped {
                updated.questions = scan.open;
                updated.extra_questions = 0;
            }
        }
        let chars = settings.tuning.title_chars as usize;
        updated.compact(chars, SUMMARY_BYTES);
    }
    if updated.is_empty() {
        return Ok(DigestSend::Drop);
    }
    let (title, priority, link) = render(&updated, settings);
    let changed = updated != meta.summary
        || expired_pruned != meta.omitted_expired_pruned
        || item.title != title
        || item.priority != priority
        || item.link != link;
    if !changed {
        return Ok(DigestSend::Send);
    }
    item.title = title;
    item.priority = priority;
    item.link = link;
    if let Some(meta) = item.digest.as_mut() {
        meta.summary = updated;
        meta.omitted_expired_pruned = expired_pruned;
    }
    Ok(DigestSend::Updated)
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
            let id = &item.id;
            let after = item.digest.as_ref().map_or(cursor.through, |d| d.after);
            let seq = pending.through;
            settle(hub, id, after, seq, from, settings, queue, waker).await?;
            queue.drop_entry(&name);
            return Ok(());
        }
        if item.state != ItemState::Unsent {
            return Ok(());
        }
        match prepare_send(hub, &mut item, from, settings).await? {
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
                        let id = &item.id;
                        settle(hub, id, after, seq, from, settings, queue, waker).await?;
                        queue.drop_entry(&name);
                        return Ok(());
                    }
                    Err(HubError::Conflict { .. }) => continue,
                    Err(e) => return Err(e),
                }
            }
            DigestSend::Updated => {
                let value = to_value(&item).expect("an item is JSON");
                match hub.doc_update(&name, value, doc.revision).await {
                    Ok(_) => {
                        queue.bump_epoch();
                        return Ok(());
                    }
                    Err(HubError::Conflict { .. }) => {}
                    Err(e) => return Err(e),
                }
            }
        }
    }
}

/// Remove questions resolved by `evt.owner.answer` or matching asker `withdraw` in
/// `(after_seq, through_seq]`.
async fn prune_questions_evt(
    hub: &dyn Hub,
    questions: &mut Vec<Question>,
    after_seq: u64,
    through_seq: u64,
) -> hub::Result<()> {
    if questions.is_empty() || after_seq >= through_seq {
        return Ok(());
    }
    let filters = [ANSWER.to_owned(), QUESTION.to_owned()];
    let mut at = Place::new(EVENTS, after_seq);
    let tail = Place::new(EVENTS, through_seq);
    loop {
        match hub.event_next(&filters, &at, &tail).await? {
            EventStep::End => break,
            EventStep::Passed(place) | EventStep::Gap { last: place, .. } => at = place,
            EventStep::Unread(m) => at = m.place,
            EventStep::Event(m) => {
                at = m.place.clone();
                questions.retain(|q| {
                    let asked = Asked {
                        ask: q.id.clone(),
                        seat: q.seat.clone(),
                    };
                    !resolves_question(&m, &asked)
                });
                if questions.is_empty() {
                    break;
                }
            }
        }
    }
    Ok(())
}

/// Remove questions that are closed in `doc.owner.thread.<id>` or already answered/withdrawn
/// in `EVT` after `after_seq`.
async fn prune_questions(
    hub: &dyn Hub,
    questions: &mut Vec<Question>,
    after_seq: u64,
) -> hub::Result<()> {
    let mut open = Vec::with_capacity(questions.len());
    for q in questions.drain(..) {
        if !thread_closed(hub, &q.id).await? {
            open.push(q);
        }
    }
    *questions = open;
    if questions.is_empty() {
        return Ok(());
    }
    let tail = hub.events_tail().await?.seq;
    prune_questions_evt(hub, questions, after_seq, tail).await
}

struct QuestionScan {
    open: Vec<Question>,
    resolved: HashSet<String>,
    gapped: bool,
}

/// Re-scan omitted `p2` questions in `(meta.omitted_after, meta.omitted_through]`, discarding
/// any ask already resolved before assembly (`assembled_tail` / `assembled_thread_rev`) and
/// splitting the remaining readable asks into still-open vs newly-resolved post-assembly.
async fn assemble_omitted(
    hub: &dyn Hub,
    meta: &DigestItem,
    from: Time,
) -> hub::Result<QuestionScan> {
    let filters = [QUESTION.to_owned(), ANSWER.to_owned()];
    let mut at = Place::new(EVENTS, meta.omitted_after);
    let through = Place::new(EVENTS, meta.omitted_through);
    let mut scan = Scan::default();
    let mut gapped = false;
    loop {
        match hub.event_next(&filters, &at, &through).await? {
            EventStep::End => break,
            EventStep::Passed(place) => at = place,
            EventStep::Gap { last: place, .. } => {
                gapped = true;
                at = place;
            }
            EventStep::Unread(m) => at = m.place,
            EventStep::Event(m) => {
                at = m.place.clone();
                if meta.omitted_after == 0 && m.accepted_at().is_some_and(|t| t < from) {
                    continue;
                }
                scan.take(&m);
            }
        }
    }
    let mut questions = Vec::new();
    for id in scan.p2_order {
        let Some((event_id, seat, title, seq)) = scan.p2_map.remove(&id) else {
            continue;
        };
        if has_item(hub, &event_id).await? {
            continue;
        }
        questions.push(Question {
            id,
            seat,
            title,
            seq,
        });
    }
    // Discard asks already resolved in EVT before assembly (including within `through`).
    prune_questions_evt(
        hub,
        &mut questions,
        meta.omitted_through,
        meta.assembled_tail,
    )
    .await?;
    let mut remaining = Vec::with_capacity(questions.len());
    let mut resolved = HashSet::new();
    for q in questions {
        match thread_closed_rev(hub, &q.id).await? {
            Some(rev) if rev <= meta.assembled_thread_rev => {}
            Some(_) => {
                resolved.insert(q.id);
            }
            None => remaining.push(q),
        }
    }
    let mut post: HashSet<String> = remaining.iter().map(|q| q.id.clone()).collect();
    let tail = hub.events_tail().await?.seq;
    prune_questions_evt(hub, &mut remaining, meta.assembled_tail, tail).await?;
    for q in &remaining {
        post.remove(&q.id);
    }
    resolved.extend(post);
    Ok(QuestionScan {
        open: remaining,
        resolved,
        gapped,
    })
}

/// Re-scan only the `p2` questions in `(after_seq, through_seq]` (fallback for pre-upgrade
/// items without `omitted_open` metadata).
async fn assemble_questions(
    hub: &dyn Hub,
    after_seq: u64,
    through_seq: u64,
    from: Time,
) -> hub::Result<QuestionScan> {
    let filters = [QUESTION.to_owned(), ANSWER.to_owned()];
    let mut at = Place::new(EVENTS, after_seq);
    let through = Place::new(EVENTS, through_seq);
    let mut scan = Scan::default();
    let mut gapped = false;
    loop {
        match hub.event_next(&filters, &at, &through).await? {
            EventStep::End => break,
            EventStep::Passed(place) => at = place,
            EventStep::Gap { last: place, .. } => {
                gapped = true;
                at = place;
            }
            EventStep::Unread(m) => at = m.place,
            EventStep::Event(m) => {
                at = m.place.clone();
                if after_seq == 0 && m.accepted_at().is_some_and(|t| t < from) {
                    continue;
                }
                scan.take(&m);
            }
        }
    }
    let mut questions = Vec::new();
    let mut candidates = HashSet::new();
    for id in scan.p2_order {
        let Some((event_id, seat, title, seq)) = scan.p2_map.remove(&id) else {
            continue;
        };
        if has_item(hub, &event_id).await? {
            continue;
        }
        candidates.insert(id.clone());
        questions.push(Question {
            id,
            seat,
            title,
            seq,
        });
    }
    prune_questions(hub, &mut questions, through_seq).await?;
    for q in &questions {
        candidates.remove(&q.id);
    }
    Ok(QuestionScan {
        open: questions,
        resolved: candidates,
        gapped,
    })
}

/// Scan `EVT` by place from `(after_seq, through_seq]`, skip events that already had their
/// own immediate `doc.notifier.item.<id>` when handled, read set-aside items from
/// `doc.state.unit.*`, and compact into a bounded [`DigestItem`].
async fn assemble_item(
    hub: &dyn Hub,
    after_seq: u64,
    through_seq: u64,
    from: Time,
    title_chars: usize,
    max_bytes: usize,
) -> hub::Result<DigestItem> {
    let filters: Vec<String> = SCAN_FILTERS.iter().map(|s| (*s).to_owned()).collect();
    let mut at = Place::new(EVENTS, after_seq);
    let through = Place::new(EVENTS, through_seq);
    let mut scan = Scan::default();

    loop {
        match hub.event_next(&filters, &at, &through).await? {
            EventStep::End => break,
            EventStep::Passed(place) | EventStep::Gap { last: place, .. } => at = place,
            EventStep::Unread(m) => at = m.place,
            EventStep::Event(m) => {
                at = m.place.clone();
                if after_seq == 0 && m.accepted_at().is_some_and(|t| t < from) {
                    continue;
                }
                scan.take(&m);
            }
        }
    }

    // Preserve the routing decision made when each event was handled: an event that was
    // delivered urgently already has `doc.notifier.item.<id>` on the hub, regardless of
    // later rule changes.
    let mut questions = Vec::new();
    for id in scan.p2_order {
        let Some((event_id, seat, title, seq)) = scan.p2_map.remove(&id) else {
            continue;
        };
        if has_item(hub, &event_id).await? {
            continue;
        }
        questions.push(Question {
            id,
            seat,
            title,
            seq,
        });
    }
    let assembled_tail = hub.events_tail().await?.seq.max(through_seq);
    let mut doc_closed = Vec::new();
    let mut open = Vec::with_capacity(questions.len());
    for q in questions {
        if let Some(rev) = thread_closed_rev(hub, &q.id).await? {
            doc_closed.push((q.seq, rev));
        } else {
            open.push(q);
        }
    }
    let mut questions = open;
    prune_questions_evt(hub, &mut questions, through_seq, assembled_tail).await?;

    let mut landings = Vec::new();
    for (event_id, line) in scan.landings {
        if !has_item(hub, &event_id).await? {
            landings.push(line);
        }
    }

    let mut override_counts: BTreeMap<(String, String), (u64, u64)> = BTreeMap::new();
    for (event_id, unit, way, refused) in scan.overrides {
        if has_item(hub, &event_id).await? {
            continue;
        }
        let entry = override_counts.entry((unit, way)).or_insert((0, 0));
        entry.0 += 1;
        if refused {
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
    let all_open_seqs: Vec<u64> = questions.iter().map(|q| q.seq).collect();
    let mut summary = Summary {
        questions,
        landings,
        overrides,
        aside,
        ..Summary::default()
    };
    if !summary.is_empty() {
        summary.compact(title_chars, max_bytes);
    }
    let mut meta = DigestItem {
        after: after_seq,
        through: through_seq,
        summary,
        omitted_after: 0,
        omitted_through: 0,
        omitted_open: 0,
        assembled_tail: 0,
        assembled_thread_rev: 0,
        omitted_expired_pruned: 0,
    };
    if meta.summary.extra_questions > 0 {
        let omitted = &all_open_seqs[meta.summary.questions.len()..];
        let omitted_after = omitted.first().map_or(after_seq, |&s| s.saturating_sub(1));
        let omitted_through = omitted.last().copied().unwrap_or(through_seq);
        meta.omitted_after = omitted_after;
        meta.omitted_through = omitted_through;
        meta.omitted_open = omitted.len();
        meta.assembled_tail = assembled_tail;
        meta.assembled_thread_rev = doc_closed
            .iter()
            .filter(|&&(seq, _)| seq > omitted_after && seq <= omitted_through)
            .map(|&(_, rev)| rev)
            .max()
            .unwrap_or(0);
    }
    Ok(meta)
}

async fn has_item(hub: &dyn Hub, event_id: &str) -> hub::Result<bool> {
    Ok(hub.doc_get(&format!("{PREFIX}{event_id}")).await?.is_some())
}

#[derive(Default)]
struct Scan {
    seen: HashSet<String>,
    p2_order: Vec<String>,
    p2_map: BTreeMap<String, (String, String, String, u64)>,
    landings: Vec<(String, String)>,
    overrides: Vec<(String, String, String, bool)>,
}

impl Scan {
    fn take(&mut self, m: &Message) {
        let kind = m.env.kind.as_str();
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
                            self.p2_map.insert(
                                asked.ask,
                                (m.env.id.clone(), asked.seat, title, m.place.seq),
                            );
                        }
                    }
                    Some("withdraw") => {
                        if let Some(by) = Asked::of(m)
                            && self
                                .p2_map
                                .get(&by.ask)
                                .is_some_and(|(_, seat, ..)| seat == &by.seat)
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
    questions: usize,
    listed: usize,
}

impl Limits {
    fn shrink(&mut self) -> bool {
        if self.chars > LEAST_CHARS {
            self.chars = (self.chars / 2).max(LEAST_CHARS);
        } else if self.questions > 1 {
            self.questions -= 1;
        } else if self.listed > 1 {
            self.listed -= 1;
        } else {
            return false;
        }
        true
    }
}

/// Format a non-empty digest summary into `(title, priority, link)` bounded to fit a channel
/// (`release::MOST_BYTES`), with all untrusted strings redacted and v3 console hash links.
pub fn render(summary: &Summary, settings: &Settings) -> (String, Priority, String) {
    let total_questions = summary.questions.len() + summary.extra_questions;
    let priority = if total_questions == 0 {
        Priority::Normal
    } else {
        Priority::High
    };
    let single_question = total_questions == 1
        && summary.questions.len() == 1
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
        questions: QUESTIONS,
        listed: LISTED,
    };
    let mut text = loop {
        let text = within(&limits, summary, single_question);
        if text.len() + link.len() <= release::MOST_BYTES || !limits.shrink() {
            break text;
        }
    };
    let max_text = release::MOST_BYTES.saturating_sub(link.len());
    if text.len() > max_text {
        text = bound(text, max_text);
    }
    (text, priority, link)
}

fn question_label(q: &Question) -> &str {
    if q.title.is_empty() { &q.id } else { &q.title }
}

fn within(limits: &Limits, summary: &Summary, single_question: bool) -> String {
    if single_question {
        let title = format!("p2 question: {}", question_label(&summary.questions[0]));
        return shown(&title, limits.chars);
    }
    let total_questions = summary.questions.len() + summary.extra_questions;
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

    if total_questions > 0 {
        lines.push("Questions (p2):".into());
        let displayed = summary.questions.len().min(limits.questions);
        for q in summary.questions.iter().take(displayed) {
            lines.push(format!("- {}", shown(question_label(q), limits.chars)));
        }
        let rest = total_questions.saturating_sub(displayed);
        if rest > 0 {
            lines.push(format!("and {rest} more"));
        }
    }
    if total_landings > 0 {
        lines.push("Landed:".into());
        let displayed = summary.landings.len().min(limits.listed);
        for landing in summary.landings.iter().take(displayed) {
            lines.push(format!("- {}", shown(landing, limits.chars)));
        }
        let rest = total_landings.saturating_sub(displayed);
        if rest > 0 {
            lines.push(format!("and {rest} more"));
        }
    }
    if total_override_groups > 0 {
        lines.push("Overrides:".into());
        let displayed = summary.overrides.len().min(limits.listed);
        for ov in summary.overrides.iter().take(displayed) {
            let line = if ov.refused > 0 {
                format!(
                    "{} {}: {} ({} refused)",
                    ov.unit, ov.way, ov.count, ov.refused
                )
            } else {
                format!("{} {}: {}", ov.unit, ov.way, ov.count)
            };
            lines.push(format!("- {}", shown(&line, limits.chars)));
        }
        let rest = total_override_groups.saturating_sub(displayed);
        if rest > 0 {
            lines.push(format!("and {rest} more"));
        }
    }
    if total_aside > 0 {
        lines.push("Set aside:".into());
        let displayed = summary.aside.len().min(limits.listed);
        for a in summary.aside.iter().take(displayed) {
            let line = format!("{}: {} {}", a.unit, a.kind, a.id);
            lines.push(format!("- {}", shown(&line, limits.chars)));
        }
        let rest = total_aside.saturating_sub(displayed);
        if rest > 0 {
            lines.push(format!("and {rest} more"));
        }
    }
    lines.join("\n")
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
                seq: 0,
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
                    seq: n as u64,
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
                    seq: (n + 1) as u64,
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
                    seq: (n + 1) as u64,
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
        assert_eq!(summary.landings.len(), LISTED);
        assert_eq!(summary.extra_landings, 15);
        let (title, priority, link) = render(&summary, &settings());
        assert_eq!(priority, Priority::High);
        assert!(title.starts_with("Digest: 1500 p2 questions, 25 landed\n"));
        assert!(title.len() + link.len() <= release::MOST_BYTES);
    }

    async fn compact_item(hub: &dyn Hub, through: u64, now: Time) -> DigestItem {
        let item = assemble_item(hub, 0, through, now, 200, 180).await;
        item.unwrap()
    }

    #[tokio::test]
    async fn prepare_send_rescans_when_extra_questions_were_omitted_by_compaction() {
        use hgl_ai_kit::{About, Clock as _, Draft, hub::memory::MemoryHub};
        use serde_json::json;

        let (bus, clock) = MemoryHub::scripted();
        bus.unit("bridge", "bridge", true);
        bus.grant("bridge", "evt.roles.>");
        let bridge = bus.connect("bridge.host-a");
        let owner = bus.connect("owner");
        let hub = bus.connect("notifier");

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

        // Force ID truncation (`extra_questions > 0`) while retaining the first question.
        let meta = compact_item(&hub, last_seq, clock.now()).await;
        assert_eq!(meta.summary.questions.len(), 1, "{meta:?}");
        assert_eq!(meta.summary.extra_questions, 2, "{meta:?}");

        let s = settings();
        let (title, priority, link) = render(&meta.summary, &s);
        let mut item = Item::digest_at("tick-1", meta, title, priority, link, clock.now());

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

        let now = clock.now();
        let res = prepare_send(&hub, &mut item, now, &s).await.unwrap();
        assert!(matches!(res, DigestSend::Updated));
        let meta = item.digest.as_ref().unwrap();
        assert_eq!(meta.summary.extra_questions, 0);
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

        let meta = compact_item(&hub, last_seq, clock.now()).await;
        assert_eq!(meta.summary.questions.len(), 1);
        assert_eq!(meta.summary.extra_questions, 2);

        let s = settings();
        let (title, priority, link) = render(&meta.summary, &s);
        let mut item = Item::digest_at("tick-1", meta, title, priority, link, clock.now());

        // Expire every ask event in the window while the retained question is still open.
        for place in places {
            bus.remove(&place);
        }

        let now = clock.now();
        let res = prepare_send(&hub, &mut item, now, &s).await.unwrap();
        assert!(matches!(res, DigestSend::Send));
        assert_eq!(item.digest.as_ref().unwrap().summary.questions.len(), 1);
        assert_eq!(item.digest.as_ref().unwrap().summary.extra_questions, 2);

        // Answering the retained question in `doc.owner.thread` still prunes it across the gap.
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
        assert!(matches!(res, DigestSend::Updated));
        assert!(item.digest.as_ref().unwrap().summary.questions.is_empty());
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

        let meta = compact_item(&hub, last_seq, clock.now()).await;
        assert_eq!(meta.summary.questions.len(), 1);
        assert_eq!(meta.summary.extra_questions, 2);

        let s = settings();
        let (title, priority, link) = render(&meta.summary, &s);
        let mut item = Item::digest_at("tick-1", meta, title, priority, link, clock.now());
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

        let now = clock.now();
        let res = prepare_send(&hub, &mut item, now, &s).await.unwrap();
        assert!(matches!(res, DigestSend::Updated));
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

        // A resolved retained question must not be double-counted against an expired omitted ask.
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
        let meta = compact_item(&hub, last_seq, clock.now()).await;
        assert_eq!(meta.summary.questions.len(), 1);
        assert_eq!(meta.summary.extra_questions, 2);
        let (title, priority, link) = render(&meta.summary, &s);
        let mut item = Item::digest_at("tick-2", meta, title, priority, link, clock.now());

        // Expire omitted q-00000012 (still open); answer retained q-00000011 and omitted 13.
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
        let now = clock.now();
        let res = prepare_send(&hub, &mut item, now, &s).await.unwrap();
        assert!(matches!(res, DigestSend::Updated));
        let meta = item.digest.as_ref().unwrap();
        assert!(meta.summary.questions.is_empty());
        assert_eq!(meta.summary.extra_questions, 1);

        // A second pass with identical EVT and thread state must not double-subtract resolved IDs.
        let res = prepare_send(&hub, &mut item, now, &s).await.unwrap();
        assert!(matches!(res, DigestSend::Send));
        let meta = item.digest.as_ref().unwrap();
        assert!(meta.summary.questions.is_empty());
        assert_eq!(meta.summary.extra_questions, 1);

        // Expiring q-00000011 and q-00000013 too keeps extra_questions monotonically at 1.
        bus.remove(&places[0]);
        let res = prepare_send(&hub, &mut item, now, &s).await.unwrap();
        assert!(matches!(res, DigestSend::Send));
        bus.remove(&places[2]);
        let res = prepare_send(&hub, &mut item, now, &s).await.unwrap();
        assert!(matches!(res, DigestSend::Send));
        let meta = item.digest.as_ref().unwrap();
        assert!(meta.summary.questions.is_empty());
        assert_eq!(meta.summary.extra_questions, 1);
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
        let meta = compact_item(&hub, last_seq, clock.now()).await;
        assert_eq!(meta.summary.questions.len(), 1);
        assert_eq!(meta.summary.extra_questions, total - 1);
        assert_eq!(meta.omitted_after, places[0].seq);
        assert_eq!(meta.omitted_through, last_seq);
        assert_eq!(meta.omitted_open, total - 1);

        let s = settings();
        let (title, priority, link) = render(&meta.summary, &s);
        let mut item = Item::digest_at("tick-one", meta, title, priority, link, clock.now());

        // Expire the retained ask and one omitted ask (`places[1]`, kept open); answer the rest.
        bus.remove(&places[0]);
        bus.remove(&places[1]);
        for i in 1..=total {
            if i == 2 {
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

        let now = clock.now();
        let res = prepare_send(&hub, &mut item, now, &s).await.unwrap();
        assert!(matches!(res, DigestSend::Updated));
        let meta = item.digest.as_ref().unwrap();
        assert!(meta.summary.questions.is_empty());
        assert_eq!(meta.summary.extra_questions, 1);
        // Accounting is O(1) metadata independent of how many questions were resolved.
        let encoded = serde_json::to_vec(meta).unwrap();
        assert!(encoded.len() < 256, "constant metadata: {}", encoded.len());

        // Second pass with identical state stays stable and does not double-subtract.
        let res = prepare_send(&hub, &mut item, now, &s).await.unwrap();
        assert!(matches!(res, DigestSend::Send));
        assert_eq!(item.digest.as_ref().unwrap().summary.extra_questions, 1);

        // When only retained asks expire and all 300 questions are answered, the digest drops.
        let (bus, clock) = MemoryHub::scripted();
        bus.unit("bridge", "bridge", true);
        bus.grant("bridge", "evt.roles.>");
        let bridge = bus.connect("bridge.host-a");
        let owner = bus.connect("owner");
        let hub = bus.connect("notifier");
        let mut places = Vec::with_capacity(total);
        for i in 1..=total {
            let body = json!({
                "type": "ask",
                "title": format!("Question {i}"),
                "priority": "p2",
                "question": "Which?",
            });
            let about = About {
                ask: Some(format!("q-{i:08x}")),
                ..About::default()
            };
            let draft = Draft::new(QUESTION, body)
                .id(format!("ask-{i}"))
                .about(about)
                .from_seat("seat-a", "implementor");
            places.push(bridge.publish(draft).await.unwrap().place);
        }
        let last_seq = places.last().unwrap().seq;
        let meta = compact_item(&hub, last_seq, clock.now()).await;
        let (title, priority, link) = render(&meta.summary, &s);
        let mut item = Item::digest_at("tick-all", meta, title, priority, link, clock.now());
        bus.remove(&places[0]);
        for i in 1..=total {
            let body = json!({
                "id": format!("q-{i:08x}"),
                "type": "answer",
                "user": "github:owner",
                "choice": "accept",
            });
            let draft = Draft::new(ANSWER, body).id(format!("ans-{i}"));
            owner.publish(draft).await.unwrap();
        }
        let now = clock.now();
        let res = prepare_send(&hub, &mut item, now, &s).await.unwrap();
        assert!(matches!(res, DigestSend::Drop));
    }

    #[tokio::test]
    async fn prepare_send_distinguishes_pre_assembly_resolved_candidates_across_partial_gap() {
        use hgl_ai_kit::{About, Clock as _, Draft, hub::memory::MemoryHub};
        use serde_json::json;

        let s = settings();

        // 1. Exact Round 8 counterexample: q2 answered after tick before assembly; expire q2,
        // answer q1, q3, q4 -> must drop with no phantom question.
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
        // Answer q2 after tick boundary (`through`) but before assembly.
        let ans2 = json!({
            "id": "q-00000002",
            "type": "answer",
            "user": "github:owner",
            "choice": "accept",
        });
        owner
            .publish(Draft::new(ANSWER, ans2).id("ans-2"))
            .await
            .unwrap();

        let meta = compact_item(&hub, through, clock.now()).await;
        assert_eq!(meta.summary.questions.len(), 1);
        assert_eq!(meta.summary.extra_questions, 2);
        assert_eq!(meta.omitted_open, 2);
        let (title, priority, link) = render(&meta.summary, &s);
        let mut item = Item::digest_at("tick-pre-1", meta, title, priority, link, clock.now());

        bus.remove(&places[1]);
        for (i, id) in [(1, "q-00000001"), (3, "q-00000003"), (4, "q-00000004")] {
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
        let now = clock.now();
        let res = prepare_send(&hub, &mut item, now, &s).await.unwrap();
        assert!(matches!(res, DigestSend::Drop));

        // 2. Pre-resolved ask strictly inside the omitted span (`q3` between open `q2` and `q4`):
        // (a) expiring `q3` and answering `q1, q2, q4` drops; (b) expiring open `q2` while keeping
        // pre-resolved `q3` readable and answering `q1, q4` preserves `extra_questions == 1`
        // across repeated passes.
        let (bus, clock) = MemoryHub::scripted();
        bus.unit("bridge", "bridge", true);
        bus.grant("bridge", "evt.roles.>");
        let bridge = bus.connect("bridge.host-a");
        let owner = bus.connect("owner");
        let hub = bus.connect("notifier");

        let mut places = Vec::new();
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
            places.push(bridge.publish(draft).await.unwrap().place);
        }
        let through = places.last().unwrap().seq;
        let ans3 = json!({
            "id": "q-00000013",
            "type": "answer",
            "user": "github:owner",
            "choice": "accept",
        });
        owner
            .publish(Draft::new(ANSWER, ans3).id("ans-3"))
            .await
            .unwrap();

        let meta = compact_item(&hub, through, clock.now()).await;
        assert_eq!(meta.summary.questions.len(), 1);
        assert_eq!(meta.summary.extra_questions, 2);
        assert_eq!(meta.omitted_open, 2);
        let (title, priority, link) = render(&meta.summary, &s);
        let mut item = Item::digest_at("tick-mid-a", meta, title, priority, link, clock.now());

        bus.remove(&places[2]);
        for (i, id) in [(1, "q-00000011"), (2, "q-00000012"), (4, "q-00000014")] {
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
        let now = clock.now();
        let res = prepare_send(&hub, &mut item, now, &s).await.unwrap();
        assert!(matches!(res, DigestSend::Drop));

        // 2b: Same middle pre-resolved q3 (readable), expire open q2, answer q1 and q4.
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
        // Close q3 via doc.owner.thread only before assembly (no EVT answer).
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
        owner
            .doc_create("doc.owner.thread.q-00000023", doc3)
            .await
            .unwrap();

        let meta = compact_item(&hub, through, clock.now()).await;
        assert_eq!(meta.summary.questions.len(), 1);
        assert_eq!(meta.summary.extra_questions, 2);
        assert_eq!(meta.omitted_open, 2);
        let (title, priority, link) = render(&meta.summary, &s);
        let mut item = Item::digest_at("tick-mid-b", meta, title, priority, link, clock.now());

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
        let now = clock.now();
        let res = prepare_send(&hub, &mut item, now, &s).await.unwrap();
        assert!(matches!(res, DigestSend::Updated));
        let meta = item.digest.as_ref().unwrap();
        assert!(meta.summary.questions.is_empty());
        assert_eq!(meta.summary.extra_questions, 1);

        let res = prepare_send(&hub, &mut item, now, &s).await.unwrap();
        assert!(matches!(res, DigestSend::Send));
        assert_eq!(item.digest.as_ref().unwrap().summary.extra_questions, 1);
    }
}
