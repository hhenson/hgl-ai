//! The journal of a unit's work (hgl-ai#8200): steps whose effects happen once, also where
//! the process or the hub stops between any two writes.
//!
//! A lane is one line of work, as a task. Its one document, `doc.<unit>.lane.<key>`, has the
//! unit's state, the entries still to handle, what is still to send or to come, and a hold.
//! The lane's owner, one process, goes through it so:
//!
//! 1. [`Lane::open`], for each of [`lanes`] at its start. It sends what an earlier process
//!    left unsent.
//! 2. [`Lane::take`] appends a message. Then the message is acknowledged.
//! 3. [`Lane::cause`] gives the first entry. Its step does the work by [`Lane::commit`]: the
//!    state and the effects in one put-if-revision, then the sends. Each send has its id
//!    from that write, so sent again it is the same one.
//! 4. [`Lane::done`] takes the entry away. Until then the step is given again, and sees the
//!    state that its commits left.
//! 5. [`Lane::wait`] appends what comes of an ask, a wake or a watch.
//!
//! After an error the outcome of a write is not known: drop the lane and open it again. An
//! owner whose lane another one moved on has [`HubError::Conflict`], and sends nothing.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::hub::{EVENTS, Hub, HubError, Message, NOTES, Place, Result, Revision};

mod cause;
mod out;
mod record;
#[cfg(test)]
mod tests;

pub use cause::Cause;
use cause::Entry;
pub use out::{Effect, Sent};
pub use record::lanes;
use record::{Mark, Record, load, prefix, put};

/// The record as last read or written, and what was sent since.
#[derive(Default)]
struct Kept {
    record: Record,
    revision: Option<Revision>,
    /// Ids that the next write takes out of the record.
    sent: HashSet<String>,
}

/// One lane, held by its owner.
pub struct Lane {
    hub: Arc<dyn Hub>,
    unit: String,
    key: String,
    name: String,
    kept: Mutex<Kept>,
    /// One write at a time: [`Self::wait`] runs beside a step.
    writing: tokio::sync::Mutex<()>,
    /// Woken where there is more to wait for.
    more: tokio::sync::Notify,
}

impl Lane {
    /// The lane `key` of `unit`, which may have no document yet. What was committed and not
    /// known to be sent is sent first. `unit` is also the durable name that its messages
    /// come under, as in a [`Service`](crate::Service).
    pub async fn open(hub: Arc<dyn Hub>, unit: &str, key: &str) -> Result<Self> {
        let name = format!("{}{key}", prefix(unit));
        let (record, revision) = load(&*hub, &name).await?;
        let lane = Self {
            hub,
            unit: unit.to_owned(),
            key: key.to_owned(),
            name,
            kept: Mutex::new(Kept {
                record,
                revision,
                sent: HashSet::new(),
            }),
            writing: Default::default(),
            more: Default::default(),
        };
        lane.send().await?;
        lane.sweep().await?;
        Ok(lane)
    }

    pub fn key(&self) -> &str {
        &self.key
    }

    /// The state that the last commit left; the default before the first.
    pub fn state<S: DeserializeOwned + Default>(&self) -> Result<S> {
        match self.kept().record.state.clone() {
            Value::Null => Ok(S::default()),
            state => serde_json::from_value(state)
                .map_err(|e| HubError::Invalid(format!("the state of {}: {e}", self.name))),
        }
    }

    /// Write `state` and the effects `out` at once, then send them in their order. One
    /// [`Sent`] for each effect. An error can come after the write: the step, given again,
    /// sees by its state that it was made.
    pub async fn commit<S: Serialize>(&self, state: &S, out: Vec<Effect>) -> Result<Vec<Sent>> {
        let state = serde_json::to_value(state)
            .map_err(|e| HubError::Invalid(format!("the state of {}: {e}", self.name)))?;
        let out = out::with_ids(&*self.hub, &self.unit, out)?;
        let waits = out.iter().any(|(_, effect)| effect.is_awaited());
        let now = self.hub.clock().now();
        self.write(true, |r| {
            r.state.clone_from(&state);
            r.closed = false;
            for (id, effect) in &out {
                match effect {
                    // No other document: the same write appends it.
                    Effect::Hand { lane, tag, body } if *lane == self.key => {
                        r.push(Entry::Handed {
                            from: self.key.clone(),
                            tag: tag.clone(),
                            body: body.clone(),
                        });
                    }
                    effect => r.out.add(id, effect, now),
                }
            }
        })
        .await?;
        if waits {
            self.more.notify_one();
        }
        let mut places = self.send().await?;
        let sent = out.into_iter().map(|(id, _)| Sent {
            place: places.remove(&id),
            id,
        });
        Ok(sent.collect())
    }

    /// The work of the lane is over: what it waits for is dropped, and its document goes
    /// with the last entry, or now where there is none. An entry that comes after that
    /// begins with the default state.
    pub async fn close(&self) -> Result<()> {
        self.send().await?;
        // A step given again after it closed the lane closes it by no other write.
        if !self.kept().record.closed {
            self.write(true, |r| {
                r.out.forget();
                r.closed = true;
                if r.entries.is_empty() {
                    r.rest();
                }
            })
            .await?;
        }
        self.sweep().await
    }

