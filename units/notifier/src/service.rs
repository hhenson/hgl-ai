//! The service: each release, each move, wait and end of a wait of a standing role, and each
//! event that a row of the rules makes urgent, becomes one `doc.notifier.item.<id>`, written
//! before the event is acknowledged, which the [`Sender`] delivers. The [`Waker`] then
//! counts it where a row of `wakes` names it. One that waits for the deputy is
//! counted first, and its item has the end of the wait as the time of its first attempt:
//! that it goes out rests on nothing that comes later.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use async_trait::async_trait;
use chrono::Duration;
use hgl_ai_kit::{
    Check, Ctx, Handled, Hub, HubError, Message, Running, Service, Time, Unit,
    clock::{parse_stamp, utc_stamp},
    hub,
};
use serde_json::{Value, json, to_value};

use crate::{
    digest,
    gate_speed::{self, Speed},
    item::{Asked, Item, ItemState, PREFIX, QUESTION, Row, Said, item_asked, rows},
    place, release, report, schema,
    sender::{Channels, Queue, Sender},
    settings::{Live, Settings, Tuning},
    stall,
    wake::{self, Hold, Waker},
};

const DECISION: &str = "evt.coordinator.decision";
const PLACE: &str = place::KIND;
const ROLLED_BACK: &str = "evt.deploy.rolled_back";
const REPORT: &str = "evt.receiver.report";
const FAULT: &str = "evt.builder.fault";
const RELEASE: &str = release::KIND;
const STOPPED: &str = "evt.release.stopped";
const STALL: &str = stall::KIND;
const TICK: &str = digest::TICK;
const LANDED: &str = digest::LANDED;
pub(crate) const ANSWER: &str = "evt.owner.answer";
pub(crate) const OVERRIDES: &str = "evt.*.override";
const READ: [&str; 13] = [
    DECISION,
    PLACE,
    QUESTION,
    ROLLED_BACK,
    REPORT,
    FAULT,
    RELEASE,
    STOPPED,
    STALL,
    TICK,
    LANDED,
    ANSWER,
    OVERRIDES,
];

pub(crate) const RULES: &str = "doc.rules.rules";
/// Since when this hub has a notifier: `{ "from": STAMP }`, written once.
const BEGUN: &str = "doc.notifier.begun";

fn reads(kind: &str) -> bool {
    READ.contains(&kind) || is_override(kind)
}

pub(crate) fn is_override(kind: &str) -> bool {
    kind.starts_with("evt.") && kind.ends_with(".override")
}

/// The contract and major version of an event that the unit reads.
pub(crate) fn contract(kind: &str, version: u32) -> Option<(String, u32)> {
    match kind {
        STALL if matches!(version, 4 | 6 | 9) => Some((format!("{kind}.v{version}"), version)),
        DECISION | STALL => Some((format!("{kind}.v2"), 2)),
        PLACE | QUESTION | ROLLED_BACK | REPORT | FAULT | RELEASE | STOPPED | TICK | LANDED
        | ANSWER => Some((format!("{kind}.v1"), 1)),
        kind if is_override(kind) => Some(("override-record.v1".into(), 1)),
        _ => None,
    }
}

struct Notify {
    live: Arc<Live>,
    queue: Arc<Queue>,
    from: Time,
    waker: Arc<Waker>,
    /// Tells the task of `gate_speed.rs` of a tick.
    ticked: Arc<tokio::sync::Notify>,
}

/// Start the service on `hub`. The [`Sender`] is run beside it: without it nothing is
/// sent, to the owner or to the deputy.
pub async fn start(
    hub: Arc<dyn Hub>,
    live: Arc<Live>,
    channels: Channels,
) -> hub::Result<(Running, Sender)> {
    let queue = Arc::new(Queue::default());
    let settings = live.effective(hub.as_ref()).await;
    let from = begun(hub.as_ref(), &settings.tuning).await?;
    report::begin(hub.as_ref()).await?;
    let waker = Arc::new(Waker {
        hub: hub.clone(),
        live: live.clone(),
        stir: Arc::default(),
        hold_lock: tokio::sync::Mutex::new(()),
        pending: std::sync::Mutex::default(),
    });
    restore(hub.as_ref(), &queue, from, &settings, &waker).await?;
    let unit = Notify {
        live: live.clone(),
        queue: queue.clone(),
        from,
        waker: waker.clone(),
        ticked: Arc::default(),
    };
    let speed = Speed {
        hub: hub.clone(),
        live: live.clone(),
        queue: queue.clone(),
        stir: unit.ticked.clone(),
    };
    let running = Service::new("notifier", env!("CARGO_PKG_VERSION"), hub.clone())
        .consume(&READ)
        .start(unit)
        .await?;
    let sender = Sender {
        hub,
        live,
        queue,
        channels,
        waker,
        from,
        speed,
    };
    Ok((running, sender))
}

/// The time from which events are sent, releases too. The hub gives a new reader all that it
/// holds, 14 days, and the first start is not to send the owner all of that.
async fn begun(hub: &dyn Hub, tuning: &Tuning) -> hub::Result<Time> {
    let from = hub.clock().now() - Duration::minutes(tuning.first_start_minutes.into());
    let value = json!({ "from": utc_stamp(from) });
    match hub.doc_create(BEGUN, value).await {
        Ok(_) | Err(HubError::Conflict { .. }) => {}
        Err(e) => return Err(e),
    }
    let doc = hub.doc_get(BEGUN).await?;
    doc.and_then(|d| parse_stamp(d.value["from"].as_str()?))
        .ok_or_else(|| HubError::Invalid(format!("{BEGUN} holds no time")))
}

