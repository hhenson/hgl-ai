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

/// The most bytes of an input that the lane's document has itself. That document has one
/// limit for all its entries.
const HERE: usize = 4 << 10;

/// A message, kept whole: the hub's streams let it go with its age, and a lane can be held
/// for longer.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Input {
    Here(Value),
    /// In a document of its own, which goes once the entry is done.
    Doc(String),
}

impl Input {
    /// `name`, the document's, is of this one input: where it exists, it was written before.
    pub async fn keep(hub: &dyn Hub, name: String, value: Value) -> Result<Self> {
        if value.to_string().len() <= HERE {
            return Ok(Self::Here(value));
        }
        match hub.doc_create(&name, value).await {
            Ok(_) | Err(HubError::Conflict { .. }) => Ok(Self::Doc(name)),
            Err(e) => Err(e),
        }
    }
}

/// A message with what its bytes do not say.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Whole {
    pub input: Input,
    pub place: Place,
    pub at: Option<Time>,
}

impl Whole {
    async fn message(self, hub: &dyn Hub) -> Result<Message> {
        let value = match self.input {
            Input::Here(value) => value,
            Input::Doc(name) => {
                let doc = hub.doc_get(&name).await?;
                let gone = || HubError::Invalid(format!("{name} is gone"));
                doc.ok_or_else(gone)?.value
            }
        };
        let place = match self.at {
            Some(at) => self.place.with_accepted_at(at),
            None => self.place,
        };
        Message::decode(value.to_string().as_bytes(), place).map_err(HubError::Invalid)
    }
}

/// A cause as the document has it.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Entry {
    Message(Whole),
    Answer {
        ask: String,
        reply: Option<Whole>,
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
    /// The document of its own that it has its input in.
    pub fn doc(self) -> Option<String> {
        let kept = match self {
            Self::Message(kept) => kept,
            Self::Answer { reply, .. } => reply?,
            _ => return None,
        };
        match kept.input {
            Input::Doc(name) => Some(name),
            Input::Here(_) => None,
        }
    }

    /// With what the document has by its name alone.
    pub async fn cause(self, hub: &dyn Hub) -> Result<Cause> {
        Ok(match self {
            Entry::Message(kept) => Cause::Message(kept.message(hub).await?),
            Entry::Answer { ask, reply } => {
                let answer = match reply {
                    Some(kept) => Answer::Reply(Box::new(kept.message(hub).await?)),
                    None => Answer::NoAnswer { id: ask.clone() },
                };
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
