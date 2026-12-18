//! The hub: one trait and its types (design/v3/3-contracts.md, kit).
//!
//! Names are the contracts' own: an event is published on `evt.<unit>.<name>`, a note
//! goes to `note.<seat>` with the kind `note.<kind>`, a request is `req.<unit>.<name>`
//! and a document is `doc.<unit>.<key>`. The kit stamps the envelope; the hub checks
//! the sender. Every message comes at least once, with its place, and the reader
//! acknowledges it after it has published its result.

use std::fmt;
use std::sync::Arc;

use async_trait::async_trait;
use futures::stream::BoxStream;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::clock::{Clock, Time};

pub mod cred;
pub mod memory;
pub mod nats;

/// The envelope's major version: `contracts/common/envelope.v1`.
pub const ENVELOPE_V: u32 = 1;

/// What every message carries (`contracts/common/envelope.v1`). A reader ignores
/// what it does not know; `extra` keeps it, so a message set aside is kept whole.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Envelope {
    pub id: String,
    /// `evt.builder.built`, `req.rules.set`, `note.assign`, `reply`.
    pub kind: String,
    /// The major version of the message's contract.
    pub v: u32,
    /// The sender's clock, for a person to read. It orders nothing: the place does.
    pub time: Time,
    /// The hub identity that published; the hub checks it.
    pub sender: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub about: Option<About>,
    /// A note's seat.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    /// Stamped by the bridge on a role's message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seat: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    /// A request: the time until which its sender waits. One received later is refused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<Time>,
    /// A request: the subject that its reply returns on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// What a message is about: a repository, an issue or pull request, a head; for a
/// `moved` note, the note that it names.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct About {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// A message's place in the hub's stream: a number that only rises and that no two
/// messages of one stream share. Events are one stream, notes another, requests a third.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Place(pub u64);

/// A document's revision. It only rises; a put names the one it read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Revision(pub u64);

impl fmt::Display for Place {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl fmt::Display for Revision {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// A message as a reader gets it: `{"env": ..., "body": ...}` and the place the hub gave.
#[derive(Debug, Clone, PartialEq)]
pub struct Message {
    pub env: Envelope,
    pub body: Value,
    pub place: Place,
}

/// The form on the hub: the place is the hub's and is not in the bytes.
#[derive(Serialize, Deserialize)]
struct Wire {
    env: Envelope,
    body: Value,
}

impl Message {
    /// Decode the bytes of one message at its place.
    pub fn decode(bytes: &[u8], place: Place) -> Result<Self, String> {
        let Wire { env, body } = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
        Ok(Self { env, body, place })
    }

    /// `{"env": ..., "body": ...}`.
    pub fn to_json(&self) -> Value {
        serde_json::to_value(Wire {
            env: self.env.clone(),
            body: self.body.clone(),
        })
        .expect("a message is JSON")
    }

    pub fn encode(&self) -> Vec<u8> {
        serde_json::to_vec(&self.to_json()).expect("a message is JSON")
    }
}

/// What a sender gives; the kit stamps the rest of the envelope.
#[derive(Debug, Clone, PartialEq)]
pub struct Draft {
    pub kind: String,
    pub v: u32,
    /// `None`: a new id. The same id publishes once, and asks a request again.
    pub id: Option<String>,
    pub about: Option<About>,
    pub seat: Option<String>,
    pub role: Option<String>,
    pub body: Value,
}

impl Draft {
    pub fn new(kind: impl Into<String>, body: Value) -> Self {
        Self {
            kind: kind.into(),
            v: 1,
            id: None,
            about: None,
            seat: None,
            role: None,
            body,
        }
    }

    pub fn id(mut self, id: impl Into<String>) -> Self {
        self.id = Some(id.into());
        self
    }

    pub fn v(mut self, v: u32) -> Self {
        self.v = v;
        self
    }

    pub fn about(mut self, about: About) -> Self {
        self.about = Some(about);
        self
    }

    /// The seat and role of a role's message, which the bridge stamps.
    pub fn from_seat(mut self, seat: impl Into<String>, role: impl Into<String>) -> Self {
        self.seat = Some(seat.into());
        self.role = Some(role.into());
        self
    }