/// Take back what is not delivered, before any event is read (v2's `restore` and
/// `restore_disk`), reconcile pending/deferred digests, drop resolved or orphaned stall
/// reminders while preserving evicted still-active reminders and reconciling live titles,
/// and delete long-over item records.
async fn restore(
    hub: &dyn Hub,
    queue: &Queue,
    from: Time,
    settings: &Settings,
    waker: &Waker,
) -> hub::Result<()> {
    let now = hub.clock().now();
    let old = now - Duration::days(settings.tuning.keep_days.into());
    digest::reconcile(hub, from, settings, queue, waker).await?;
    let holds = wake::holds(hub).await?;
    let ledger = match stall::load(hub).await {
        Ok((ledger, _)) => Some(ledger),
        Err(HubError::Invalid(why)) => {
            tracing::error!("{why}");
            None
        }
        Err(e) => return Err(e),
    };
    let rules = hub
        .doc_get(RULES)
        .await?
        .map_or(Value::Null, |doc| doc.value);
    let urgent = rows(&rules).ok();
    let mut keep_rows_refs: BTreeSet<String> = ledger
        .as_ref()
        .into_iter()
        .flat_map(|l| l.active.values())
        .filter_map(|e| e.rows_ref.clone())
        .collect();
    let mut keep_digest_overflow: BTreeSet<String> = BTreeSet::new();
    for name in hub.doc_keys(PREFIX).await? {
        let Some(doc) = hub.doc_get(&name).await? else {
            continue;
        };
        let mut item: Item = match serde_json::from_value(doc.value) {
            Ok(item) => item,
            Err(e) => {
                tracing::error!(item = name, "not an item, left as it is: {e}");
                continue;
            }
        };
        match item.state {
            ItemState::Unsent => {
                if item.digest.is_some() && !digest::recover_unsent(hub, &item).await? {
                    continue;
                }
                if let Some(prefix) = digest::overflow_prefix(&item) {
                    keep_digest_overflow.insert(prefix);
                }
                let mut drop_reminder = false;
                let mut defer_reminder = false;
                let mut reconciled_title = None;
                if let Some(s) = &item.stall {
                    // Verify each reminder against its OWN `StallRef` (target, `named_ids`, and
                    // matching fields) so a newer gate report or ledger eviction never mixes two
                    // items' work sets; fall back to `ledger.active` only for legacy items
                    // serialized without `target`.
                    let in_active = ledger
                        .as_ref()
                        .is_some_and(|l| l.active.contains_key(&s.key));
                    let was_evicted = ledger.as_ref().is_some_and(|l| l.was_evicted(&s.key));
                    let checked = stall::check_ref(hub, s, ledger.as_ref(), &rules).await?;
                    match checked {
                        stall::StateCheck::Resolved => drop_reminder = true,
                        stall::StateCheck::Active {
                            detail,
                            suffix,
                            live_fields,
                        } => {
                            let still = match &urgent {
                                Some(rows) => {
                                    stall::is_ref_still_urgent(hub, s, rows, &live_fields).await?
                                }
                                None => true,
                            };
                            if still {
                                reconciled_title = detail.map(|d| (d, suffix));
                            } else {
                                drop_reminder = true;
                            }
                        }
                        stall::StateCheck::Uncertain => {
                            let still = match &urgent {
                                Some(rows) => {
                                    stall::is_ref_still_urgent(hub, s, rows, &BTreeMap::new())
                                        .await?
                                }
                                None => true,
                            };
                            if still {
                                defer_reminder = true;
                            } else {
                                drop_reminder = true;
                            }
                        }
                        stall::StateCheck::Unknown => {
                            let still = match &urgent {
                                Some(rows) => {
                                    stall::is_ref_still_urgent(hub, s, rows, &BTreeMap::new())
                                        .await?
                                }
                                None => true,
                            };
                            if !still || (ledger.is_some() && !in_active && !was_evicted) {
                                drop_reminder = true;
                            }
                        }
                    }
                }
                if drop_reminder {
                    item.state = ItemState::Dropped;
                    item.next_at = None;
                    let value = to_value(&item).expect("an item is JSON");
                    match hub.doc_update(&name, value, doc.revision).await {
                        Ok(_) | Err(HubError::Conflict { .. }) => {}
                        Err(e) => return Err(e),
                    }
                } else {
                    if let Some((detail, suffix)) = reconciled_title {
                        let want = stall::reminder_title(
                            &detail,
                            suffix.as_deref(),
                            settings.tuning.title_chars as usize,
                        );
                        if item.title != want {
                            item.title = want;
                            let value = to_value(&item).expect("an item is JSON");
                            match hub.doc_update(&name, value, doc.revision).await {
                                Ok(_) | Err(HubError::Conflict { .. }) => {}
                                Err(e) => return Err(e),
                            }
                        }
                    }
                    if let Some(r) = item.stall.as_ref().and_then(|s| s.rows_ref.as_ref()) {
                        keep_rows_refs.insert(r.clone());
                    }
                    queue.add_with_deferred(&item, now, holds.get(&item.id), defer_reminder);
                }
            }
            ItemState::Sent | ItemState::Dropped if item.created_at.is_some_and(|t| t < old) => {
                match hub.doc_delete(&name, doc.revision).await {
                    Ok(()) | Err(HubError::Conflict { .. }) => {}
                    Err(e) => return Err(e),
                }
            }
            _ => {}
        }
    }
    digest::prune_overflow(hub, &keep_digest_overflow).await?;
    stall::prune_told(hub).await?;
    if ledger.is_some() {
        stall::prune_rows_refs(hub, &keep_rows_refs).await?;
    }
    Ok(())
}

