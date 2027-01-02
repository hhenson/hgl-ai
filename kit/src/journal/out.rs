//! What a lane has to send and what it waits for: the part `out` of its document.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::cause::Entry;
use super::effect::Effect;
use super::record::{load, prefix, put};
use crate::clock::Time;
use crate::hub::{Doc, Draft, Hub, HubError, Place, Result, Revision, Seat};

/// For so long after its commit an effect is sent again under its id alone: an hour less
/// than the hub's duplicate window, as the time of a commit is that of this host's clock.
pub(super) const WINDOW: chrono::Duration = chrono::Duration::hours(23);

/// For so long an ask may wait: five minutes less than the shortest time an installed hub
/// keeps a reply and knows a repeated request ([`crate::testing::layout::MIN_REPLY_AGE`],
/// 10 minutes), so a replay before `until` never runs the request twice.
pub(super) const ASK_WINDOW: chrono::Duration = chrono::Duration::minutes(5);

/// From [`WINDOW`] to here the hub's streams say whether it was sent: an hour less than they
/// keep a message. Past it nothing does, and the effect is in doubt.
pub(super) const HORIZON: chrono::Duration = chrono::Duration::hours(14 * 24 - 1);

const _: () = {
    use crate::testing::layout::{DUPLICATE_WINDOW, MAX_AGE, MIN_REPLY_AGE};
    assert!(WINDOW.num_seconds() as u64 + 3600 == DUPLICATE_WINDOW.as_secs());
    assert!(HORIZON.num_seconds() as u64 + 3600 == MAX_AGE.as_secs());
    assert!(ASK_WINDOW.num_seconds() as u64 + 300 == MIN_REPLY_AGE.as_secs());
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
    /// Delete the document of an input whose entry is done, or never came to be.
    Discard(String),
}

/// One effect that no write since says is sent.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Unsent {
    /// Its own in the lane's epoch. They rise.
    pub number: u64,
    /// When it was committed, or found to be still to send.
    pub at: Time,
    to: To,
}

/// What a send came to.
pub(super) enum Outcome {
    Sent(Option<Place>),
    /// It may have been sent, and nothing says so any more: it is not sent again.
    Unknown(String),
}

/// The effect that holds the lane, as nothing tells whether it was sent.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Doubt {
    number: u64,
    pub why: String,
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

/// What a watch last saw of its document: a recreated bucket starts its revisions at 1
/// again, and a restored store can reuse a revision with the same bucket creation time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Seen {
    /// 0 of a document that is gone or has never been seen.
    pub revision: Revision,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bucket: Option<Time>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<Time>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest: Option<String>,
}

impl Default for Seen {
    fn default() -> Self {
        Self {
            revision: Revision(0),
            bucket: None,
            at: None,
            digest: None,
        }
    }
}

impl Seen {
    pub(super) fn of(doc: &Doc, bucket: Time) -> Self {
        if doc.is_deleted() {
            return Self::default();
        }
        let bytes = serde_json::to_vec(&doc.value).unwrap_or_default();
        let digest = crate::adaptor::stamp::sha256_hex(&bytes);
        Self {
            revision: doc.revision,
            bucket: Some(bucket),
            at: Some(doc.created),
            digest: Some(digest),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Watched {
    pub tag: String,
    pub doc: String,
    /// What was last given; default (revision 0) of a document that is gone.
    pub seen: Seen,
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
    pub(super) doubt: Option<Doubt>,
    /// The documents of inputs that are being written, and of no entry yet.
    pub(super) inputs: Vec<String>,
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
                let seen = Seen::default();
                self.watches.push(Watched { tag, doc, seen });
                return None;
            }
        };
        Some(self.push(to, now))
    }

    pub(super) fn discard(&mut self, doc: String, now: Time) {
        self.push(To::Discard(doc), now);
    }

    /// The input `doc` has its entry, or else goes.
    pub(super) fn settle_input(&mut self, doc: &str, used: bool, now: Time) {
        let Some(at) = self.inputs.iter().position(|d| d == doc) else {
            return;
        };
        let doc = self.inputs.remove(at);
        if !used {
            self.discard(doc, now);
        }
    }

