//! What the steps of a lane are for, as they get it and as the lane's document has it.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::clock::Time;
use crate::hub::{Answer, Doc, Hub, HubError, Message, Place, Result, Revision};

/// What a step of a lane is for.
// Each is made once and moved into its step.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq)]
pub enum Cause {
    /// A message that the unit consumed.
    Message(Message),
    /// What came of [`Effect::Ask`]; `ask`: its id.
    Answer { ask: String, answer: Answer },
    /// The time of [`Effect::Wake`].
    Wake { tag: String },
    /// The document of [`Effect::Watch`] as it is now: several writes can give one entry. One
    /// that was deleted has no revision ([`Doc::is_deleted`]).
    Changed { tag: String, doc: Doc },
    /// [`Effect::Hand`] of the lane `from`.
    Handed {
        from: String,
        tag: String,
        body: Value,
    },
}

/// A cause as the document has it: of an event or a note the place alone.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Entry {
    Message {
        place: Place,
        id: String,
    },
    /// Whole: the hub keeps only the last reply of a subject.
    Answer {
        ask: String,
        reply: Option<(Value, Place, Option<Time>)>,
    },
    Wake {
        tag: String,
    },
    Changed {
        tag: String,
        doc: String,
    },
    Handed {
        from: String,
        tag: String,
        body: Value,
    },
}

impl Entry {
    /// Read what the document names by its place or its name alone.
    pub async fn cause(self, hub: &dyn Hub) -> Result<Cause> {
        Ok(match self {
            Entry::Message { place, id } => {
                let found = hub.read_at(&place).await?.filter(|m| m.env.id == id);
                let gone = || HubError::Invalid(format!("{id} is no longer at {place}"));
                Cause::Message(found.ok_or_else(gone)?)
            }
            Entry::Answer { ask, reply: None } => Cause::Answer {
                answer: Answer::NoAnswer { id: ask.clone() },
                ask,
            },
            Entry::Answer {
                ask,
                reply: Some((message, place, at)),
            } => {
                let place = match at {
                    Some(at) => place.with_accepted_at(at),
                    None => place,
                };
                let reply = Message::decode(message.to_string().as_bytes(), place)
                    .map_err(|e| HubError::Invalid(format!("the reply to {ask}: {e}")))?;
                let answer = Answer::Reply(Box::new(reply));
                Cause::Answer { ask, answer }
            }
            Entry::Wake { tag } => Cause::Wake { tag },
            Entry::Changed { tag, doc: name } => {
                let doc = hub.doc_get(&name).await?;
                let doc = doc.unwrap_or_else(|| Doc {
                    name,
                    value: Value::Null,
                    revision: Revision(0),
                    created: hub.clock().now(),
                });
                Cause::Changed { tag, doc }
            }
            Entry::Handed { from, tag, body } => Cause::Handed { from, tag, body },
        })
    }
}