/// The rules, and their `urgent` rows.
fn urgent_rows(doc: hub::Result<Option<Arc<Value>>>) -> Result<(Arc<Value>, Vec<Row>), String> {
    let doc = doc.map_err(|e| e.to_string())?;
    let doc = doc.ok_or_else(|| format!("{RULES} is not there"))?;
    let rows = crate::item::rows(&doc)?;
    Ok((doc, rows))
}

impl Notify {
    /// Record the item and hand it to the sender. An event that comes again finds its
    /// item, and one that is not delivered is still tried. With `hold` the first attempt is
    /// at its end, unless the deputy answers before.
    async fn tell_with(
        &self,
        hub: &dyn Hub,
        msg: &Message,
        stall_push: Option<(&str, bool, bool)>,
        rows: &[Row],
        hold: Option<Hold>,
        settings: &Settings,
    ) -> hub::Result<()> {
        let now = hub.clock().now();
        let item = if msg.env.kind == STALL {
            let (key, repeat, state_backed) = stall_push.unwrap_or(("", false, false));
            let snap = if repeat {
                let s = stall::extract_fields(&msg.body, rows);
                let r = stall::persist_rows(hub, s.packed_rows.as_deref()).await?;
                Some((s, r))
            } else {
                None
            };
            let mut item = Item::new_stall(msg, repeat, state_backed, snap, settings, now);
            if let Some(reference) = &mut item.stall {
                reference.key = key.to_owned();
            }
            item
        } else {
            Item::new(msg, settings, now)
        };
        self.tell_item(hub, item, hold, now).await
    }

    async fn tell_item(
        &self,
        hub: &dyn Hub,
        mut item: Item,
        hold: Option<Hold>,
        now: Time,
    ) -> hub::Result<()> {
        if let Some(hold) = hold.as_ref().filter(|h| h.until > now) {
            item.next_at = Some(hold.until);
        }
        let name = item.name();
        let value = to_value(&item).expect("an item is JSON");
        let item = match hub.doc_create(&name, value).await {
            Ok(_) => Some(item),
            Err(HubError::Conflict { .. }) => {
                let doc = hub.doc_get(&name).await?;
                doc.and_then(|d| serde_json::from_value::<Item>(d.value).ok())
            }
            Err(e) => return Err(e),
        };
        if let Some(item) = item.filter(|i| i.state == ItemState::Unsent) {
            self.queue.add(&item, now, hold.as_ref());
        }
        Ok(())
    }

