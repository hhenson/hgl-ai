//! The service: each release, and each event that a row of the rules makes urgent, becomes one
//! `doc.notifier.item.<id>`, written before the event is acknowledged, which the
//! [`Sender`] delivers. The [`Waker`] then counts it where a row of `wakes` names it. One
//! that waits for the deputy is counted first, and its item has the end of the wait as the
//! time of its first attempt: that it goes out rests on nothing that comes later.

use std::sync::Arc;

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
    item::{Asked, Item, ItemState, PREFIX, QUESTION, Row, Said, item_asked},
    release, report, schema,
    sender::{Channels, Queue, Sender},
    settings::{Live, Settings, Tuning},
    wake::{self, Hold, Waker},
};

const DECISION: &str = "evt.coordinator.decision";
const ROLLED_BACK: &str = "evt.deploy.rolled_back";
const REPORT: &str = "evt.receiver.report";
const FAULT: &str = "evt.builder.fault";
const RELEASE: &str = release::KIND;
const STOPPED: &str = "evt.release.stopped";
const TICK: &str = digest::TICK;
const LANDED: &str = digest::LANDED;
pub(crate) const ANSWER: &str = "evt.owner.answer";
pub(crate) const OVERRIDES: &str = "evt.*.override";
const READ: [&str; 11] = [
    DECISION,
    QUESTION,
    ROLLED_BACK,
    REPORT,
    FAULT,
    RELEASE,
    STOPPED,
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
pub(crate) fn contract(kind: &str) -> Option<(String, u32)> {
    match kind {
        DECISION => Some((format!("{kind}.v2"), 2)),
        QUESTION | ROLLED_BACK | REPORT | FAULT | RELEASE | STOPPED | TICK | LANDED | ANSWER => {
            Some((format!("{kind}.v1"), 1))
        }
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
    let settings = live.refresh();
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
/// `restore_disk`), and delete the records of items that are long over.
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
    for name in hub.doc_keys(PREFIX).await? {
        let Some(doc) = hub.doc_get(&name).await? else {
            continue;
        };
        let item: Item = match serde_json::from_value(doc.value) {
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
                queue.add(&item, now, holds.get(&item.id));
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
    Ok(())
}

/// The rules, and their `urgent` rows.
async fn urgent_rows(hub: &dyn Hub) -> Result<(Value, Vec<Row>), String> {
    let doc = hub.doc_get(RULES).await.map_err(|e| e.to_string())?;
    let doc = doc.ok_or_else(|| format!("{RULES} is not there"))?;
    let rows = crate::item::rows(&doc.value)?;
    Ok((doc.value, rows))
}

impl Notify {
    /// Record the item and hand it to the sender. An event that comes again finds its
    /// item, and one that is not delivered is still tried. With `hold` the first attempt is
    /// at its end, unless the deputy answers before.
    async fn tell(&self, hub: &dyn Hub, msg: &Message, hold: Option<Hold>) -> hub::Result<()> {
        let now = hub.clock().now();
        let mut item = Item::new(msg, &self.live.refresh(), now);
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

    /// Only writes down the hour that a tick asks for: its gates can still run, and no
    /// urgent event waits for them.
    async fn tick(&self, hub: &dyn Hub, body: &Value) -> Handled {
        if body["schedule"] != gate_speed::SCHEDULE || self.live.refresh().gate_speed.is_empty() {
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
        let rules = match hub.doc_get(RULES).await {
            Ok(doc) => doc.map(|d| d.value),
            Err(e) => return Handled::Stuck(e.to_string()),
        };
        let s = self.live.refresh();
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
            digest::TickPlan::Create { after, summary } => {
                let waits = rules.as_ref().is_some_and(|r| wake::may_wait(r, msg));
                if waits {
                    let rules = rules.as_ref().expect("waits needs rules");
                    let guard = self.waker.hold_lock.lock().await;
                    self.waker.defer_hold(&msg.env.id);
                    let taken = self.waker.take(rules, msg, true, true).await;
                    let hold = taken.as_ref().ok().cloned().flatten();
                    let h = hold.as_ref();
                    let created = digest::create_tick(hub, msg, after, summary, &s, q, h).await;
                    if let Err(e) = created {
                        return Handled::Stuck(e.to_string());
                    }
                    self.waker.finish_hold(&msg.env.id);
                    drop(guard);
                    self.waker.stir.notify_one();
                    match taken {
                        Ok(_) => Handled::Done,
                        Err(e) => Handled::Stuck(e.to_string()),
                    }
                } else {
                    let created = digest::create_tick(hub, msg, after, summary, &s, q, None).await;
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
        checks.push(match urgent_rows(ctx.hub.as_ref()).await {
            Err(why) => Check::warn("urgent", why, "see hgl-ai rules show"),
            Ok((_, rows)) => {
                let (read, not): (Vec<_>, Vec<_>) =
                    rows.into_iter().map(|r| r.event).partition(|k| reads(k));
                let mut detail = format!(
                    "sent at once, unless a row of wakes lets it wait: each release, and by \
                     the rules: {}",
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
        checks.extend(gate_speed::check(ctx.hub.as_ref(), &self.live.refresh()).await);
        checks
    }

    async fn handle(&self, ctx: &Ctx, msg: &Message) -> Handled {
        let kind = msg.env.kind.as_str();
        let Some((id, v)) = contract(kind) else {
            return Handled::Refused(format!("{kind} is not read here"));
        };
        if msg.env.v != v || !schema::accepts(&id, &msg.body) {
            return Handled::Refused(format!("not {id}"));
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
            let (s, q, w) = (self.live.refresh(), &self.queue, self.waker.as_ref());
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
            let (s, q, w) = (self.live.refresh(), &self.queue, self.waker.as_ref());
            if let Err(e) = digest::prune_pending(hub, self.from, &s, q, w).await {
                return Handled::Stuck(e.to_string());
            }
        }
        if msg.accepted_at().is_some_and(|at| at < self.from) {
            return Handled::Done;
        }
        if kind == TICK && msg.body["schedule"] == digest::SCHEDULE {
            return self.on_digest_tick(hub, msg).await;
        }
        if kind == TICK && msg.body["schedule"] == gate_speed::SCHEDULE {
            let handled = self.tick(hub, &msg.body).await;
            if handled != Handled::Done {
                return handled;
            }
        }
        // The owner is told of every release (hgl-ai#4341), whatever the rows are.
        let release = kind == RELEASE;
        let (rules, rows) = match urgent_rows(hub).await {
            Ok(read) => read,
            // Only whether it wakes the deputy is not known.
            Err(why) if release => {
                tracing::warn!("a release is not counted as a wake: {why}");
                return match self.tell(hub, msg, None).await {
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
        let item = release || (urgent && !wake::is_for_thread(msg));
        let waits = item && wake::may_wait(&rules, msg);
        // The owner first: a wake holds nothing back, unless a row at `instead` says so.
        if item
            && !waits
            && let Err(e) = self.tell(hub, msg, None).await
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
        if waits {
            // Where the wait could not be recorded, it goes at once.
            let hold = taken.as_ref().ok().cloned().flatten();
            if let Err(e) = self.tell(hub, msg, hold).await {
                return Handled::Stuck(e.to_string());
            }
            // Its note can be out already, and only now is there an item to name it.
            self.waker.stir.notify_one();
        }
        match taken {
            Ok(_) => Handled::Done,
            Err(e) => Handled::Stuck(e.to_string()),
        }
    }
}

fn list(mut kinds: Vec<String>) -> String {
    kinds.sort();
    kinds.dedup();
    match kinds.is_empty() {
        true => "none".into(),
        false => kinds.join(", "),
    }
}
