//! What is not delivered, and the one task that delivers it: at once, and again with a
//! doubling wait until a channel takes it (v2's `send_disk`, `p1_retry`, `disk_retry` and
//! `p1_loop`, `crates/console/src/service.rs`). There is one sender, so no item is in two
//! attempts, and one writer of what an attempt gave.

use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
};

use async_trait::async_trait;
use hgl_ai_kit::{Check, Hub, HubError, Time};
use serde_json::to_value;

use crate::{
    digest::{self, DigestSend},
    gate_speed::Speed,
    item::{Failed, Item, ItemState, QUESTION, Said, item_asked, question_resolved},
    notify::{self, Notification, Notifier, Priority},
    settings::{Live, Settings},
    stall,
    wake::{Hold, Waker},
};

/// A document of an item that waits for a channel.
#[derive(Clone, Debug)]
struct Entry {
    /// Its event's place: the order of the first attempts.
    seq: u64,
    question_through: u64,
    next_at: Time,
    /// Attempts since this process started.
    tried: u32,
    title: String,
    why: String,
    /// The `wake` note whose answer it waits for, up to `next_at`.
    held: Option<String>,
    /// Deferred while backing `doc.state.*` evidence is unreadable or invalid; skipped by
    /// `due`/`next` until a later `watch` tick reconciles readable state.
    deferred: bool,
    /// The channel that took it, until the document says so.
    took: Option<Took>,
}

impl Entry {
    fn waits(&self, now: Time) -> bool {
        self.held.is_some() && self.next_at > now
    }

    /// Already-accepted notifications stay eligible for durable `sent` settlement even if
    /// state reads later become uncertain.
    fn is_deferred(&self) -> bool {
        self.deferred && self.took.is_none()
    }
}

/// What a channel took: when, what it sent, and the deputy's message where it went with it.
#[derive(Clone, Debug)]
struct Took {
    channel: &'static str,
    at: Time,
    title: String,
    priority: Priority,
    link: String,
    said: Option<Said>,
    digest: Option<digest::DigestItem>,
}

/// The items that no channel has taken yet, by the names of their documents.
#[derive(Default)]
pub struct Queue {
    pub(crate) digest_scan: tokio::sync::Mutex<Option<digest::Progress>>,
    entries: Mutex<BTreeMap<String, Entry>>,
    wake: tokio::sync::Notify,
    /// Monotonic counter bumped whenever a concurrent handler drops a standalone question or
    /// persists a digest prune/drop so `Sender::one` reloads before `channels.send` starts.
    epoch: AtomicU64,
}

impl Queue {
    fn entries(&self) -> MutexGuard<'_, BTreeMap<String, Entry>> {
        self.entries.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Take an unsent item in, once, and wake the sender. It waits for the deputy where its
    /// first attempt is still to come at the end of `hold`.
    pub fn add(&self, item: &Item, now: Time, hold: Option<&Hold>) {
        self.add_with_deferred(item, now, hold, false);
    }

    /// Take an unsent item in, optionally marking it deferred until readable state clears
    /// uncertainty on a later `watch` tick.
    pub(crate) fn add_with_deferred(
        &self,
        item: &Item,
        now: Time,
        hold: Option<&Hold>,
        deferred: bool,
    ) {
        let hold = hold.filter(|h| item.untried(h.until));
        let seq = item
            .source
            .as_ref()
            .and_then(|s| s.seq)
            .or_else(|| item.stall.as_ref().and_then(|s| s.event_seq))
            .unwrap_or(0);
        self.entries().entry(item.name()).or_insert_with(|| Entry {
            seq,
            question_through: seq,
            next_at: item.next_at.unwrap_or(now),
            tried: 0,
            title: item.notification().headline().to_owned(),
            why: String::new(),
            held: hold.map(|h| h.note.clone()),
            deferred,
            took: None,
        });
        if !deferred {
            self.wake.notify_one();
        }
    }