    /// Reconcile unsent stall reminders in `self.queue`: on a `watch` tick, verify every
    /// item against its OWN `StallRef` (state target, `named_ids`, and matching fields),
    /// falling back to `ledger.active` only for legacy items serialized without `target`;
    /// on a single non-urgent or suppressed fresh stall event, drop or retitle only that
    /// stall's pending reminders. Returns live non-deferred reminders
    /// (`stall_key -> (id, named_ids, due_now)`) so `on_watch_tick` avoids creating a
    /// duplicate item while only counting repeats that are actually due for an attempt now.
    async fn reconcile_reminders(
        &self,
        hub: &dyn Hub,
        scope: Reconcile<'_>,
        rules: &Value,
        rows: &[Row],
        settings: &Settings,
    ) -> hub::Result<BTreeMap<String, (String, Vec<String>, bool)>> {
        let now = hub.clock().now();
        let tick_ledger = match scope {
            Reconcile::Tick(_, ledger) => Some(ledger),
            _ => None,
        };
        let mut live_queued: BTreeMap<String, (String, Vec<String>, bool)> = BTreeMap::new();
        for name in self.queue.names() {
            loop {
                let Some(doc) = hub.doc_get(&name).await? else {
                    self.queue.remove(&name);
                    break;
                };
                let Ok(mut item) = serde_json::from_value::<Item>(doc.value) else {
                    break;
                };
                if item.state != ItemState::Unsent {
                    self.queue.remove(&name);
                    break;
                }
                let Some(s) = item.stall.as_ref() else {
                    break;
                };
                let (drop_it, defer_it, live_title, refresh) = match scope {
                    Reconcile::DropKey(k) => {
                        if s.key != k {
                            break;
                        }
                        (true, None, None, None)
                    }
                    Reconcile::RefreshKey {
                        key,
                        detail,
                        suffix,
                        obs_id,
                        obs_seq,
                        snap,
                        rows_ref,
                    } => {
                        if s.key != key {
                            break;
                        }
                        (
                            false,
                            None,
                            Some((detail.to_owned(), suffix.map(str::to_owned))),
                            Some((obs_id, obs_seq, snap, rows_ref)),
                        )
                    }
                    Reconcile::Tick(resolved, _) if resolved.contains(&s.key) => {
                        (true, None, None, None)
                    }
                    Reconcile::Tick(_, ledger) => {
                        let checked = stall::check_ref(hub, s, Some(ledger), rules).await?;
                        match checked {
                            stall::StateCheck::Resolved => (true, None, None, None),
                            stall::StateCheck::Active {
                                detail,
                                suffix,
                                live_fields,
                            } => {
                                let still =
                                    stall::is_ref_still_urgent(hub, s, rows, &live_fields).await?;
                                (
                                    !still,
                                    Some(false),
                                    still.then(|| detail.map(|d| (d, suffix))).flatten(),
                                    None,
                                )
                            }
                            stall::StateCheck::Uncertain => {
                                let empty = BTreeMap::new();
                                let still =
                                    stall::is_ref_still_urgent(hub, s, rows, &empty).await?;
                                (!still, Some(true), None, None)
                            }
                            stall::StateCheck::Unknown => {
                                let empty = BTreeMap::new();
                                let still =
                                    stall::is_ref_still_urgent(hub, s, rows, &empty).await?;
                                (!still, Some(false), None, None)
                            }
                        }
                    }
                };
                if drop_it {
                    item.state = ItemState::Dropped;
                    item.next_at = None;
                    let value = to_value(&item).expect("an item is JSON");
                    match hub.doc_update(&name, value, doc.revision).await {
                        Ok(_) => {
                            self.queue.remove(&name);
                            break;
                        }
                        Err(HubError::Conflict { .. }) => {}
                        Err(e) => return Err(e),
                    }
                } else {
                    if defer_it == Some(true) {
                        self.queue.set_deferred(&name, true);
                    }
                    let mut changed = false;
                    if let Some((detail, suffix)) = live_title {
                        let want = stall::reminder_title(
                            &detail,
                            suffix.as_deref(),
                            settings.tuning.title_chars as usize,
                        );
                        if item.title != want {
                            item.title = want;
                            changed = true;
                        }
                    }
                    if let Some((obs_id, obs_seq, snap, rows_ref)) = refresh
                        && let Some(s) = item.stall.as_mut()
                    {
                        // Refresh reconciliation evidence from the newer observation while
                        // preserving the reminder's original `event_id` / `event_seq` provenance.
                        let next_obs_id = Some(obs_id.to_owned());
                        let next_obs_seq = Some(obs_seq);
                        let next_rows_ref = rows_ref.map(str::to_owned);
                        if s.obs_event_id != next_obs_id
                            || s.obs_event_seq != next_obs_seq
                            || s.fields != snap.fields
                            || s.fields_complete != snap.complete
                            || s.rows_ref != next_rows_ref
                        {
                            s.obs_event_id = next_obs_id;
                            s.obs_event_seq = next_obs_seq;
                            s.fields = snap.fields.clone();
                            s.fields_complete = snap.complete;
                            s.rows_ref = next_rows_ref;
                            changed = true;
                        }
                    }
                    let record_live = |live: &mut BTreeMap<String, (String, Vec<String>, bool)>,
                                       item: &Item,
                                       due_now: bool| {
                        if let Some(s) = item.stall.as_ref() {
                            let named_ids = if s.target.is_none() {
                                tick_ledger
                                    .and_then(|l| l.active.get(&s.key))
                                    .map(|e| e.named_ids.clone())
                                    .unwrap_or_else(|| s.named_ids.clone())
                            } else {
                                s.named_ids.clone()
                            };
                            let entry = live
                                .entry(s.key.clone())
                                .or_insert_with(|| (item.id.clone(), named_ids.clone(), due_now));
                            if due_now && !entry.2 {
                                *entry = (item.id.clone(), named_ids, true);
                            }
                        }
                    };
                    if !changed {
                        if defer_it == Some(false)
                            && let Some(due_now) = self.queue.set_deferred_at(&name, false, now)
                        {
                            record_live(&mut live_queued, &item, due_now);
                        }
                        break;
                    }
                    let value = to_value(&item).expect("an item is JSON");
                    match hub.doc_update(&name, value, doc.revision).await {
                        Ok(_) => {
                            self.queue.retitle(&name, &item);
                            // Release deferral only after the refreshed item is persisted so
                            // `Sender::one` reads the updated title and measurements.
                            if defer_it == Some(false)
                                && let Some(due_now) = self.queue.set_deferred_at(&name, false, now)
                            {
                                record_live(&mut live_queued, &item, due_now);
                            }
                            break;
                        }
                        Err(HubError::Conflict { .. }) => {}
                        Err(e) => return Err(e),
                    }
                }
            }
        }
        Ok(live_queued)
    }

