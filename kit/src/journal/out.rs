//! What a lane has to send and what it waits for: the part `out` of its document.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::cause::Entry;
use super::effect::Effect;
use super::record::{load, prefix, put};
use crate::clock::Time;
use crate::hub::{Draft, Hub, HubError, Message, Place, Result, Revision, Seat};

/// For so long after its commit an effect is sent again under its id alone: an hour less
/// than the hub's duplicate window, as the time of a commit is that of this host's clock.
pub(super) const WINDOW: chrono::Duration = chrono::Duration::hours(23);

/// From [`WINDOW`] to here the hub's streams say whether it was sent: an hour less than they
/// keep a message. Past it nothing does.
pub(super) const HORIZON: chrono::Duration = chrono::Duration::hours(14 * 24 - 1);

const _: () = {
    use crate::testing::layout::{DUPLICATE_WINDOW, MAX_AGE};
    assert!(WINDOW.num_seconds() as u64 + 3600 == DUPLICATE_WINDOW.as_secs());
    assert!(HORIZON.num_seconds() as u64 + 3600 == MAX_AGE.as_secs());
};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[allow(clippy::large_enum_variant)]
enum To {
    Publish(Draft),
    Note {
        to: Seat,
        note: Draft,
    },
    Hand {
        lane: String,
        tag: String,
        body: Value,
    },
    /// Delete the document of an input whose entry is done.
    Discard(String),
}

/// One effect that no write since says is sent.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Unsent {
    /// Its own in the lane's epoch. They rise.
    pub number: u64,
    /// When it was committed.
    at: Time,
    to: To,
}

/// What a send came to.
pub(super) enum Outcome {
    Sent(Option<Place>),
    /// It may have been sent, and nothing says so any more: it is not sent again.
    Unknown(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Asked {
    pub number: u64,
    pub request: Draft,
    pub until: Time,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Woken {
    pub tag: String,
    pub at: Time,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Watched {
    pub tag: String,
    pub doc: String,
    /// The last revision given; 0 of a document that is gone.
    pub seen: Revision,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Out {
    unsent: Vec<Unsent>,
    pub(super) asks: Vec<Asked>,
    pub(super) wakes: Vec<Woken>,
    pub(super) watches: Vec<Watched>,
    /// The last number given.
    last: u64,
}

impl Out {
    fn push(&mut self, to: To, at: Time) -> u64 {
        self.last += 1;
        let number = self.last;
        self.unsent.push(Unsent { number, at, to });
        number
    }

    /// The number of `effect`, where it is one to send.
    pub(super) fn add(&mut self, effect: Effect, now: Time) -> Option<u64> {
        let to = match effect {
            Effect::Publish(draft) => To::Publish(draft),
            Effect::Note { to, note } => To::Note { to, note },
            Effect::Hand { lane, tag, body } => To::Hand { lane, tag, body },
            Effect::Ask { request, until } => {
                self.last += 1;
                let number = self.last;
                self.asks.push(Asked {
                    number,
                    request,
                    until,
                });
                return None;
            }
            Effect::Wake { tag, at } => {
                self.wakes.retain(|w| w.tag != tag);
                self.wakes.push(Woken { tag, at });
                return None;
            }
            Effect::Watch { tag, doc } => {
                self.watches.retain(|w| w.tag != tag);
                let seen = Revision(0);
                self.watches.push(Watched { tag, doc, seen });
                return None;
            }
        };
        Some(self.push(to, now))
    }

    pub(super) fn discard(&mut self, doc: String, now: Time) {
        self.push(To::Discard(doc), now);
    }

    pub(super) fn sent(&mut self, numbers: &HashSet<u64>) {
        self.unsent.retain(|u| !numbers.contains(&u.number));
    }

    pub(super) fn unsent(&self, sent: &HashSet<u64>) -> Vec<Unsent> {
        let unsent = self.unsent.iter().filter(|u| !sent.contains(&u.number));
        unsent.cloned().collect()
    }

    /// The ids under which something is still to send or asked.
    pub(super) fn ids(&self, sent: &HashSet<u64>) -> HashSet<String> {
        let unsent = self.unsent.iter().filter(|u| !sent.contains(&u.number));
        let drafts = unsent.filter_map(|u| match &u.to {
            To::Publish(draft) | To::Note { note: draft, .. } => Some(draft),
            To::Hand { .. } | To::Discard(_) => None,
        });
        let asks = self.asks.iter().map(|a| &a.request);
        drafts.chain(asks).filter_map(|d| d.id.clone()).collect()
    }

    /// Whether a hand to `lane`, of `number` or before, may still be sent again.
    pub(super) fn owes(&self, lane: &str, number: u64) -> bool {
        let to = |u: &Unsent| matches!(&u.to, To::Hand { lane: l, .. } if l == lane);
        self.unsent.iter().any(|u| u.number <= number && to(u))
    }

    /// Drop all that is waited for.
    pub(super) fn forget(&mut self) {
        self.asks.clear();
        self.wakes.clear();
        self.watches.clear();
    }
}

impl Unsent {
    /// Send it from the lane `key` of `unit`, in its `epoch`.
    pub(super) async fn send(
        &self,
        hub: &dyn Hub,
        (unit, key, epoch): (&str, &str, &str),
    ) -> Result<Outcome> {
        let (draft, to) = match &self.to {
            To::Publish(draft) => (draft, None),
            To::Note { to, note } => (note, Some(to)),
            To::Hand { lane, tag, body } => {
                let entry = Entry::Handed {
                    from: key.to_owned(),
                    tag: tag.clone(),
                    body: body.clone(),
                };
                let name = format!("{}{lane}", prefix(unit));
                hand(hub, &name, entry, key, (epoch.to_owned(), self.number)).await?;
                return Ok(Outcome::Sent(None));
            }
            To::Discard(doc) => {
                if let Some(found) = hub.doc_get(doc).await? {
                    hub.doc_delete(doc, found.revision).await?;
                }
                return Ok(Outcome::Sent(None));
            }
        };
        let age = hub.clock().now() - self.at;
        if age >= WINDOW {
            let id = draft.id.as_deref().unwrap_or_default();
            let what = format!("{} {id}", draft.kind);
            match hub.fetch(id).await? {
                Some(m) if is_of(hub, &m, draft, to) => return Ok(Outcome::Sent(Some(m.place))),
                Some(m) => {
                    let why = format!("{what}: another message has its id, at {}", m.place);
                    return Ok(Outcome::Unknown(why));
                }
                None if age >= HORIZON => {
                    let why = format!("{what}: too old to tell whether it was sent");
                    return Ok(Outcome::Unknown(why));
                }
                None => {}
            }
        }
        let sent = match to {
            Some(seat) => hub.send_note_to(seat, draft.clone()).await?,
            None => hub.publish(draft.clone()).await?,
        };
        Ok(Outcome::Sent(Some(sent.place)))
    }
}

/// Whether `m` is what `draft` sends: an id alone can be of another message.
fn is_of(hub: &dyn Hub, m: &Message, draft: &Draft, to: Option<&Seat>) -> bool {
    m.env.sender == hub.identity()
        && m.env.kind == draft.kind
        && m.env.recipient().as_ref() == to
        && m.body == draft.body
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