    /// Mark or clear uncertain-state deferral on a queued item, waking the sender when
    /// cleared so a due retry can proceed immediately. Already-accepted entries stay
    /// eligible for settlement independently of state-read deferral.
    pub(crate) fn set_deferred(&self, name: &str, deferred: bool) {
        let mut entries = self.entries();
        if let Some(e) = entries.get_mut(name) {
            let next = deferred && e.took.is_none();
            if e.deferred != next {
                e.deferred = next;
                if !next {
                    self.wake.notify_one();
                }
            }
        }
    }

    /// Like [`Self::set_deferred`], also returning whether the queued entry is non-deferred
    /// and due at `now` (`None` if no longer queued).
    pub(crate) fn set_deferred_at(&self, name: &str, deferred: bool, now: Time) -> Option<bool> {
        let mut entries = self.entries();
        let e = entries.get_mut(name)?;
        let next = deferred && e.took.is_none();
        if e.deferred != next {
            e.deferred = next;
            if !next {
                self.wake.notify_one();
            }
        }
        Some(!e.is_deferred() && e.next_at <= now)
    }

    pub fn remove(&self, name: &str) {
        self.entries().remove(name);
    }

    pub fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::SeqCst)
    }

    pub fn bump_epoch(&self) {
        self.epoch.fetch_add(1, Ordering::SeqCst);
    }

    /// Remove a queued item only if no channel has already taken it in this process.
    /// Preserves an in-flight `Took` entry so a hub error writing `sent` still retries.
    pub fn drop_entry(&self, name: &str) {
        let mut entries = self.entries();
        if entries.get(name).is_some_and(|e| e.took.is_none()) {
            entries.remove(name);
        }
    }

    /// Record that a channel took `name`, re-inserting the entry if a concurrent `drop_entry`
    /// removed it while `channels.send` was in flight so a failed `sent` write still retries.
    fn record_took(&self, name: &str, entry: &Entry, took: Took) {
        let mut entries = self.entries();
        let e = entries
            .entry(name.to_owned())
            .or_insert_with(|| entry.clone());
        e.took = Some(took);
        e.held = None;
        e.deferred = false;
    }

    /// Whether an accepted digest still awaiting durable recording already delivered `told`.
    fn took_hub_store(&self, told: &str) -> bool {
        self.entries().values().any(|e| {
            e.took
                .as_ref()
                .and_then(|t| t.digest.as_ref())
                .is_some_and(|meta| meta.delivered_hub_store(told))
        })
    }

    /// Update the cached headline of an unsent item whose live title was reconciled.
    pub(crate) fn retitle(&self, name: &str, item: &Item) {
        let headline = item.notification().headline().to_owned();
        self.change(name, |e| e.title = headline);
    }
    pub fn names(&self) -> Vec<String> {
        self.entries().keys().cloned().collect()
    }

    /// The items that still wait for an answer to the `wake` note `note`.
    pub(crate) fn held(&self, note: &str, now: Time) -> Vec<String> {
        let entries = self.entries();
        let of = |e: &Entry| e.held.as_deref() == Some(note) && e.waits(now);
        let held = entries.iter().filter(|(_, e)| of(e));
        held.map(|(name, _)| name.clone()).collect()
    }

    /// Whether the item `name` still waits for the deputy's answer.
    pub(crate) fn is_held(&self, name: &str, now: Time) -> bool {
        self.entries().get(name).is_some_and(|e| e.waits(now))
    }

    /// The deputy has answered: it waits no longer.
    pub(crate) fn release(&self, name: &str, now: Time) {
        self.change(name, |e| (e.held, e.next_at) = (None, now));
        self.wake.notify_one();
    }

    /// The item to try now. One that failed less often goes first, so a new one waits for
    /// one attempt at most, however many others are due.
    fn due(&self, now: Time) -> Option<(String, Entry)> {
        self.entries()
            .iter()
            .filter(|(_, e)| !e.is_deferred() && e.next_at <= now)
            .min_by_key(|(_, e)| (e.tried, e.seq))
            .map(|(name, e)| (name.clone(), e.clone()))
    }

    fn next(&self) -> Option<Time> {
        self.entries()
            .values()
            .filter(|e| !e.is_deferred())
            .map(|e| e.next_at)
            .min()
    }

    fn change(&self, name: &str, f: impl FnOnce(&mut Entry)) {
        if let Some(e) = self.entries().get_mut(name) {
            f(e);
        }
    }

    /// Try them now, as new ones: the channels have changed. What waits for the deputy
    /// waits for no channel.
    fn hurry(&self, now: Time) {
        for e in self
            .entries()
            .values_mut()
            .filter(|e| !e.waits(now) && !e.is_deferred())
        {
            (e.next_at, e.tried) = (now, 0);
        }
    }

    /// What v2's console showed while a notification was undelivered.
    pub fn check(&self, now: Time) -> Check {
        // The sender reads the settings again too: new channels are used at once.
        self.wake.notify_one();
        let entries = self.entries();
        let waiting = entries.values().filter(|e| e.took.is_none());
        let (held, waiting): (Vec<_>, Vec<_>) = waiting.partition(|e| e.waits(now));
        let held = match held.len() {
            0 => String::new(),
            n => format!("; {n} held for the deputy's message"),
        };
        let Some(oldest) = waiting.iter().min_by_key(|e| e.seq) else {
            return Check::ok("delivery", format!("no item waits{held}"));
        };
        Check::warn(
            "delivery",
            format!(
                "{} not delivered yet and tried again; the oldest: {} ({}){held}",
                waiting.len(),
                oldest.title,
                match oldest.why.as_str() {
                    "" => "not tried yet",
                    why => why,
                }
            ),
            "mend the channels of [[notifier.notify]]; see doc.notifier.item.*",
        )
    }
}

