//! How what a lane committed goes out, and its document at the end.

use std::collections::HashMap;

use super::effect::Effect;
use super::out::Outcome;
use super::record::{load, prefix};
use super::{Kept, Lane};
use crate::hub::{HubError, Place, Result};

impl Lane {
    /// The event or the note that holds the lane: it may have been sent, and nothing tells
    /// any more. It is kept, and what comes after it waits.
    pub fn doubt(&self) -> Option<Effect> {
        self.kept().record.out.doubted()
    }

    /// Somebody has looked. `sent`: what is in [`Self::doubt`] went out; else it goes out
    /// now, under its id. Then the rest follows, which can be in doubt in its turn.
    pub async fn resolve(&self, sent: bool) -> Result<()> {
        let now = self.hub.clock().now();
        self.write(true, |r| r.out.resolve(sent, now)).await?;
        self.send().await?;
        self.more.notify_one();
        self.sweep().await.map(drop)
    }

    /// No step goes on while an effect is in doubt.
    pub(super) fn no_doubt(&self) -> Result<()> {
        match &self.kept().record.out.doubt {
            Some(doubt) => Err(HubError::Invalid(doubt.why.clone())),
            None => Ok(()),
        }
    }

    /// [`Self::send`] for a step.
    pub(super) async fn flush(&self) -> Result<HashMap<u64, Place>> {
        let places = self.send().await?;
        self.no_doubt()?;
        Ok(places)
    }

    /// Send what is not known to be sent, in order, up to one in doubt.
    pub(super) async fn send(&self) -> Result<HashMap<u64, Place>> {
        let (epoch, unsent) = {
            let kept = self.kept();
            if kept.record.out.doubt.is_some() {
                return Ok(HashMap::new());
            }
            let unsent = kept.record.out.unsent(&kept.sent);
            (kept.record.epoch.clone(), unsent)
        };
        let mut places = HashMap::new();
        for one in unsent {
            let from = (self.unit.as_str(), self.key.as_str(), epoch.as_str());
            match one.send(&*self.hub, from).await? {
                Outcome::Sent(place) => places.extend(place.map(|p| (one.number, p))),
                Outcome::Unknown(why) => {
                    tracing::warn!(lane = %self.name, %why, "a lane is held");
                    self.write(true, |r| r.out.set_doubt(&one, &why)).await?;
                    return Ok(places);
                }
            }
            let due = {
                let Kept {
                    record,
                    sent,
                    handed_to,
                    ..
                } = &mut *self.kept();
                if let Some(target) = one.handed_lane()
                    && !handed_to.iter().any(|k| k == target)
                {
                    handed_to.push(target.to_owned());
                }
                let before = record.out.due(sent).len();
                sent.insert(one.number);
                record.out.due(sent).len() > before
            };
            if due {
                // An ask has its turn, and does not wait for the sends after it.
                self.more.notify_one();
            }
        }
        Ok(places)
    }

    /// Delete the document of work that is over; `true`: there is none. It stays as the mark
    /// of what the lane took while a message or a hand of it may come again. So the owner
    /// of a closed lane calls this after it has acknowledged the last message, and for
    /// each of [`lanes`](super::lanes) that is closed; [`Self::open`] does it too.
    pub async fn sweep(&self) -> Result<bool> {
        let (none, closed, left) = {
            let kept = self.kept();
            let left = !kept.left.is_empty();
            (kept.revision.is_none(), kept.record.closed, left)
        };
        if none || !closed {
            return Ok(none);
        }
        // The lane's document alone names what is still to delete.
        if left {
            self.write(false, |_| ()).await?;
        }
        self.send().await?;
        let _one = self.writing.lock().await;
        loop {
            let (revision, taken, handed, skipped) = {
                let Kept {
                    record,
                    revision,
                    sent,
                    ..
                } = &*self.kept();
                let Some(revision) = *revision else {
                    return Ok(true);
                };
                let out = &record.out;
                let owing = !out.inputs.is_empty() || !out.unsent(sent).is_empty();
                let busy = !record.closed || !record.entries.is_empty();
                if busy || owing || record.hold.is_some() {
                    return Ok(false);
                }
                (
                    revision,
                    record.taken.clone(),
                    record.handed.clone(),
                    record.skipped.clone(),
                )
            };
            if let Some((req, _)) = &skipped {
                let rec = format!("doc.{}.override.{req}", self.unit);
                if self.hub.doc_get(&rec).await?.is_none() {
                    return Ok(false);
                }
            }
            for mark in taken.values() {
                let (who, durable) = (self.hub.identity(), &self.unit);
                if !self.hub.settled(who, durable, &mark.place).await? {
                    return Ok(false);
                }
            }
            for (from, (epoch, number)) in &handed {
                let name = format!("{}{from}", prefix(&self.unit));
                let (sender, _) = load(&*self.hub, &name).await?;
                if sender.epoch == *epoch && sender.out.owes(&self.key, *number) {
                    return Ok(false);
                }
            }
            match self.hub.doc_delete(&self.name, revision).await {
                Ok(()) => {
                    let mut kept = self.kept();
                    (kept.record, kept.revision) = Default::default();
                    kept.sent.clear();
                    return Ok(true);
                }
                Err(HubError::Conflict { .. }) => self.reload().await?,
                Err(e) => return Err(e),
            }
        }
    }
}