    /// Stamp the envelope: the id, the time from `clock` and the sender.
    pub fn stamp(self, sender: &str, clock: &dyn Clock) -> (Envelope, Value) {
        let env = Envelope {
            id: self.id.unwrap_or_else(new_id),
            kind: self.kind,
            v: self.v,
            time: clock.now(),
            sender: sender.to_owned(),
            about: self.about,
            to: None,
            seat: self.seat,
            role: self.role,
            until: None,
            reply: None,
            extra: Map::new(),
        };
        (env, self.body)
    }
}

/// A fresh message id. An id never names a second message.
pub fn new_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

/// The subject that a request's reply returns on.
pub fn reply_subject(sender: &str, id: &str) -> String {
    format!("reply.{sender}.{id}")
}

/// What a publish did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Published {
    pub id: String,
    pub place: Place,
    /// The id was published before: nothing new was stored, and `place` is the first's.
    pub duplicate: bool,
}

/// The outcome of a request.
#[derive(Debug, Clone, PartialEq)]
pub enum Answer {
    /// The reply: `body` is `contracts/common/reply.v1`.
    Reply(Box<Message>),
    /// No reply came by `until`. The outcome is not known; ask again under `id`.
    NoAnswer { id: String },
}

/// A document's current value at its revision.
#[derive(Debug, Clone, PartialEq)]
pub struct Doc {
    /// `doc.<unit>.<key>`.
    pub name: String,
    pub value: Value,
    pub revision: Revision,
}

/// A message that came with an envelope the kit cannot read. It is acknowledged or set
/// aside like any other, so it never stops a reader.
#[derive(Debug, Clone, PartialEq)]
pub struct Malformed {
    pub subject: String,
    pub place: Place,
    pub bytes: Vec<u8>,
    pub reason: String,
}

/// One message given to a reader. Acknowledge it after the result is published; one
/// that is dropped or refused (`nak`) comes again.
pub struct Delivery {
    pub subject: String,
    pub message: Result<Message, Malformed>,
    acker: Box<dyn Acker>,
}

impl fmt::Debug for Delivery {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Delivery")
            .field("subject", &self.subject)
            .field("message", &self.message)
            .finish_non_exhaustive()
    }
}

impl Delivery {
    pub fn new(
        subject: String,
        message: Result<Message, Malformed>,
        acker: Box<dyn Acker>,
    ) -> Self {
        Self {
            subject,
            message,
            acker,
        }
    }

    pub fn place(&self) -> Place {
        match &self.message {
            Ok(m) => m.place,
            Err(m) => m.place,
        }
    }

    /// Done with: it is not given again.
    pub async fn ack(self) -> Result<()> {
        self.acker.ack().await
    }

    /// Not done: it comes again.
    pub async fn nak(self) -> Result<()> {
        self.acker.nak().await
    }
}

/// How one implementation acknowledges one delivery.
#[async_trait]
pub trait Acker: Send + Sync {
    async fn ack(self: Box<Self>) -> Result<()>;
    async fn nak(self: Box<Self>) -> Result<()>;
}

/// The messages of a consumer, in the order of their places, at least once each.
pub type Deliveries = BoxStream<'static, Result<Delivery>>;

/// The revisions of one document as they are written, the current one first.
pub type Revisions = BoxStream<'static, Result<Doc>>;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HubError {
    /// Exit code 10.
    #[error("the hub cannot be reached: {0}")]
    Unreachable(String),
    /// The hub refused the sender: it may not publish, write or send this.
    #[error("the hub refused {subject} from {sender}")]
    Denied { sender: String, subject: String },
    /// A put on a revision that is no longer the document's, or a create of one that is.
    #[error("{name} is not at {}", expected.map_or("none".to_owned(), |r| format!("revision {r}")))]
    Conflict {
        name: String,
        expected: Option<Revision>,
    },
    #[error("{0}")]
    Invalid(String),
}

pub type Result<T, E = HubError> = std::result::Result<T, E>;

/// The hub, as one identity has connected to it. Each implementation is one of these:
/// [`memory::MemoryHub`] for the unit tier and the hub on NATS for the rest.
#[async_trait]
pub trait Hub: Send + Sync {
    /// The identity this connection publishes as: the envelope's sender.
    fn identity(&self) -> &str;

    /// The clock that stamps the envelope and that a request's `until` is read against.
    fn clock(&self) -> Arc<dyn Clock>;

    /// Publish an event, `evt.<unit>.<name>`, once for its id.
    async fn publish(&self, event: Draft) -> Result<Published>;

    /// Send a note, of kind `note.<kind>`, to `note.<seat>`, once for its id.
    async fn send_note(&self, seat: &str, note: Draft) -> Result<Published>;

    /// Send a request, `req.<unit>.<name>`, and wait for its reply until `until`. The hub
    /// keeps it until its unit takes it. A draft with the id of an earlier request asks
    /// again: the unit answers what it did.
    async fn request(&self, request: Draft, until: Time) -> Result<Answer>;

    /// Take the requests to `unit`, `req.<unit>.>`. Each is given to one taker.
    async fn requests(&self, unit: &str) -> Result<Deliveries>;

    /// Answer a request on its envelope's `reply`; `body` is `contracts/common/reply.v1`.
    async fn answer(&self, request: &Message, body: Value) -> Result<()>;