/// The channels, as [`Notifier`] has them.
#[async_trait]
pub trait Deliver: Send + Sync {
    async fn send(&self, n: &Notification) -> Result<&'static str, notify::Error>;
}

#[async_trait]
impl Deliver for Notifier {
    async fn send(&self, n: &Notification) -> Result<&'static str, notify::Error> {
        Notifier::send(self, n).await
    }
}

pub type Channels = Box<dyn Fn(&Settings) -> Result<Box<dyn Deliver>, notify::Error> + Send + Sync>;

/// The channels of the settings in force.
pub fn channels() -> Channels {
    Box::new(|s| {
        let notifier = Notifier::new(s.notify.clone(), s.tuning.attempt())?;
        Ok(Box::new(notifier))
    })
}

pub struct Sender {
    pub(crate) hub: Arc<dyn Hub>,
    pub(crate) live: Arc<Live>,
    pub(crate) queue: Arc<Queue>,
    pub(crate) channels: Channels,
    pub(crate) waker: Arc<Waker>,
    pub(crate) from: Time,
    pub(crate) speed: Speed,
}

impl Sender {
    /// Deliver what waits, send the wakes and report the speed of the gates, for as long as
    /// the service runs. None waits for another.
    pub async fn run(self) {
        tokio::join!(self.deliver(), self.waker.run(), self.speed.run());
    }