    /// On a `watch` tick, verify active urgent stalls against current `doc.state.*`, drop
    /// or retitle unsent reminders (including any whose stall was evicted from the ledger),
    /// and re-push state-confirmed stalls whose repeat wait elapsed and whose previous item
    /// is no longer held for the deputy.
    async fn on_watch_tick(&self, hub: &dyn Hub, msg: &Message) -> Handled {
        let now = hub.clock().now();
        let until = msg.body["not_after"].as_str().and_then(parse_stamp);
        if until.is_none_or(|until| now > until) {
            return Handled::Done;
        }
        let ledger = match stall::load(hub).await {
            Ok((ledger, _)) => ledger,
            Err(HubError::Invalid(why)) => {
                tracing::error!("{why}");
                return Handled::Done;
            }
            Err(e) => return Handled::Stuck(e.to_string()),
        };
        if ledger.seen_ticks.contains(&msg.env.id)
            || (ledger.active.is_empty() && self.queue.names().is_empty())
        {
            return Handled::Done;
        }
        let (doc, settings, _) = self.live.read_rules(hub).await;
        let (rules, rows) = match urgent_rows(doc) {
            Ok(read) => read,
            Err(why) => return Handled::Stuck(why),
        };
        let at = msg.accepted_at().unwrap_or(now);
        let mut due: Vec<(String, stall::ActiveStall, Option<String>, Option<String>)> = Vec::new();
        let mut resolved: BTreeSet<String> = BTreeSet::new();
        for (k, entry) in &ledger.active {
            match stall::check_state(hub, entry, &rules).await {
                Ok(stall::StateCheck::Resolved) => {
                    resolved.insert(k.clone());
                }
                Ok(stall::StateCheck::Active {
                    detail,
                    suffix,
                    live_fields,
                }) => {
                    match stall::is_still_urgent(hub, entry, &rows, &live_fields).await {
                        Ok(true) => {}
                        Ok(false) => {
                            resolved.insert(k.clone());
                            continue;
                        }
                        Err(e) => return Handled::Stuck(e.to_string()),
                    }
                    let name = format!("{PREFIX}{}", entry.last_item);
                    if !self.queue.is_held(&name, now) && at >= entry.next_push {
                        due.push((k.clone(), entry.clone(), detail, suffix));
                    }
                }
                Ok(stall::StateCheck::Uncertain) => {
                    // Evidence for this stall could not be read reliably: preserve its
                    // active alarm and defer re-pushing while other targets proceed.
                    match stall::is_still_urgent(hub, entry, &rows, &BTreeMap::new()).await {
                        Ok(true) => {}
                        Ok(false) => {
                            resolved.insert(k.clone());
                        }
                        Err(e) => return Handled::Stuck(e.to_string()),
                    }
                }
                Ok(stall::StateCheck::Unknown) => {
                    let still =
                        match stall::is_still_urgent(hub, entry, &rows, &BTreeMap::new()).await {
                            Ok(still) => still,
                            Err(e) => return Handled::Stuck(e.to_string()),
                        };
                    if !still || entry.is_quiet(at, &rules) {
                        resolved.insert(k.clone());
                    }
                }
                Err(e) => return Handled::Stuck(e.to_string()),
            }
        }
        let live_queued = match self
            .reconcile_reminders(
                hub,
                Reconcile::Tick(&resolved, &ledger),
                &rules,
                &rows,
                &settings,
            )
            .await
        {
            Ok(queued) => queued,
            Err(e) => return Handled::Stuck(e.to_string()),
        };
        if ledger.active.is_empty() {
            return Handled::Done;
        }
        let mut pushed: BTreeMap<String, String> = BTreeMap::new();
        for (key, entry, detail, suffix) in &due {
            if let Some((existing_id, queued_ids, due_now)) = live_queued.get(key)
                && queued_ids == &entry.named_ids
            {
                if *due_now {
                    pushed.insert(key.clone(), existing_id.clone());
                }
                continue;
            }
            let item = Item::stall_reminder(
                &msg.env.id,
                key,
                entry,
                detail.as_deref(),
                suffix.as_deref(),
                &settings,
                now,
            );
            let item_id = item.id.clone();
            if let Err(e) = self.tell_item(hub, item, None, now).await {
                return Handled::Stuck(e.to_string());
            }
            pushed.insert(key.clone(), item_id);
        }
        match stall::finish_tick(
            hub,
            &msg.env.id,
            at,
            &resolved,
            &pushed,
            &rules,
            &settings.tuning,
        )
        .await
        {
            Ok(()) => Handled::Done,
            Err(HubError::Invalid(why)) => {
                tracing::error!("{why}");
                Handled::Done
            }
            Err(e) => Handled::Stuck(e.to_string()),
        }
    }

    /// Only writes down the hour that a tick asks for: its gates can still run, and no
    /// urgent event waits for them.
    async fn tick_gate_speed(&self, hub: &dyn Hub, body: &Value) -> Handled {
        if self.live.effective(hub).await.gate_speed.is_empty() {
            return Handled::Done;
        }
        let due = body["due"].as_str().unwrap_or_default();
        match gate_speed::ask(hub, due).await {
            Ok(()) => {
                self.ticked.notify_one();
                Handled::Done
            }
            // The unit's own record is not readable. Health says so, and no other event waits.
            Err(HubError::Invalid(why)) => {
                tracing::error!("a gate-speed tick is passed over: {why}");
                Handled::Done
            }
            Err(e) => Handled::Stuck(e.to_string()),
        }
    }

