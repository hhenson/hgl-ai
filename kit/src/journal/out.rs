//! What a lane sends and what it waits for: the part `out` of its document.

use std::collections::HashSet;

use futures::StreamExt;
use futures::future::BoxFuture;
use futures::stream::FuturesUnordered;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::Lane;
use super::cause::Entry;
use super::record::{load, prefix, put};
use crate::clock::Time;
use crate::hub::nats::check_doc;
use crate::hub::{Answer, Draft, Hub, HubError, Place, Result, Revision, Seat, new_id};
use crate::testing::layout::DUPLICATE_WINDOW;

/// Before the hub forgets an id, by this much, a send looks for it first: the time of a
/// commit is that of this host's clock.
const MARGIN: chrono::Duration = chrono::Duration::hours(1);

/// What a step has happen once. A wake or a watch replaces an earlier one of its tag.
// As the units write it: each is made once and goes into its commit.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq)]
pub enum Effect {
    /// An event of the unit.
    Publish(Draft),
    Note {
        to: Seat,
        note: Draft,
    },
    /// A request. Its reply, or that none came by `until`, is a [`Cause::Answer`](super::Cause).
    /// It is asked by [`Lane::wait`].
    Ask {
        request: Draft,
        until: Time,
    },
    /// A [`Cause::Wake`](super::Cause) at `at`.
    Wake {
        tag: String,
        at: Time,
    },
    /// A [`Cause::Changed`](super::Cause) for the document as it is, where there is one, and
    /// as it changes, until the lane is closed.
    Watch {
        tag: String,
        doc: String,
    },
    /// A [`Cause::Handed`](super::Cause) in another lane of the unit, or in this one.
    Hand {
        lane: String,
        tag: String,
        body: Value,
    },
}

impl Effect {
    /// [`Lane::wait`] has what comes of it.
    pub(super) fn is_awaited(&self) -> bool {
        matches!(
            self,
            Self::Ask { .. } | Self::Wake { .. } | Self::Watch { .. }
        )
    }
}

/// What became of one effect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sent {
    /// The id of the message; of an effect that sends none, its own.
    pub id: String,
    /// Where the hub put the event or the note.
    pub place: Option<Place>,
}