    async fn deliver(&self) {
        let clock = self.hub.clock();
        let mut settings = self.live.effective(self.hub.as_ref()).await;
        let mut channels = (self.channels)(&settings);
        loop {
            let now = self.live.effective(self.hub.as_ref()).await;
            // A client that could not be built is tried again too.
            if now != settings || channels.is_err() {
                channels = (self.channels)(&now);
                if now.notify != settings.notify {
                    self.queue.hurry(clock.now());
                }
                settings = now;
            }
            if let Some((name, entry)) = self.queue.due(clock.now()) {
                if let Err(e) = self.one(&name, entry, &channels, &settings).await {
                    tracing::warn!(item = name, "the hub, for an item: {e}; tried again");
                    let wait = settings.tuning.backoff(1);
                    let at = clock.now() + wait;
                    self.queue.change(&name, |e| e.next_at = at);
                }
                continue;
            }
            let next = self.queue.next();
            let due = async {
                match next {
                    Some(at) => clock.until(at).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                () = self.queue.wake.notified() => {}
                () = due => {}
            }
        }
    }

    async fn settle_digest(&self, item: &Item, settings: &Settings) -> Result<(), HubError> {
        if let Some(meta) = item.digest.as_ref() {
            let (hub, q, w) = (self.hub.as_ref(), &self.queue, &self.waker);
            let (after, seq, from) = (meta.after, meta.through, self.from);
            digest::settle(hub, item, (after, seq), from, settings, q, w).await?;
        }
        Ok(())
    }

    async fn one(
        &self,
        name: &str,
        entry: Entry,
        channels: &Result<Box<dyn Deliver>, notify::Error>,
        settings: &Settings,
    ) -> Result<(), HubError> {
        let mut took = entry.took.clone();
        let mut checked = entry.question_through;
        // Its time is over: from here on no message of the deputy joins it.
        self.queue.change(name, |e| e.held = None);
        loop {
            let epoch = self.queue.epoch();
            let Some(mut doc) = self.hub.doc_get(name).await? else {
                self.queue.remove(name);
                return Ok(());
            };
            let mut item: Item = match serde_json::from_value(doc.value) {
                Ok(item) => item,
                Err(e) => {
                    tracing::error!(item = name, "not an item, left as it is: {e}");
                    self.queue.remove(name);
                    return Ok(());
                }
            };
            if took.is_none() {
                if item.state != ItemState::Unsent {
                    if matches!(item.state, ItemState::Sent | ItemState::Dropped) {
                        self.settle_digest(&item, settings).await?;
                    }
                    self.queue.remove(name);
                    return Ok(());
                }
                let drop_it =
                    if let Some(source) = item.source.as_ref().filter(|s| s.kind == QUESTION) {
                        let asked = item_asked(self.hub.as_ref(), &item, source).await?;
                        if let Some(asked) = asked {
                            let result = question_resolved(
                                self.hub.as_ref(),
                                &asked,
                                &mut checked,
                                settings.tuning.batch(),
                            )
                            .await;
                            self.queue.change(name, |e| e.question_through = checked);
                            result?
                        } else {
                            false
                        }
                    } else if let Some(told) = item.hub_store_told.as_deref() {
                        self.queue.took_hub_store(told)
                            || stall::delivered_by_other(self.hub.as_ref(), told, &item.id).await?
                    } else {
                        false
                    };
                if drop_it {
                    item.state = ItemState::Dropped;
                    item.next_at = None;
                    let value = to_value(&item).expect("an item is JSON");
                    match self.hub.doc_update(name, value, doc.revision).await {
                        Ok(_) => {
                            self.queue.remove(name);
                            return Ok(());
                        }
                        Err(HubError::Conflict { .. }) => continue,
                        Err(e) => return Err(e),
                    }
                }
                if item.digest.is_some() {
                    let hub = self.hub.as_ref();
                    let prep = digest::prepare_send(hub, &mut item, self.from, settings).await?;
                    match prep {
                        DigestSend::Send => {
                            let Some(now_doc) = self.hub.doc_get(name).await? else {
                                self.queue.remove(name);
                                return Ok(());
                            };
                            if now_doc.revision != doc.revision {
                                continue;
                            }
                        }
                        DigestSend::Updated(swap) => {
                            let value = to_value(&item).expect("an item is JSON");
                            match self.hub.doc_update(name, value, doc.revision).await {
                                Ok(rev) => {
                                    swap.finish(hub, &item.id, true).await;
                                    doc.revision = rev;
                                }
                                Err(HubError::Conflict { .. }) => {
                                    swap.finish(hub, &item.id, false).await;
                                    continue;
                                }
                                // Uncertain outcome (e.g. write timeout): keep new shards until
                                // settlement or startup `restore` reconciles references.
                                Err(e) => return Err(e),
                            }
                        }
                        DigestSend::Drop => {
                            item.state = ItemState::Dropped;
                            item.next_at = None;
                            let value = to_value(&item).expect("an item is JSON");
                            match self.hub.doc_update(name, value, doc.revision).await {
                                Ok(_) => {
                                    self.settle_digest(&item, settings).await?;
                                    self.queue.remove(name);
                                    return Ok(());
                                }
                                Err(HubError::Conflict { .. }) => continue,
                                Err(e) => return Err(e),
                            }
                        }
                    }
                }
                if let Some(s) = item.stall.as_ref() {
                    let (rules_doc, _, _) = self.live.read_rules(self.hub.as_ref()).await;
                    let rules_doc = rules_doc.ok().flatten();
                    let urgent = rules_doc.as_deref().and_then(|r| crate::item::rows(r).ok());
                    let rules = rules_doc.as_deref().unwrap_or(&serde_json::Value::Null);
                    let ledger = if s.target.is_none() {
                        match stall::load(self.hub.as_ref()).await {
                            Ok((ledger, _)) => Some(ledger),
                            Err(HubError::Invalid(why)) => {
                                tracing::warn!(item = name, "could not read stall ledger: {why}");
                                self.queue.set_deferred(name, true);
                                return Ok(());
                            }
                            Err(e) => return Err(e),
                        }
                    } else {
                        None
                    };
                    match stall::check_ref(self.hub.as_ref(), s, ledger.as_ref(), rules).await? {
                        stall::StateCheck::Resolved => {
                            item.state = ItemState::Dropped;
                            item.next_at = None;
                            let value = to_value(&item).expect("an item is JSON");
                            match self.hub.doc_update(name, value, doc.revision).await {
                                Ok(_) => {
                                    self.queue.remove(name);
                                    return Ok(());
                                }
                                Err(HubError::Conflict { .. }) => continue,
                                Err(e) => return Err(e),
                            }
                        }
                        stall::StateCheck::Uncertain => {
                            self.queue.set_deferred(name, true);
                            return Ok(());
                        }
                        stall::StateCheck::Active {
                            detail,
                            suffix,
                            live_fields,
                        } => {
                            if let Some(rows) = &urgent
                                && !stall::is_ref_still_urgent(
                                    self.hub.as_ref(),
                                    s,
                                    rows,
                                    &live_fields,
                                )
                                .await?
                            {
                                item.state = ItemState::Dropped;
                                item.next_at = None;
                                let value = to_value(&item).expect("an item is JSON");
                                match self.hub.doc_update(name, value, doc.revision).await {
                                    Ok(_) => {
                                        self.queue.remove(name);
                                        return Ok(());
                                    }
                                    Err(HubError::Conflict { .. }) => continue,
                                    Err(e) => return Err(e),
                                }
                            }
                            if let Some(detail) = detail {
                                let want = stall::reminder_title(
                                    &detail,
                                    suffix.as_deref(),
                                    settings.tuning.title_chars as usize,
                                );
                                if item.title != want {
                                    item.title = want;
                                    let value = to_value(&item).expect("an item is JSON");
                                    match self.hub.doc_update(name, value, doc.revision).await {
                                        Ok(rev) => {
                                            self.queue.retitle(name, &item);
                                            doc.revision = rev;
                                        }
                                        Err(HubError::Conflict { .. }) => continue,
                                        Err(e) => return Err(e),
                                    }
                                }
                            }
                        }
                        stall::StateCheck::Unknown => {}
                    }
                }
                if self.queue.epoch() != epoch {
                    continue;
                }
                let sent = match channels {
                    Ok(channels) => channels.send(&item.notification()).await,
                    Err(e) => Err(notify::Error::Client(e.to_string())),
                };
                let now = self.hub.clock().now();
                match sent {
                    Ok(kind) => {
                        tracing::info!(channel = kind, item = name, "notified");
                        let accepted = Took {
                            channel: kind,
                            at: now,
                            title: item.title.clone(),
                            priority: item.priority,
                            link: item.link.clone(),
                            said: item.said.clone(),
                            digest: item.digest.clone(),
                        };
                        // Kept: where the write below fails, it is not sent once more, even
                        // if a concurrent drop removed the entry while `send` was in flight.
                        self.queue.record_took(name, &entry, accepted.clone());
                        took = Some(accepted);
                    }
                    Err(e) => {
                        tracing::warn!(item = name, "notifying the owner failed: {e}");
                        let tried = entry.tried + 1;
                        let next_at = now + settings.tuning.backoff(tried);
                        self.queue.change(name, |entry| {
                            (entry.tried, entry.next_at) = (tried, next_at);
                            entry.why = e.to_string();
                        });
                        item.next_at = Some(next_at);
                        item.failures = match e {
                            notify::Error::Failed(all) => all
                                .into_iter()
                                .map(|f| Failed {
                                    kind: f.kind.into(),
                                    reason: f.reason,
                                })
                                .collect(),
                            _ => Vec::new(),
                        };
                        let value = to_value(&item).expect("an item is JSON");
                        return match self.hub.doc_update(name, value, doc.revision).await {
                            // Dropped meanwhile: the next pass finds it so.
                            Ok(_) | Err(HubError::Conflict { .. }) => Ok(()),
                            Err(e) => {
                                tracing::warn!(item = name, "recording a failure: {e}");
                                Ok(())
                            }
                        };
                    }
                }
            } else if item.state == ItemState::Sent {
                self.settle_digest(&item, settings).await?;
                self.queue.remove(name);
                return Ok(());
            }
            let sent = took.as_ref().expect("a channel took it");
            if let Some(meta) = &sent.digest {
                digest::record_sent_hub_stores(self.hub.as_ref(), meta, &item.id).await?;
            } else if let Some(told) = item.hub_store_told.as_deref() {
                stall::mark_told_delivered(self.hub.as_ref(), told, &item.id).await?;
            }
            item.state = ItemState::Sent;
            item.channel = Some(sent.channel.into());
            item.sent_at = Some(sent.at);
            // As it went: a message or prune written meanwhile did not go with it.
            item.title = sent.title.clone();
            item.priority = sent.priority;
            item.link = sent.link.clone();
            item.said = sent.said.clone();
            if let Some(meta) = &sent.digest {
                item.digest = Some(meta.clone());
            }
            item.next_at = None;
            item.failures.clear();
            let value = to_value(&item).expect("an item is JSON");
            match self.hub.doc_update(name, value, doc.revision).await {
                Ok(_) => {
                    self.settle_digest(&item, settings).await?;
                    self.queue.remove(name);
                    return Ok(());
                }
                Err(HubError::Conflict { .. }) => {}
                Err(e) => return Err(e),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepted_entry_stays_eligible_for_settlement_despite_deferral() {
        let now: Time = "2026-12-18T00:00:00Z".parse().unwrap();
        let queue = Queue::default();
        let item = Item {
            id: "stall-1".into(),
            title: "stall still open: hgl-ai#2410 waiting on landing".into(),
            priority: Priority::Urgent,
            link: "https://forge.example/o/hgl-ai/issues/2410".into(),
            source: None,
            asked: None,
            stall: None,
            hub_store_told: None,
            state: ItemState::Unsent,
            channel: None,
            failures: Vec::new(),
            created_at: Some(now),
            sent_at: None,
            next_at: Some(now),
            wake: None,
            said: None,
            digest: None,
        };
        let name = item.name();
        queue.add_with_deferred(&item, now, None, true);
        assert!(queue.due(now).is_none());
        assert!(queue.next().is_none());

        queue.set_deferred(&name, false);
        let (_, entry) = queue.due(now).expect("un-deferred entry is due");
        queue.record_took(
            &name,
            &entry,
            Took {
                channel: "ntfy",
                at: now,
                title: item.title.clone(),
                priority: item.priority,
                link: item.link.clone(),
                said: None,
                digest: None,
            },
        );
        // A later uncertain tick attempting to defer must not block durable `sent` settlement.
        queue.set_deferred(&name, true);
        assert!(queue.due(now).is_some());
        assert_eq!(queue.next(), Some(now));
    }
}