    /// Send what waits for the deputy's answer, where `msg` is one: with its text above the
    /// event's own title and link. Any other message changes nothing, and what is not sent
    /// here goes at its time.
    async fn answered(&self, hub: &dyn Hub, rules: &Value, msg: &Message) -> hub::Result<()> {
        let Some((note, text)) = wake::answer(rules, msg) else {
            return Ok(());
        };
        for name in self.queue.held(note, hub.clock().now()) {
            loop {
                // Looked up again: its time can have come meanwhile.
                let now = hub.clock().now();
                if !self.queue.held(note, now).contains(&name) {
                    break;
                }
                let Some(doc) = hub.doc_get(&name).await? else {
                    break;
                };
                let Ok(mut item) = serde_json::from_value::<Item>(doc.value) else {
                    break;
                };
                if item.state != ItemState::Unsent {
                    break;
                }
                let Some(text) = item.above(text) else {
                    break;
                };
                item.said = Some(Said {
                    id: msg.env.id.clone(),
                    text,
                });
                item.wake = Some(note.to_owned());
                item.next_at = Some(now);
                let value = to_value(&item).expect("an item is JSON");
                match hub.doc_update(&name, value, doc.revision).await {
                    Ok(_) => {
                        self.queue.release(&name, now);
                        break;
                    }
                    Err(HubError::Conflict { .. }) => {}
                    Err(e) => return Err(e),
                }
            }
        }
        Ok(())
    }

    /// Drop queued unsent `ask` items selected by `drop_it` (withdrawn by the seat that
    /// asked, or answered by the owner) before a channel takes them (v2's `p1_retry`).
    async fn drop_questions(
        &self,
        hub: &dyn Hub,
        drop_it: impl Fn(&Asked) -> bool,
    ) -> hub::Result<()> {
        for name in self.queue.names() {
            loop {
                let Some(doc) = hub.doc_get(&name).await? else {
                    break;
                };
                let Ok(mut item) = serde_json::from_value::<Item>(doc.value) else {
                    break;
                };
                let of = item.source.as_ref().filter(|s| s.kind == QUESTION);
                let (ItemState::Unsent, Some(source)) = (item.state, of) else {
                    break;
                };
                let asked = item_asked(hub, &item, source).await?;
                if !asked.as_ref().is_some_and(&drop_it) {
                    break;
                }
                item.state = ItemState::Dropped;
                item.next_at = None;
                let value = to_value(&item).expect("an item is JSON");
                match hub.doc_update(&name, value, doc.revision).await {
                    Ok(_) => {
                        self.queue.bump_epoch();
                        self.queue.drop_entry(&name);
                        break;
                    }
                    Err(HubError::Conflict { .. }) => {}
                    Err(e) => return Err(e),
                }
            }
        }
        Ok(())
    }

    async fn on_digest_tick(&self, hub: &dyn Hub, msg: &Message) -> Handled {
        let (doc, s, _) = self.live.read_rules(hub).await;
        let rules = match doc {
            Ok(doc) => doc,
            Err(e) => return Handled::Stuck(e.to_string()),
        };
        let (q, w) = (&self.queue, self.waker.as_ref());
        let plan = match digest::prepare_tick(hub, msg, self.from, &s, q, w).await {
            Ok(plan) => plan,
            Err(e) => return Handled::Stuck(e.to_string()),
        };
        match plan {
            digest::TickPlan::Deferred => {
                self.waker.finish_hold(&msg.env.id);
                Handled::Done
            }
            digest::TickPlan::Done { has_item } => {
                self.waker.finish_hold(&msg.env.id);
                let Some(rules) = rules else {
                    return Handled::Done;
                };
                match self.waker.take(&rules, msg, has_item, false).await {
                    Ok(_) => Handled::Done,
                    Err(e) => Handled::Stuck(e.to_string()),
                }
            }
            digest::TickPlan::Create(prepared) => {
                let waits = rules.as_ref().is_some_and(|r| wake::may_wait(r, msg));
                if waits {
                    let rules = rules.as_ref().expect("waits needs rules");
                    let guard = self.waker.hold_lock.lock().await;
                    self.waker.defer_hold(&msg.env.id);
                    let hold = match self.waker.take(rules, msg, true, true).await {
                        Ok(hold) => hold,
                        Err(e) => return Handled::Stuck(e.to_string()),
                    };
                    let h = hold.as_ref();
                    let created = digest::create_tick(hub, msg, *prepared, &s, q, h).await;
                    if let Err(e) = created {
                        return Handled::Stuck(e.to_string());
                    }
                    self.waker.finish_hold(&msg.env.id);
                    drop(guard);
                    self.waker.stir.notify_one();
                    Handled::Done
                } else {
                    let created = digest::create_tick(hub, msg, *prepared, &s, q, None).await;
                    let has_item = match created {
                        Ok(has_item) => has_item,
                        Err(e) => return Handled::Stuck(e.to_string()),
                    };
                    self.waker.finish_hold(&msg.env.id);
                    let Some(rules) = rules else {
                        return Handled::Done;
                    };
                    match self.waker.take(&rules, msg, has_item, false).await {
                        Ok(_) => Handled::Done,
                        Err(e) => Handled::Stuck(e.to_string()),
                    }
                }
            }
        }
    }
}

