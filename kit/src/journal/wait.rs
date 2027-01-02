//! What a lane waits for: answers, wakes, changes, and what other lanes hand to it.

use futures::StreamExt;
use futures::future::BoxFuture;
use futures::stream::FuturesUnordered;

use super::cause::{Entry, Whole};
use super::input::Stored;
use super::out::{Asked, Out, Seen, Watched, Woken};
use super::record::Record;
use super::{Kept, Lane};
use crate::hub::{Answer, Hub, HubError, Result, Revision};

/// One thing that came.
#[allow(clippy::large_enum_variant)]
enum Came {
    Answer(Asked, Answer),
    Wake(Woken),
    Changed(Watched),
}

/// `due`: of the asks of `out`, those whose turn it is.
fn waits<'a>(
    out: Out,
    due: Vec<Asked>,
    hub: &'a dyn Hub,
) -> FuturesUnordered<BoxFuture<'a, Result<Came>>> {
    let all = FuturesUnordered::<BoxFuture<'a, _>>::new();
    for asked in due {
        all.push(Box::pin(answer(asked, hub)));
    }
    for wake in out.wakes {
        all.push(Box::pin(async move {
            hub.clock().until(wake.at).await;
            Ok(Came::Wake(wake))
        }));
    }
    for watched in out.watches {
        all.push(Box::pin(changed(watched, hub)));
    }
    all
}

/// Asked again under its id before its `until`, as after a stop, it is the same request: the
/// hub stores it once, and has its reply for as long. Past that it is not asked.
async fn answer(asked: Asked, hub: &dyn Hub) -> Result<Came> {
    let id = asked.request.id.clone().unwrap_or_default();
    if hub.clock().now() >= asked.until {
        return Ok(Came::Answer(asked, Answer::NoAnswer { id }));
    }
    let answer = match hub.request(asked.request.clone(), asked.until).await {
        Ok(answer) => answer,
        // The hub goes on refusing it: nobody answers it in its time.
        Err(e @ (HubError::Denied { .. } | HubError::Invalid(_) | HubError::NoRoute(_))) => {
            tracing::warn!(%id, error = %e, "a lane's request is not taken");
            hub.clock().until(asked.until).await;
            Answer::NoAnswer { id }
        }
        Err(e) => return Err(e),
    };
    Ok(Came::Answer(asked, answer))
}

async fn changed(mut watched: Watched, hub: &dyn Hub) -> Result<Came> {
    let (bucket, mut revisions) = loop {
        let before = hub.stream_state(&watched.doc).await?.created;
        let revisions = hub.doc_watch(&watched.doc).await?;
        let after = hub.stream_state(&watched.doc).await?.created;
        if before == after {
            break (before, revisions);
        }
    };
    // After the watch is open, which gives no deletion from before it.
    if watched.seen.revision != Revision(0) && hub.doc_get(&watched.doc).await?.is_none() {
        watched.seen = Seen::default();
        return Ok(Came::Changed(watched));
    }
    while let Some(doc) = revisions.next().await {
        let seen = Seen::of(&doc?, bucket);
        if seen != watched.seen {
            watched.seen = seen;
            return Ok(Came::Changed(watched));
        }
    }
    Err(ended(&watched.doc))
}

fn ended(doc: &str) -> HubError {
    HubError::Invalid(format!("the watch of {doc} ended"))
}

/// The entry of what came, where `out` still waits for it.
fn entry(out: &mut Out, came: &Came, reply: &Option<Whole>) -> Option<Entry> {
    match came {
        Came::Answer(asked, _) => {
            let of = |a: &Asked| a.number == asked.number && a.request.id == asked.request.id;
            let asked = out.asks.remove(out.asks.iter().position(of)?);
            let (ask, reply) = (asked.request.id.unwrap_or_default(), reply.clone());
            Some(Entry::Answer { ask, reply })
        }
        Came::Wake(Woken { tag, at }) => {
            let of = |w: &Woken| w.tag == *tag && w.at == *at;
            let Woken { tag, .. } = out.wakes.remove(out.wakes.iter().position(of)?);
            Some(Entry::Wake { tag })
        }
        Came::Changed(Watched { tag, doc, seen }) => {
            let of = |w: &&mut Watched| w.tag == *tag && w.doc == *doc && w.seen != *seen;
            out.watches.iter_mut().find(of)?.seen = seen.clone();
            let (tag, doc) = (tag.clone(), doc.clone());
            Some(Entry::Changed { tag, doc })
        }
    }
}

impl Lane {
    /// Wait until an entry is appended: the first answer, wake or change, or what another
    /// lane hands over. It may run beside a step, and be dropped: what it waited for is
    /// waited for again. What a commit adds meanwhile is waited for too. An ask goes out once
    /// what was committed before it has: one after an effect in doubt waits with the rest.
    pub async fn wait(&self) -> Result<()> {
        let start = self.kept().grown;
        loop {
            if self.kept().grown != start {
                return Ok(());
            }
            let (epoch, out, due) = {
                let Kept { record, sent, .. } = &*self.kept();
                (
                    record.epoch.clone(),
                    record.out.clone(),
                    record.out.due(sent),
                )
            };
            let mut waits = waits(out, due, &*self.hub);
            let came = tokio::select! {
                // First: what is waited for is about to be another.
                biased;
                () = self.more.notified() => continue,
                Some(came) = waits.next() => came?,
                handed = self.handed() => {
                    handed?;
                    continue;
                }
            };
            let (mut reply, mut stored) = (None, None);
            if let Came::Answer(asked, Answer::Reply(m)) = &came {
                // Beside a step, which can close, sweep, and reuse the lane meanwhile.
                let wanted = |r: &Record| {
                    r.epoch == epoch
                        && r.out
                            .asks
                            .iter()
                            .any(|a| a.number == asked.number && a.request.id == asked.request.id)
                };
                let Some(kept) = self.store(m.to_json(), wanted).await? else {
                    continue;
                };
                reply = Some(Whole {
                    input: kept.input.clone(),
                    place: m.place.clone(),
                    at: m.accepted_at(),
                });
                stored = Some(kept);
            }
            let now = self.hub.clock().now();
            let appended = self.write(false, |r| {
                let entry = (r.epoch == epoch)
                    .then(|| entry(&mut r.out, &came, &reply))
                    .flatten();
                let found = entry.is_some();
                if let Some(stored) = &stored {
                    stored.settle(r, found, now);
                }
                entry.into_iter().for_each(|e| r.push(e));
                found
            });
            let appended = appended.await?;
            stored.into_iter().for_each(Stored::settled);
            if appended {
                return Ok(());
            }
            // What it stored in vain.
            self.sweep().await?;
        }
    }

    /// Return once the lane's document has an entry that this owner did not append.
    async fn handed(&self) -> Result<()> {
        let mut revisions = self.hub.doc_watch(&self.name).await?;
        while let Some(doc) = revisions.next().await {
            let revision = doc?.revision;
            // A write of this owner is known once it lets go.
            let _one = self.writing.lock().await;
            // Also of a deletion, which is revision 0.
            if self.kept().revision.unwrap_or(Revision(0)) >= revision {
                continue;
            }
            let before = self.kept().grown;
            self.reload().await?;
            if self.kept().grown != before {
                return Ok(());
            }
        }
        Err(ended(&self.name))
    }
}
