//! What is not delivered, and the one task that delivers it: at once, and again with a
//! doubling wait until a channel takes it (v2's `send_disk`, `p1_retry`, `disk_retry` and
//! `p1_loop`, `crates/console/src/service.rs`). There is one sender, so no item is in two
//! attempts, and one writer of what an attempt gave.

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use async_trait::async_trait;
use hgl_ai_kit::{Check, Hub, HubError, Time};
use serde_json::to_value;

use crate::{
    item::{Failed, Item, ItemState},
    notify::{self, Notification, Notifier},
    settings::{Live, Settings},
    wake::Waker,
};

/// A document of an item that waits for a channel.
#[derive(Clone, Debug)]
struct Entry {
    /// Its event's place: the order of the first attempts.
    seq: u64,
    next_at: Time,
    /// Attempts since this process started.
    tried: u32,
    title: String,
    why: String,
    /// The channel that took it, and when, until the document says so.
    took: Option<(&'static str, Time)>,
}

/// The items that no channel has taken yet, by the names of their documents.
#[derive(Default)]
pub struct Queue {
    entries: Mutex<BTreeMap<String, Entry>>,
    wake: tokio::sync::Notify,
}

impl Queue {
    fn entries(&self) -> MutexGuard<'_, BTreeMap<String, Entry>> {
        self.entries.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Take an unsent item in, once, and wake the sender.
    pub fn add(&self, item: &Item, now: Time) {
        self.entries().entry(item.name()).or_insert_with(|| Entry {
            seq: item.source.as_ref().and_then(|s| s.seq).unwrap_or(0),
            next_at: item.next_at.unwrap_or(now),
            tried: 0,
            title: item.notification().headline().to_owned(),
            why: String::new(),
            took: None,
        });
        self.wake.notify_one();
    }

    pub fn remove(&self, name: &str) {
        self.entries().remove(name);
    }

    pub fn names(&self) -> Vec<String> {
        self.entries().keys().cloned().collect()
    }

    /// The item to try now. One that failed less often goes first, so a new one waits for
    /// one attempt at most, however many others are due.
    fn due(&self, now: Time) -> Option<(String, Entry)> {
        self.entries()
            .iter()
            .filter(|(_, e)| e.next_at <= now)
            .min_by_key(|(_, e)| (e.tried, e.seq))
            .map(|(name, e)| (name.clone(), e.clone()))
    }

    fn next(&self) -> Option<Time> {
        self.entries().values().map(|e| e.next_at).min()
    }

    fn change(&self, name: &str, f: impl FnOnce(&mut Entry)) {
        if let Some(e) = self.entries().get_mut(name) {
            f(e);
        }
    }

    /// Try all of them now, as new ones: the channels have changed.
    fn hurry(&self, now: Time) {
        for e in self.entries().values_mut() {
            (e.next_at, e.tried) = (now, 0);
        }
    }

    /// What v2's console showed while a notification was undelivered.
    pub fn check(&self) -> Check {
        // The sender reads the settings again too: new channels are used at once.
        self.wake.notify_one();
        let entries = self.entries();
        let waiting: Vec<_> = entries.values().filter(|e| e.took.is_none()).collect();
        let Some(oldest) = waiting.iter().min_by_key(|e| e.seq) else {
            return Check::ok("delivery", "no item waits");
        };
        Check::warn(
            "delivery",
            format!(
                "{} not delivered yet and tried again; the oldest: {} ({})",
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
}

impl Sender {
    /// Deliver what waits and send the wakes, for as long as the service runs. Neither
    /// waits for the other.
    pub async fn run(self) {
        tokio::join!(self.deliver(), self.waker.run());
    }

    async fn deliver(&self) {
        let clock = self.hub.clock();
        let mut settings = self.live.refresh();
        let mut channels = (self.channels)(&settings);
        loop {
            let now = self.live.refresh();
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

    async fn one(
        &self,
        name: &str,
        entry: Entry,
        channels: &Result<Box<dyn Deliver>, notify::Error>,
        settings: &Settings,
    ) -> Result<(), HubError> {
        let mut took = entry.took;
        loop {
            let Some(doc) = self.hub.doc_get(name).await? else {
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
                    self.queue.remove(name);
                    return Ok(());
                }
                let sent = match channels {
                    Ok(channels) => channels.send(&item.notification()).await,
                    Err(e) => Err(notify::Error::Client(e.to_string())),
                };
                let now = self.hub.clock().now();
                match sent {
                    Ok(kind) => {
                        tracing::info!(channel = kind, item = name, "notified");
                        took = Some((kind, now));
                        // Kept: where the write below fails, it is not sent once more.
                        self.queue.change(name, |e| e.took = took);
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
            }
            let (kind, at) = took.expect("a channel took it");
            item.state = ItemState::Sent;
            item.channel = Some(kind.into());
            item.sent_at = Some(at);
            item.next_at = None;
            item.failures.clear();
            let value = to_value(&item).expect("an item is JSON");
            match self.hub.doc_update(name, value, doc.revision).await {
                Ok(_) => {
                    self.queue.remove(name);
                    return Ok(());
                }
                Err(HubError::Conflict { .. }) => {}
                Err(e) => return Err(e),
            }
        }
    }
}