#[async_trait]
impl Unit for Notify {
    async fn checks(&self, ctx: &Ctx) -> Vec<Check> {
        let mut checks = self.live.checks();
        let (doc, settings, bad) = self.live.read_rules(ctx.hub.as_ref()).await;
        checks.push(match urgent_rows(doc) {
            Err(why) => Check::warn("urgent", why, "see hgl-ai rules show"),
            Ok((_, rows)) => {
                let (read, not): (Vec<_>, Vec<_>) =
                    rows.into_iter().map(|r| r.event).partition(|k| reads(k));
                let mut detail = format!(
                    "sent at once, unless a row of wakes lets it wait: each release, each \
                     move, wait and end of a wait of a standing role, and by the rules: {}",
                    list(read)
                );
                if !not.is_empty() {
                    detail += &format!("; not read by this version: {}", list(not));
                }
                Check::ok("urgent", detail)
            }
        });
        checks.push(self.queue.check(ctx.hub.clock().now()));
        checks.push(self.waker.check(reads).await);
        checks.push(digest::check(ctx.hub.as_ref()).await);
        checks.push(stall::check(ctx.hub.as_ref()).await);
        checks.push(Live::operating_check(&settings, bad.as_deref()));
        checks.extend(gate_speed::check(ctx.hub.as_ref(), &settings).await);
        checks
    }