    /// Whether the work is over and no entry came since.
    pub fn closed(&self) -> bool {
        let kept = self.kept();
        kept.revision.is_none() || kept.record.closed
    }

    /// Append a message of the unit's serial durable; acknowledge it after that. `false`: it
    /// was appended before, as where its acknowledgement was lost.
    pub async fn take(&self, msg: &Message) -> Result<bool> {
        if ![EVENTS, NOTES].contains(&msg.place.stream.as_str()) {
            let why = format!("{} is no event or note", msg.place);
            return Err(HubError::Invalid(why));
        }
        if !self.kept().record.is_new(msg) {
            return Ok(false);
        }
        self.write(false, |r| {
            let new = r.is_new(msg);
            if new {
                let (place, at) = (msg.place.clone(), msg.accepted_at());
                let mark = Mark { place, at };
                r.taken.insert(msg.place.stream.clone(), mark);
                r.push(Entry::Message {
                    place: msg.place.clone(),
                    id: msg.env.id.clone(),
                });
            }
            new
        })
        .await
    }

    /// The first entry, for its step. It stays until [`Self::done`].
    pub async fn cause(&self) -> Result<Option<Cause>> {
        if self.kept().record.entries.is_empty() {
            // Another lane may have handed one over.
            let _one = self.writing.lock().await;
            self.reload().await?;
        }
        let Some(entry) = self.kept().record.entries.front().cloned() else {
            return Ok(None);
        };
        entry.cause(&*self.hub).await.map(Some)
    }

    /// The step of the first entry is over, or the entry is set aside.
    pub async fn done(&self) -> Result<()> {
        self.send().await?;
        self.write(true, |r| {
            r.entries.pop_front();
            r.hold = None;
            r.rest();
        })
        .await?;
        self.sweep().await
    }

    /// The first entry cannot go on, and the lane with it. It is no longer held once the
    /// entry is done.
    pub async fn hold(&self, why: &str) -> Result<()> {
        self.write(true, |r| r.hold = Some(why.to_owned())).await
    }

    pub fn held(&self) -> Option<String> {
        self.kept().record.hold.clone()
    }

    fn kept(&self) -> MutexGuard<'_, Kept> {
        self.kept.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Write the record as `change` leaves it, over what others appended meanwhile too.
    /// `step`: the owner's own write, and not one that appends.
    async fn write<T>(&self, step: bool, change: impl Fn(&mut Record) -> T) -> Result<T> {
        let _one = self.writing.lock().await;
        loop {
            let (mut record, at, sent) = {
                let kept = self.kept();
                (kept.record.clone(), kept.revision, kept.sent.clone())
            };
            record.out.sent(&sent);
            let changed = change(&mut record);
            record.turn += u64::from(step);
            match put(&*self.hub, &self.name, &mut record, at).await {
                Ok(revision) => {
                    let mut kept = self.kept();
                    (kept.record, kept.revision) = (record, Some(revision));
                    kept.sent.retain(|id| !sent.contains(id));
                    return Ok(changed);
                }
                Err(HubError::Conflict { .. }) => self.reload().await?,
                Err(e) => return Err(e),
            }
        }
    }

    /// Read what others appended. One that another owner moved on is not this one's.
    async fn reload(&self) -> Result<()> {
        let (record, revision) = load(&*self.hub, &self.name).await?;
        let mut kept = self.kept();
        let same = match kept.revision {
            Some(_) => record.epoch == kept.record.epoch,
            None => true,
        };
        if !same || record.turn != kept.record.turn {
            return Err(HubError::Conflict {
                key: self.name.clone(),
                expected: kept.revision.map_or(0, |r| r.0),
            });
        }
        (kept.record, kept.revision) = (record, revision);
        Ok(())
    }

    /// Send what is not known to be sent, in order.
    async fn send(&self) -> Result<HashMap<String, Place>> {
        let (epoch, unsent) = {
            let kept = self.kept();
            let unsent = kept.record.out.unsent(&kept.sent);
            (kept.record.epoch.clone(), unsent)
        };
        let mut places = HashMap::new();
        for one in unsent {
            let from = (self.unit.as_str(), self.key.as_str(), epoch.as_str());
            if let Some(place) = one.send(&*self.hub, from).await? {
                places.insert(one.id.clone(), place);
            }
            self.kept().sent.insert(one.id);
        }
        Ok(places)
    }

    /// Delete the document of work that is over. While the hub may give a message of it
    /// again it stays, as the mark that the message was taken, until the next open.
    async fn sweep(&self) -> Result<()> {
        let _one = self.writing.lock().await;
        loop {
            let (revision, taken) = {
                let kept = self.kept();
                match kept.revision {
                    Some(r) if kept.record.closed && kept.record.entries.is_empty() => {
                        (r, kept.record.taken.clone())
                    }
                    _ => return Ok(()),
                }
            };
            for mark in taken.values() {
                let (who, durable) = (self.hub.identity(), &self.unit);
                if !self.hub.settled(who, durable, &mark.place).await? {
                    return Ok(());
                }
            }
            match self.hub.doc_delete(&self.name, revision).await {
                Ok(()) => {
                    *self.kept() = Kept::default();
                    return Ok(());
                }
                Err(HubError::Conflict { .. }) => self.reload().await?,
                Err(e) => return Err(e),
            }
        }
    }
}