    /// Consume the events and notes that match `filters` (`evt.builder.>`, `note.w1`),
    /// from the start of their streams, under the durable name `durable`: what was
    /// acknowledged is not given again to that name.
    async fn consume(&self, durable: &str, filters: &[String]) -> Result<Deliveries>;

    /// The event or note with the id `id`.
    async fn fetch(&self, id: &str) -> Result<Option<Message>>;

    /// `doc.<unit>.<key>` as it is now.
    async fn doc_get(&self, name: &str) -> Result<Option<Doc>>;

    /// The document as it was at `revision`, where that revision is one of its own.
    async fn doc_get_at(&self, name: &str, revision: Revision) -> Result<Option<Doc>>;

    /// Write the document only if it is still at `revision`; else [`HubError::Conflict`].
    async fn doc_put(&self, name: &str, value: Value, revision: Revision) -> Result<Revision>;

    /// Write the document only if it does not exist; else [`HubError::Conflict`].
    async fn doc_create(&self, name: &str, value: Value) -> Result<Revision>;

    /// The document's current revision, if any, and then each one that is written.
    async fn doc_watch(&self, name: &str) -> Result<Revisions>;

    /// The names of the documents under `prefix` (`doc.bridge.note.`), in order.
    async fn doc_keys(&self, prefix: &str) -> Result<Vec<String>>;
}

/// The unit a name belongs to: `evt.<unit>.x`, `req.<unit>.x`, `doc.<unit>.x`.
pub fn unit_of(name: &str) -> Option<&str> {
    let mut parts = name.splitn(3, '.');
    let (_kind, unit, rest) = (parts.next()?, parts.next()?, parts.next()?);
    (!unit.is_empty() && !rest.is_empty()).then_some(unit)
}

/// Check a name: `<kind>.<unit>.<rest>`, with tokens of letters, digits, `-` and `_`.
pub fn check_name(kind: &str, name: &str) -> Result<()> {
    let invalid = || HubError::Invalid(format!("{name:?} is not a {kind}.<unit>.<name>"));
    let rest = name
        .strip_prefix(kind)
        .and_then(|r| r.strip_prefix('.'))
        .ok_or_else(invalid)?;
    let tokens: Vec<&str> = rest.split('.').collect();
    let good = |t: &&str| {
        !t.is_empty()
            && t.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    };
    if tokens.len() < 2 || !tokens.iter().all(good) {
        return Err(invalid());
    }
    Ok(())
}

/// Whether `subject` matches a NATS-style filter: `*` one token, `>` the rest.
pub fn matches(filter: &str, subject: &str) -> bool {
    let mut f = filter.split('.');
    let mut s = subject.split('.');
    loop {
        match (f.next(), s.next()) {
            (Some(">"), Some(_)) => return true,
            (Some("*"), Some(_)) => {}
            (Some(a), Some(b)) if a == b => {}
            (None, None) => return true,
            _ => return false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert_eq!(unit_of("evt.builder.built"), Some("builder"));
        assert_eq!(unit_of("doc.bridge.note.n1"), Some("bridge"));
        assert_eq!(unit_of("evt.builder"), None);
        assert!(check_name("evt", "evt.builder.built").is_ok());
        assert!(check_name("doc", "doc.bridge.note.n-1").is_ok());
        assert!(check_name("evt", "evt.builder").is_err());
        assert!(check_name("evt", "req.builder.run").is_err());
        assert!(check_name("evt", "evt.builder.>").is_err());
        assert!(check_name("evt", "evt..x").is_err());
    }

    #[test]
    fn filters() {
        assert!(matches("evt.>", "evt.builder.built"));
        assert!(matches("evt.*.up", "evt.builder.up"));
        assert!(!matches("evt.*.up", "evt.builder.built"));
        assert!(matches("note.w1", "note.w1"));
        assert!(!matches("note.w1", "note.w12"));
        assert!(!matches("evt.>", "evt"));
    }

    #[test]
    fn a_message_keeps_what_it_does_not_know() {
        let text = r#"{"env":{"id":"a","kind":"evt.x.y","v":1,"time":"2026-12-18T00:00:00Z",
            "sender":"x","about":{"repo":"r","later":1},"later":true},"body":{"n":1}}"#;
        let m = Message::decode(text.as_bytes(), Place(4)).unwrap();
        assert_eq!(m.env.extra["later"], Value::Bool(true));
        assert_eq!(m.env.about.as_ref().unwrap().extra["later"], 1);
        let again = Message::decode(&m.encode(), Place(4)).unwrap();
        assert_eq!(again, m);
        assert!(Message::decode(b"{\"env\":{}}", Place(1)).is_err());
    }
}
