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
//! 5. [`Lane::wait`] appends what comes of an ask, a wake or a watch, and returns too where
//!    another lane handed something over.
//! 6. [`Lane::close`] ends the work, and [`Lane::sweep`] takes the document away.
//!
//! After an error the outcome of a write is not known: drop the lane and open it again. An
//! owner whose lane another one moved on has [`HubError::Conflict`], and sends nothing.

use std::collections::HashSet;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::hub::{EVENTS, Hub, HubError, NOTES, Result, Revision};

mod cause;
mod effect;
mod input;
mod out;
mod record;
mod send;
#[cfg(test)]
mod tests;
mod wait;

pub use cause::Cause;
use cause::Entry;
pub use effect::{Effect, Sent};
pub use record::lanes;
use record::{Record, load, prefix, put};

/// The record as last read or written, and what was sent since.
#[derive(Default)]
struct Kept {
    record: Record,
    revision: Option<Revision>,
    /// The numbers that the next write takes out of the record.
    sent: HashSet<u64>,
    /// How often entries were found that this owner did not append.
    grown: u64,
    /// Inputs that were being stored when that was given up: the next write drops them.
    left: Vec<String>,
    /// Target lane keys that this lane handed entries to since the last check.
    handed_to: Vec<String>,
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
        let left = record.out.inputs.clone();
        let lane = Self {
            hub,
            unit: unit.to_owned(),
            key: key.to_owned(),
            name,
            kept: Mutex::new(Kept {
                record,
                revision,
                left,
                ..Default::default()
            }),
            writing: Default::default(),
            more: Default::default(),
        };
        if !lane.kept().left.is_empty() {
            // A step: an owner that still stores one of them has lost the lane.
            lane.write(true, |_| ()).await?;
        }
        lane.send().await?;
        if !lane.kept().sent.is_empty() {
            // Else a lane that it handed to keeps its document until the next commit.
            lane.write(false, |_| ()).await?;
        }
        lane.sweep().await?;
        Ok(lane)
    }

    pub fn key(&self) -> &str {
        &self.key
    }

    /// The state that the last commit left; the default before the first.
    pub fn state<S: DeserializeOwned + Default>(&self) -> Result<S> {
        match self.kept().record.state.clone() {
            None => Ok(S::default()),
            Some(state) => serde_json::from_value(state)
                .map_err(|e| HubError::Invalid(format!("the state of {}: {e}", self.name))),
        }
    }

    /// Write `state` and the effects `out` at once, then send them in their order. One
    /// [`Sent`] for each effect. An error can come after the write: the step, given again,
    /// sees by its state that it was made.
    pub async fn commit<S: Serialize>(&self, state: &S, out: Vec<Effect>) -> Result<Vec<Sent>> {
        let state = serde_json::to_value(state)
            .map_err(|e| HubError::Invalid(format!("the state of {}: {e}", self.name)))?;
        self.no_doubt()?;
        let asked = self.kept().record.out.asked();
        let out = effect::checked(&*self.hub, &self.unit, out, asked)?;
        let waits = out.iter().any(|(_, effect)| effect.is_awaited());
        let now = self.hub.clock().now();
        let add = |r: &mut Record, effect: &Effect| match effect {
            // No other document: the same write appends it.
            Effect::Hand { lane, tag, body } if *lane == self.key => {
                let (from, tag, body) = (lane.clone(), tag.clone(), body.clone());
                r.push(Entry::Handed { from, tag, body });
                None
            }
            effect => r.out.add(effect.clone(), now),
        };
        let numbers: Vec<Option<u64>> = self
            .write(true, |r| {
                r.state = Some(state.clone());
                r.closed = false;
                out.iter().map(|(_, effect)| add(r, effect)).collect()
            })
            .await?;
        if waits {
            self.more.notify_one();
        }
        let mut places = self.flush().await?;
        let sent = out.into_iter().zip(numbers).map(|((id, _), number)| Sent {
            id,
            place: number.and_then(|n| places.remove(&n)),
        });
        Ok(sent.collect())
    }

    /// The work of the lane is over: what it waits for is dropped, and its document goes
    /// with the last entry, or now where there is none. An entry that comes after that
    /// begins with the default state.
    pub async fn close(&self) -> Result<()> {
        self.flush().await?;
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
        self.sweep().await.map(drop)
    }

    /// Whether the work is over and no entry came since.
    pub fn closed(&self) -> bool {
        let kept = self.kept();
        kept.revision.is_none() || kept.record.closed
    }

    /// The first entry, for its step. It stays until [`Self::done`].
    pub async fn cause(&self) -> Result<Option<Cause>> {
        if self.kept().record.entries.is_empty() {
            // Another lane may have handed one over.
            let _one = self.writing.lock().await;
            self.reload().await?;
        }
        let (epoch, entry, watch_seen) = {
            let kept = self.kept();
            let Some(entry) = kept.record.entries.front().cloned() else {
                return Ok(None);
            };
            let watch_seen = match &entry {
                Entry::Changed { tag, doc } => kept
                    .record
                    .out
                    .watches
                    .iter()
                    .find(|w| w.tag == *tag && w.doc == *doc)
                    .map(|w| w.seen.clone()),
                _ => None,
            };
            (kept.record.epoch.clone(), entry, watch_seen)
        };
        if let (Entry::Changed { tag, doc: name }, Some(before_seen)) = (&entry, watch_seen) {
            let (doc, delivered) = cause::watched_doc(&*self.hub, name).await?;
            if delivered != before_seen {
                let updated = self
                    .write(false, |r| {
                        if r.epoch != epoch {
                            return false;
                        }
                        let of = |w: &&mut out::Watched| {
                            w.tag == *tag && w.doc == *name && w.seen == before_seen
                        };
                        let Some(w) = r.out.watches.iter_mut().find(of) else {
                            return false;
                        };
                        w.seen = delivered.clone();
                        true
                    })
                    .await?;
                if updated {
                    self.more.notify_one();
                }
            }
            return Ok(Some(Cause::Changed {
                tag: tag.clone(),
                doc,
            }));
        }
        entry.cause(&*self.hub).await.map(Some)
    }

    /// The step of the first entry is over, or the entry is set aside.
    pub async fn done(&self) -> Result<()> {
        self.finish(None).await
    }

    /// The first entry cannot go on, and the lane with it, until the entry is done.
    pub async fn hold(&self, why: &str) -> Result<()> {
        self.write(true, |r| r.hold = Some(why.to_owned())).await
    }

    /// Why no step of the lane may start: an effect is in [`Self::doubt`], or its
    /// [`Self::hold`].
    pub fn held(&self) -> Option<String> {
        let kept = self.kept();
        let doubt = kept.record.out.doubt.as_ref().map(|d| d.why.clone());
        doubt.or_else(|| kept.record.hold.clone())
    }

    pub(crate) async fn skip_done(&self, request: &str, aside: Option<&str>) -> Result<()> {
        self.finish(Some((request, aside))).await
    }

    async fn finish(&self, skip: Option<(&str, Option<&str>)>) -> Result<()> {
        self.flush().await?;
        let now = self.hub.clock().now();
        self.write(true, |r| {
            if let Some((request, _)) = skip
                && r.skipped.as_ref().is_some_and(|(req, _)| req == request)
            {
                return;
            }
            let doc = r.entries.pop_front().and_then(Entry::doc);
            doc.into_iter().for_each(|doc| r.out.discard(doc, now));
            r.hold = None;
            if let Some((request, aside)) = skip {
                r.skipped = Some((request.to_owned(), aside.map(str::to_owned)));
            }
            r.rest();
        })
        .await?;
        self.send().await?;
        self.sweep().await.map(drop)
    }

    pub(crate) fn skipped_by(&self, request: &str) -> Option<Option<String>> {
        let kept = self.kept();
        let (req, aside) = kept.record.skipped.as_ref()?;
        (req == request).then(|| aside.clone())
    }

    pub(crate) fn has_entry(&self) -> bool {
        !self.kept().record.entries.is_empty()
    }

    pub(crate) fn head_evt_seq(&self) -> Option<u64> {
        match self.kept().record.entries.front()? {
            Entry::Message(w) if w.place.stream == EVENTS => Some(w.place.seq),
            _ => None,
        }
    }

    pub(crate) fn has_waits(&self) -> bool {
        let out = &self.kept().record.out;
        !out.asks.is_empty() || !out.wakes.is_empty() || !out.watches.is_empty()
    }

    pub(crate) fn gone(&self) -> bool {
        self.kept().revision.is_none()
    }

    pub(crate) fn take_handed_to(&self) -> Vec<String> {
        std::mem::take(&mut self.kept().handed_to)
    }

    pub(crate) async fn refresh(&self) -> Result<()> {
        let _one = self.writing.lock().await;
        self.reload().await
    }

    fn kept(&self) -> MutexGuard<'_, Kept> {
        self.kept.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Write the record as `change` leaves it, over what others appended meanwhile too.
    /// `step`: the owner's own write, and not one that appends.
    async fn write<T>(&self, step: bool, change: impl Fn(&mut Record) -> T) -> Result<T> {
        let _one = self.writing.lock().await;
        let now = self.hub.clock().now();
        loop {
            let (mut record, at, sent, left) = {
                let kept = self.kept();
                let (sent, left) = (kept.sent.clone(), kept.left.clone());
                (kept.record.clone(), kept.revision, sent, left)
            };
            record.out.sent(&sent);
            for doc in &left {
                record.out.settle_input(doc, false, now);
            }
            let changed = change(&mut record);
            // Of a lane that is gone, as where it was closed beside its wait.
            if !step && at.is_none() && record.is_empty() {
                return Ok(changed);
            }
            record.turn += u64::from(step);
            match put(&*self.hub, &self.name, &mut record, at).await {
                Ok(revision) => {
                    let mut kept = self.kept();
                    (kept.record, kept.revision) = (record, Some(revision));
                    kept.sent.retain(|id| !sent.contains(id));
                    kept.left.retain(|doc| !left.contains(doc));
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
        // At the same turn none was taken away.
        let grew = record.entries.len() > kept.record.entries.len();
        (kept.record, kept.revision) = (record, revision);
        if grew {
            kept.grown += 1;
            self.more.notify_one();
        }
        Ok(())
    }
}