/// Give each effect its id, and refuse one that the hub never takes: once committed, it
/// would stop the lane.
pub(super) fn with_ids(
    hub: &dyn Hub,
    unit: &str,
    out: Vec<Effect>,
) -> Result<Vec<(String, Effect)>> {
    let named = |mut effect: Effect| {
        let (kind, draft) = match &mut effect {
            Effect::Publish(draft) => ("evt.", draft),
            Effect::Note { note, .. } => ("note.", note),
            Effect::Ask { request, .. } => ("req.", request),
            other => {
                if let Effect::Watch { doc, .. } = &other {
                    check_doc(doc)?;
                }
                if let Effect::Hand { lane, .. } = &other {
                    check_doc(&format!("{}{lane}", prefix(unit)))?;
                }
                return Ok((new_id(), effect));
            }
        };
        let invalid = |why: &str| HubError::Invalid(format!("{} {why}", draft.kind));
        if !draft.kind.starts_with(kind) {
            return Err(invalid(&format!("is not of {kind}")));
        }
        if draft.expected_events_tail.is_some() {
            return Err(invalid("is sent again later, so it can expect no tail"));
        }
        let stamped = draft.clone().stamp(hub.identity(), &*hub.clock()).0;
        stamped.check().map_err(|why| invalid(&why))?;
        draft.id = Some(stamped.id.clone());
        Ok((stamped.id, effect))
    };
    out.into_iter().map(named).collect()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[allow(clippy::large_enum_variant)]
enum To {
    Publish(Draft),
    Note {
        to: Seat,
        note: Draft,
    },
    /// `number` counts the hands of the lane's epoch.
    Hand {
        lane: String,
        tag: String,
        body: Value,
        number: u64,
    },
}

/// One effect that no write since says is sent.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Unsent {
    pub id: String,
    /// When it was committed.
    at: Time,
    to: To,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Asked {
    request: Draft,
    until: Time,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Woken {
    tag: String,
    at: Time,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Watched {
    tag: String,
    doc: String,
    /// The last revision given; 0 of a document that is gone.
    seen: Revision,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Out {
    unsent: Vec<Unsent>,
    asks: Vec<Asked>,
    wakes: Vec<Woken>,
    watches: Vec<Watched>,
    hands: u64,
}

/// One thing that a lane waited for.
enum Waiting {
    Answer(String, Answer),
    Wake(Woken),
    Changed(Watched),
}

impl Out {
    pub fn add(&mut self, id: &str, effect: &Effect, now: Time) {
        let to = match effect.clone() {
            Effect::Publish(draft) => To::Publish(draft),
            Effect::Note { to, note } => To::Note { to, note },
            Effect::Hand { lane, tag, body } => {
                self.hands += 1;
                To::Hand {
                    lane,
                    tag,
                    body,
                    number: self.hands,
                }
            }
            Effect::Ask { request, until } => return self.asks.push(Asked { request, until }),
            Effect::Wake { tag, at } => {
                self.wakes.retain(|w| w.tag != tag);
                return self.wakes.push(Woken { tag, at });
            }
            Effect::Watch { tag, doc } => {
                self.watches.retain(|w| w.tag != tag);
                let seen = Revision(0);
                return self.watches.push(Watched { tag, doc, seen });
            }
        };
        let id = id.to_owned();
        self.unsent.push(Unsent { id, at: now, to });
    }

    pub fn sent(&mut self, ids: &HashSet<String>) {
        self.unsent.retain(|u| !ids.contains(&u.id));
    }

    pub fn unsent(&self, sent: &HashSet<String>) -> Vec<Unsent> {
        let unsent = self.unsent.iter().filter(|u| !sent.contains(&u.id));
        unsent.cloned().collect()
    }

    /// Drop all that is waited for.
    pub fn forget(&mut self) {
        self.asks.clear();
        self.wakes.clear();
        self.watches.clear();
    }

    /// The entry of what came, where it is still waited for.
    fn came(&mut self, what: &Waiting) -> Option<Entry> {
        match what {
            Waiting::Answer(id, answer) => {
                let of = |a: &Asked| a.request.id.as_ref() == Some(id);
                self.asks.remove(self.asks.iter().position(of)?);
                let reply = match answer {
                    Answer::Reply(m) => Some((m.to_json(), m.place.clone(), m.accepted_at())),
                    Answer::NoAnswer { .. } => None,
                };
                let ask = id.clone();
                Some(Entry::Answer { ask, reply })
            }
            Waiting::Wake(Woken { tag, at }) => {
                let of = |w: &Woken| w.tag == *tag && w.at == *at;
                self.wakes.remove(self.wakes.iter().position(of)?);
                Some(Entry::Wake { tag: tag.clone() })
            }
            Waiting::Changed(Watched { tag, doc, seen }) => {
                let of = |w: &&mut Watched| w.tag == *tag && w.doc == *doc && w.seen != *seen;
                self.watches.iter_mut().find(of)?.seen = *seen;
                let (tag, doc) = (tag.clone(), doc.clone());
                Some(Entry::Changed { tag, doc })
            }
        }
    }

    fn waits<'a>(&self, hub: &'a dyn Hub) -> FuturesUnordered<BoxFuture<'a, Result<Waiting>>> {
        let all = FuturesUnordered::<BoxFuture<'a, _>>::new();
        for asked in self.asks.iter().cloned() {
            all.push(Box::pin(asked.answer(hub)));
        }
        for wake in self.wakes.iter().cloned() {
            all.push(Box::pin(async move {
                hub.clock().until(wake.at).await;
                Ok(Waiting::Wake(wake))
            }));
        }
        for watched in self.watches.iter().cloned() {
            all.push(Box::pin(watched.changed(hub)));
        }
        all
    }
}

impl Asked {
    /// Asked again under its id, as after a stop, it is the same request.
    async fn answer(self, hub: &dyn Hub) -> Result<Waiting> {
        let id = self.request.id.clone().unwrap_or_default();
        let answer = match hub.request(self.request, self.until).await {
            Ok(answer) => answer,
            // The hub goes on refusing it: nobody answers it in its time.
            Err(e @ (HubError::Denied { .. } | HubError::Invalid(_) | HubError::NoRoute(_))) => {
                tracing::warn!(%id, error = %e, "a lane's request is not taken");
                hub.clock().until(self.until).await;
                Answer::NoAnswer { id: id.clone() }
            }
            Err(e) => return Err(e),
        };
        Ok(Waiting::Answer(id, answer))
    }
}

impl Watched {
    async fn changed(mut self, hub: &dyn Hub) -> Result<Waiting> {
        // A deletion while nobody watched is given by no later write.
        if self.seen != Revision(0) && hub.doc_get(&self.doc).await?.is_none() {
            self.seen = Revision(0);
            return Ok(Waiting::Changed(self));
        }
        let mut revisions = hub.doc_watch(&self.doc).await?;
        while let Some(doc) = revisions.next().await {
            let revision = doc?.revision;
            if revision != self.seen {
                self.seen = revision;
                return Ok(Waiting::Changed(self));
            }
        }
        let why = format!("the watch of {} ended", self.doc);
        Err(HubError::Invalid(why))
    }
}

impl Unsent {
    /// Send it from the lane `key` of `unit`, in its `epoch`.
    pub async fn send(
        &self,
        hub: &dyn Hub,
        (unit, key, epoch): (&str, &str, &str),
    ) -> Result<Option<Place>> {
        let draft = match &self.to {
            To::Publish(draft) | To::Note { note: draft, .. } => draft,
            To::Hand {
                lane,
                tag,
                body,
                number,
            } => {
                let entry = Entry::Handed {
                    from: key.to_owned(),
                    tag: tag.clone(),
                    body: body.clone(),
                };
                let name = format!("{}{lane}", prefix(unit));
                hand(hub, &name, entry, key, (epoch.to_owned(), *number)).await?;
                return Ok(None);
            }
        };
        // The hub knows an id for its window alone. After that a second one would be new.
        let window = chrono::Duration::from_std(DUPLICATE_WINDOW).expect("a day");
        if hub.clock().now() >= self.at + window - MARGIN
            && let Some(found) = hub.fetch(&self.id).await?
        {
            return Ok(Some(found.place));
        }
        let sent = match &self.to {
            To::Note { to, .. } => hub.send_note_to(to, draft.clone()).await?,
            _ => hub.publish(draft.clone()).await?,
        };
        Ok(Some(sent.place))
    }
}

/// Append `entry` of the lane `from` to the lane document `name`, once for its number.
async fn hand(
    hub: &dyn Hub,
    name: &str,
    entry: Entry,
    from: &str,
    number: (String, u64),
) -> Result<()> {
    loop {
        let (mut record, revision) = load(hub, name).await?;
        let last = record.handed.get(from);
        if last.is_some_and(|(epoch, n)| *epoch == number.0 && *n >= number.1) {
            return Ok(());
        }
        record.handed.insert(from.to_owned(), number.clone());
        record.push(entry.clone());
        match put(hub, name, &mut record, revision).await {
            Ok(_) => return Ok(()),
            Err(HubError::Conflict { .. }) => {}
            Err(e) => return Err(e),
        }
    }
}

impl Lane {
    /// Wait for the first answer, wake or change, and append it. It may run beside a step,
    /// and be dropped: what it waited for is waited for again. It goes on while there is
    /// nothing to wait for, until a commit adds something.
    pub async fn wait(&self) -> Result<()> {
        loop {
            let out = self.kept().record.out.clone();
            let mut waits = out.waits(&*self.hub);
            let came = tokio::select! {
                Some(came) = waits.next() => came?,
                () = self.more.notified() => continue,
            };
            let appended = self.write(false, |r| {
                let entry = r.out.came(&came);
                let found = entry.is_some();
                entry.into_iter().for_each(|e| r.push(e));
                found
            });
            if appended.await? {
                return Ok(());
            }
        }
    }
}
