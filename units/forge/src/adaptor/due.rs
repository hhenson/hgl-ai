//! What one worker does when it is due, and does again after a failure. Each item
//! is a document, by its key. A start finds what is left in the documents again.
use hgl_ai_kit::{Clock, Time};
use std::collections::BTreeMap;
use std::sync::Mutex;
use tokio::sync::Notify;

/// The pull request, and what is wrong with it.
pub(super) type Trouble = (String, String);

/// What the worker does with one item.
#[async_trait::async_trait]
pub(super) trait Job: Send + Sync {
    /// A failure is tried again after this.
    fn retry_s(&self) -> u32;
    async fn attempt(&self, key: &str) -> Result<(), Trouble>;
}

#[derive(Default)]
struct Entry {
    /// None: it is tried now, and nothing came since.
    due: Option<Time>,
    trouble: Option<Trouble>,
}

pub(super) struct Due {
    /// What a failure means, for the log.
    failure: &'static str,
    entries: Mutex<BTreeMap<String, Entry>>,
    wake: Notify,
    /// How often the worker had nothing to do.
    #[cfg(test)]
    waits: tokio::sync::watch::Sender<usize>,
}

impl Due {
    pub fn new(failure: &'static str) -> Self {
        Self {
            failure,
            entries: Mutex::default(),
            wake: Notify::new(),
            #[cfg(test)]
            waits: Default::default(),
        }
    }

    pub fn add(&self, key: String, now: Time) {
        self.entries.lock().unwrap().entry(key).or_default().due = Some(now);
        self.wake.notify_one();
    }

    /// Drop a waiting retry whose item was already settled elsewhere.
    pub fn remove(&self, key: &str) {
        let mut entries = self.entries.lock().unwrap();
        if entries.get(key).is_some_and(|e| e.due.is_some()) {
            entries.remove(key);
        }
    }

    // The next one, or until when there is none.
    fn take(&self, now: Time) -> Result<String, Option<Time>> {
        let mut entries = self.entries.lock().unwrap();
        let waiting = entries.iter_mut().filter(|(_, e)| e.due.is_some());
        match waiting.min_by_key(|(_, e)| e.due) {
            Some((key, entry)) if entry.due <= Some(now) => {
                entry.due = None;
                Ok(key.clone())
            }
            next => Err(next.and_then(|(_, e)| e.due)),
        }
    }

    fn settle(&self, key: &str, outcome: Result<(), Trouble>, retry_s: u32, now: Time) {
        let mut entries = self.entries.lock().unwrap();
        let Some(entry) = entries.get_mut(key) else {
            return;
        };
        match outcome {
            Ok(()) if entry.due.is_none() => {
                entries.remove(key);
            }
            // Something came meanwhile, and is due already.
            Ok(()) => entry.trouble = None,
            Err(trouble) => {
                if entry.trouble.as_ref() != Some(&trouble) {
                    tracing::warn!(pr=%trouble.0, why=%trouble.1, "{}", self.failure);
                }
                entry.trouble = Some(trouble);
                let later = now + chrono::Duration::seconds(retry_s.into());
                entry.due.get_or_insert(later);
            }
        }
    }

    /// The first trouble, and how many more there are.
    pub fn trouble(&self) -> Option<(Trouble, usize)> {
        let entries = self.entries.lock().unwrap();
        let mut troubles = entries.values().filter_map(|e| e.trouble.as_ref());
        let first = troubles.next()?.clone();
        Some((first, troubles.count()))
    }

    /// Try each item that there is now once.
    pub async fn once(&self, clock: &dyn Clock, job: &dyn Job) {
        let keys: Vec<_> = self.entries.lock().unwrap().keys().cloned().collect();
        for key in keys {
            if let Some(entry) = self.entries.lock().unwrap().get_mut(&key) {
                entry.due = None;
            }
            let outcome = job.attempt(&key).await;
            self.settle(&key, outcome, job.retry_s(), clock.now());
        }
    }

    pub async fn work(&self, clock: &dyn Clock, job: &dyn Job) {
        loop {
            match self.take(clock.now()) {
                Ok(key) => {
                    let outcome = job.attempt(&key).await;
                    self.settle(&key, outcome, job.retry_s(), clock.now());
                }
                Err(until) => {
                    #[cfg(test)]
                    self.waits.send_modify(|n| *n += 1);
                    let sleep = async {
                        match until {
                            Some(at) => clock.until(at).await,
                            None => std::future::pending().await,
                        }
                    };
                    tokio::select! {
                        () = self.wake.notified() => (),
                        () = sleep => (),
                    }
                }
            }
        }
    }

    /// Once the worker has tried all that is due by now.
    #[cfg(test)]
    pub async fn idle(&self, now: Time) {
        let mut waits = self.waits.subscribe();
        let later = |e: &Entry| e.due.is_some_and(|at| at > now);
        let idle = waits.wait_for(|_| self.entries.lock().unwrap().values().all(later));
        idle.await.unwrap();
    }
}