    async fn handle(&self, ctx: &Ctx, msg: &Message) -> Handled {
        let kind = msg.env.kind.as_str();
        let Some((id, v)) = contract(kind, msg.env.v) else {
            return Handled::Refused(format!("{kind} is not read here"));
        };
        if msg.env.v != v || !schema::accepts(&id, &msg.body) {
            return Handled::Refused(format!("not {id}"));
        }
        if kind == STALL
            && let Err(why) = stall::reader_check(msg)
        {
            return Handled::Refused(format!("not {id}: {why}"));
        }
        if kind == LANDED && digest::has_zero_head(msg) {
            return Handled::Refused("the head is no commit".into());
        }
        if kind == TICK && msg.env.sender != "scheduler" {
            return Handled::Refused("another unit sent a tick".into());
        }
        if kind == ANSWER && msg.env.sender != "owner" {
            return Handled::Refused("another unit sent an answer".into());
        }
        let hub = ctx.hub.as_ref();
        if kind == QUESTION
            && msg.body["type"] == "withdraw"
            && let Some(by) = Asked::of(msg)
        {
            if let Err(e) = self.drop_questions(hub, |asked| asked == &by).await {
                return Handled::Stuck(e.to_string());
            }
            let (s, q, w) = (
                self.live.effective(hub).await,
                &self.queue,
                self.waker.as_ref(),
            );
            if let Err(e) = digest::prune_pending(hub, self.from, &s, q, w).await {
                return Handled::Stuck(e.to_string());
            }
        }
        if kind == ANSWER
            && let Some(thread) = msg.body["id"].as_str()
        {
            if let Err(e) = self.drop_questions(hub, |asked| asked.ask == thread).await {
                return Handled::Stuck(e.to_string());
            }
            let (s, q, w) = (
                self.live.effective(hub).await,
                &self.queue,
                self.waker.as_ref(),
            );
            if let Err(e) = digest::prune_pending(hub, self.from, &s, q, w).await {
                return Handled::Stuck(e.to_string());
            }
        }
        if msg.accepted_at().is_some_and(|at| at < self.from) {
            return Handled::Done;
        }
        if kind == TICK {
            let handled = match msg.body["schedule"].as_str() {
                Some(digest::SCHEDULE) => return self.on_digest_tick(hub, msg).await,
                Some(gate_speed::SCHEDULE) => self.tick_gate_speed(hub, &msg.body).await,
                Some(stall::WATCH_SCHEDULE) => self.on_watch_tick(hub, msg).await,
                _ => Handled::Done,
            };
            if handled != Handled::Done {
                return handled;
            }
        }
        // Told whatever the rows are: every release (hgl-ai#4341), and every move, wait and
        // end of a wait of a standing role (hgl-ai#7268).
        let always = matches!(kind, RELEASE | PLACE);
        let (doc, settings, _) = self.live.read_rules(hub).await;
        let (rules, rows) = match urgent_rows(doc) {
            Ok(read) => read,
            // Only whether it wakes the deputy is not known.
            Err(why) if always => {
                tracing::warn!("{kind} is not counted as a wake: {why}");
                return match self.tell_with(hub, msg, None, &[], None, &settings).await {
                    Ok(()) => Handled::Done,
                    Err(e) => Handled::Stuck(e.to_string()),
                };
            }
            // Not known to be urgent or not, so it waits for the rules.
            Err(why) => return Handled::Stuck(why),
        };
        if let Err(e) = self.answered(hub, &rules, msg).await {
            return Handled::Stuck(e.to_string());
        }
        let urgent = rows.iter().any(|r| r.matches(kind, &msg.body));
        let (item, repeat, state_backed, stall_record) = if kind == STALL {
            let at = msg.accepted_at().unwrap_or_else(|| hub.clock().now());
            match stall::decide(hub, msg, urgent, at, &rules).await {
                Ok((stall::Decision::Duplicate, _)) => return Handled::Done,
                Ok((stall::Decision::Suppress, key)) => (false, false, false, Some((at, key))),
                Ok((
                    stall::Decision::Push {
                        repeat,
                        state_backed,
                    },
                    key,
                )) => (true, repeat, state_backed, Some((at, key))),
                Err(HubError::Invalid(why)) => {
                    tracing::error!("{why}");
                    (urgent, false, false, None)
                }
                Err(e) => return Handled::Stuck(e.to_string()),
            }
        } else {
            (
                always || (urgent && !wake::is_for_thread(msg)),
                false,
                false,
                None,
            )
        };
        let stall_push = stall_record
            .as_ref()
            .map(|(_, observation)| (observation.key.as_str(), repeat, state_backed));
        if let Some((_, observation)) = &stall_record
            && let Some(superseded) = observation.superseded.as_deref()
            && let Err(e) = self
                .reconcile_reminders(
                    hub,
                    Reconcile::DropKey(superseded),
                    &rules,
                    &rows,
                    &settings,
                )
                .await
        {
            return Handled::Stuck(e.to_string());
        }
        let waits = item && wake::may_wait(&rules, msg);
        // The owner first: a wake holds nothing back, unless a row at `instead` says so.
        if item
            && !waits
            && let Err(e) = self
                .tell_with(hub, msg, stall_push, &rows, None, &settings)
                .await
        {
            return Handled::Stuck(e.to_string());
        }
        // An event that comes again can have its item, which may be out: it is not held anew.
        let held = match waits {
            true => hub.doc_get(&format!("{PREFIX}{}", msg.env.id)).await,
            false => Ok(None),
        };
        let fresh = match held {
            Ok(item) => waits && item.is_none(),
            Err(e) => return Handled::Stuck(e.to_string()),
        };
        let taken = self.waker.take(&rules, msg, item, fresh).await;
        let mut applied_hold = None;
        if waits {
            // Where the wait could not be recorded, it goes at once.
            let hold = taken.as_ref().ok().cloned().flatten();
            applied_hold = hold.clone();
            if let Err(e) = self
                .tell_with(hub, msg, stall_push, &rows, hold, &settings)
                .await
            {
                return Handled::Stuck(e.to_string());
            }
            // Its note can be out already, and only now is there an item to name it.
            self.waker.stir.notify_one();
        }
        if let Err(e) = taken {
            return Handled::Stuck(e.to_string());
        }
        if let Some((at, observation)) = stall_record {
            let key = &observation.key;
            let pushed = item;
            // Reconcile pending reminders BEFORE committing `seen_events` / ledger removal
            // so a failed reminder update retries cleanly instead of being skipped as Duplicate.
            if !urgent {
                if let Err(e) = self
                    .reconcile_reminders(hub, Reconcile::DropKey(key), &rules, &rows, &settings)
                    .await
                {
                    return Handled::Stuck(e.to_string());
                }
            } else if !pushed && !stall::state_target(&msg.body).is_gate() {
                let summary = stall::summary_for(msg, settings.tuning.title_chars as usize);
                let suffix = stall::suffix_for(&msg.body);
                let snap = stall::extract_fields(&msg.body, &rows);
                let rows_ref = match stall::persist_rows(hub, snap.packed_rows.as_deref()).await {
                    Ok(r) => r,
                    Err(e) => return Handled::Stuck(e.to_string()),
                };
                let scope = Reconcile::RefreshKey {
                    key,
                    detail: &summary,
                    suffix: suffix.as_deref(),
                    obs_id: &msg.env.id,
                    obs_seq: msg.place.seq,
                    snap: &snap,
                    rows_ref: rows_ref.as_deref(),
                };
                if let Err(e) = self
                    .reconcile_reminders(hub, scope, &rules, &rows, &settings)
                    .await
                {
                    return Handled::Stuck(e.to_string());
                }
            }
            let input = stall::RecordInput {
                msg,
                key,
                superseded: observation.superseded.as_deref(),
                urgent,
                pushed,
                repeat,
                at,
                hold: applied_hold.as_ref(),
                rules: &rules,
                rows: &rows,
                tuning: &settings.tuning,
            };
            match stall::record(hub, input).await {
                Ok(()) => {}
                Err(HubError::Invalid(why)) => tracing::error!("{why}"),
                Err(e) => return Handled::Stuck(e.to_string()),
            }
            if pushed && msg.body["kind"] == stall::HUB_STORE {
                self.queue.bump_epoch();
                let (q, w) = (&self.queue, self.waker.as_ref());
                if let Err(e) = digest::prune_pending(hub, self.from, &settings, q, w).await {
                    tracing::warn!("pruning pending digest after hub_store: {e}");
                }
            }
        }
        Handled::Done
    }
}

#[derive(Clone, Copy)]
enum Reconcile<'a> {
    Tick(&'a BTreeSet<String>, &'a stall::Ledger),
    DropKey(&'a str),
    RefreshKey {
        key: &'a str,
        detail: &'a str,
        suffix: Option<&'a str>,
        obs_id: &'a str,
        obs_seq: u64,
        snap: &'a stall::FieldSnapshot,
        rows_ref: Option<&'a str>,
    },
}

fn list(mut kinds: Vec<String>) -> String {
    kinds.sort();
    kinds.dedup();
    match kinds.is_empty() {
        true => "none".into(),
        false => kinds.join(", "),
    }
}