    /// Nothing tells whether `one` was sent, unless somebody said so meanwhile.
    pub(super) fn set_doubt(&mut self, one: &Unsent, why: &str) {
        let same = |u: &Unsent| (u.number, u.at) == (one.number, one.at);
        if self.unsent.iter().any(same) {
            let (number, why) = (one.number, why.to_owned());
            self.doubt = Some(Doubt { number, why });
        }
    }

    pub(super) fn doubted(&self) -> Option<Effect> {
        let number = self.doubt.as_ref()?.number;
        let one = self.unsent.iter().find(|u| u.number == number)?;
        match one.to.clone() {
            To::Publish(draft) => Some(Effect::Publish(draft)),
            To::Note { to, note } => Some(Effect::Note { to, note }),
            To::Hand { .. } | To::Discard(_) => None,
        }
    }

    pub(super) fn resolve(&mut self, sent: bool, now: Time) {
        let Some(Doubt { number, .. }) = self.doubt.take() else {
            return;
        };
        self.unsent.retain(|u| !sent || u.number != number);
        // Its id counts anew from here.
        let still = self.unsent.iter_mut().find(|u| u.number == number);
        still.into_iter().for_each(|u| u.at = now);
    }

    pub(super) fn sent(&mut self, numbers: &HashSet<u64>) {
        self.unsent.retain(|u| !numbers.contains(&u.number));
    }

    pub(super) fn unsent(&self, sent: &HashSet<u64>) -> Vec<Unsent> {
        let unsent = self.unsent.iter().filter(|u| !sent.contains(&u.number));
        unsent.cloned().collect()
    }

    /// The asks that may go out: each has its turn after what was committed before it.
    pub(super) fn due(&self, sent: &HashSet<u64>) -> Vec<Asked> {
        let message = |u: &&Unsent| !matches!(u.to, To::Discard(_));
        let unsent = self.unsent.iter().filter(|u| !sent.contains(&u.number));
        let first = unsent.filter(message).map(|u| u.number).min();
        let due = |a: &&Asked| first.is_none_or(|first| a.number < first);
        self.asks.iter().filter(due).cloned().collect()
    }

    pub(super) fn asked(&self) -> HashSet<String> {
        let ids = self.asks.iter().filter_map(|a| a.request.id.clone());
        ids.collect()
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
    pub(super) fn handed_lane(&self) -> Option<&str> {
        match &self.to {
            To::Hand { lane, .. } => Some(lane),
            _ => None,
        }
    }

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
                discard(hub, doc).await?;
                return Ok(Outcome::Sent(None));
            }
        };
        let age = hub.clock().now() - self.at;
        if age >= WINDOW {
            let id = draft.id.as_deref().unwrap_or_default();
            let what = format!("{} {id}", draft.kind);
            let unknown = |why| Ok(Outcome::Unknown(format!("{what}: {why}")));
            match hub.fetch(id).await {
                // The journal gave it this id alone.
                Ok(Some(m)) => return Ok(Outcome::Sent(Some(m.place))),
                Ok(None) if age >= HORIZON => {
                    return unknown("too old to tell whether it was sent");
                }
                Ok(None) => {}
                Err(HubError::Denied { .. }) => {
                    return unknown("the unit may not read whether it was sent");
                }
                Err(e) => return Err(e),
            }
        }
        let sent = match to {
            Some(seat) => hub.send_note_to(seat, draft.clone()).await?,
            None => hub.publish(draft.clone()).await?,
        };
        Ok(Outcome::Sent(Some(sent.place)))
    }
}

/// Leave no document `doc`, also where its one create is still on its way to the hub, as of
/// an owner that was stopped: the deletion that this leaves refuses it.
async fn discard(hub: &dyn Hub, doc: &str) -> Result<()> {
    let found = match hub.doc_get(doc).await? {
        Some(found) => Some(found.revision),
        None => match hub.doc_create_new(doc, Value::Null).await {
            Ok(made) => Some(made),
            // It came meanwhile, or is deleted already.
            Err(HubError::Conflict { .. }) => hub.doc_get(doc).await?.map(|d| d.revision),
            Err(e) => return Err(e),
        },
    };
    match found {
        Some(revision) => hub.doc_delete(doc, revision).await,
        None => Ok(()),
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
