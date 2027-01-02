//! The hub: one trait and its types (design/v3/3-contracts.md, kit).
//!
//! v2's seam (`crates/bridge/src/bus.rs`: `InboxBus`, `EventBus`, `StateRead`,
//! `InboxApi`, `DeliveryApi`) renamed to the one `Hub` trait and put behind its
//! contract: a call takes an envelope and a JSON body in place of `Note`, `Event` and
//! `HostRecord`. The error, the once-for-an-id receipt, the revision and the key check
//! are `crates/bus/src/lib.rs`'s; the document calls are `crates/bus/src/state.rs`'s.
//!
//! Names are the contracts' own: an event is published on `evt.<unit>.<name>`, a note
//! goes to `note.<seat>` with the kind `note.<kind>`, a request is `req.<unit>.<name>`
//! and its reply is of kind `reply.<unit>.<name>`, a document is `doc.<unit>.<key>`.
//! The kit stamps the envelope; the hub checks the sender. Every message comes at least
//! once, with its place, and the reader acknowledges it after it has published its
//! result.

use std::fmt;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::stream::BoxStream;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::Digest;

use crate::clock::{Clock, Time, compact};

pub(crate) mod ack_wait;

tokio::task_local! {
    // The kit's own watch, which no unit's code can enter. It gets an initial absence
    // marker where the key is missing, and the hub in memory does not keep its refusal as
    // a read of the unit. The scope passes through forwarding Hub implementations.
    pub(crate) static KIT_WATCH: ();
}

pub(crate) fn watch_initial_absence(
    name: &str,
    at: Time,
    absent: bool,
    changes: Revisions,
) -> Revisions {
    use futures::StreamExt;
    if absent && KIT_WATCH.try_with(|()| ()).is_ok() {
        let marker = Doc {
            name: name.to_owned(),
            value: Value::Null,
            revision: Revision(0),
            created: at,
        };
        return futures::stream::once(async { Ok(marker) })
            .chain(changes)
            .boxed();
    }
    changes
}

pub mod cred;
mod load;
pub use load::one_minute_load;
mod held;
pub mod log;
pub mod memory;
pub mod monitor;
pub mod nats;
pub(crate) mod predecessor;
pub mod relay;
pub(crate) mod returns;
mod seat;
pub use held::{Held, HeldDocs, HeldKeys};
pub use seat::{EnvelopeSeat, Seat, SeatKind, key_token, read_key_token};

/// The streams of `contracts/common/hub.toml`.
pub const EVENTS: &str = "EVT";
pub const NOTES: &str = "NOTE";

fn is_token(t: &str) -> bool {
    let ok = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
    !t.is_empty() && t.chars().all(ok)
}

fn check_durable(durable: &str) -> Result<()> {
    if !is_token(durable) {
        return Err(HubError::Invalid(format!(
            "{durable:?} is not a durable name"
        )));
    }
    Ok(())
}

/// A request is read only as a delivery, so its stream is refused by place.
fn check_message_stream(place: &Place) -> Result<()> {
    if ![EVENTS, NOTES].contains(&place.stream.as_str()) {
        return Err(HubError::Invalid(format!(
            "{:?} is not a message stream",
            place.stream
        )));
    }
    Ok(())
}

/// Zero would be no limit at all.
fn check_limit(what: &str, limit: std::time::Duration) -> Result<()> {
    if limit.is_zero() {
        return Err(HubError::Invalid(format!("{what} of a note reader is 0")));
    }
    Ok(())
}

/// The filters of an inbox of `seat` that ends after `idle`.
fn expiring_note_filters(seat: &Seat, idle: std::time::Duration) -> Result<Vec<String>> {
    check_limit("the idle time", idle)?;
    seat.note_filters().map_err(HubError::Invalid)
}

/// The filters of an inbox of the control seat `name` that ends after `idle`.
fn expiring_control_filters(name: &str, idle: std::time::Duration) -> Result<Vec<String>> {
    check_limit("the idle time", idle)?;
    control_inbox_filters(name)
}

fn check_inbox_filters(durable: &str, existing: &[String], wanted: &[String]) -> Result<()> {
    // An inbox has at most three subjects, each distinct.
    if existing.len() != wanted.len() || !wanted.iter().all(|f| existing.contains(f)) {
        return Err(HubError::Invalid(format!(
            "note durable {durable} has different recipient filters"
        )));
    }
    Ok(())
}

/// The note subjects of a control seat and of all its topics.
pub fn control_inbox_filters(name: &str) -> Result<Vec<String>> {
    let seat = Seat::Control { name: name.into() };
    let mut filters = seat.note_filters().map_err(HubError::Invalid)?;
    let token = key_token(name).map_err(HubError::Invalid)?;
    filters.push(format!("note.topic.{token}.*.*"));
    Ok(filters)
}

/// An optional field of a type: absent is `None`; `null` is not of the type, and is refused.
pub(crate) fn some<'de, D, T>(d: D) -> std::result::Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(d).map(Some)
}

/// What every message carries (`contracts/common/envelope.v1`). A reader ignores
/// what it does not know; `extra` keeps it, so a message set aside is kept whole.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Envelope {
    pub id: String,
    /// `evt.builder.built`, `req.rules.set`, `reply.rules.set`, `note.assign`.
    pub kind: String,
    /// The major version of the body's contract.
    pub v: u32,
    /// The sender's time, `YYYYMMDDTHHMMSSZ`. It orders nothing.
    #[serde(with = "compact")]
    pub time: Time,
    /// The hub identity that published; the hub checks it.
    pub sender: String,
    #[serde(
        default,
        deserialize_with = "some",
        skip_serializing_if = "Option::is_none"
    )]
    pub about: Option<About>,
    /// A note for a control seat.
    #[serde(
        default,
        deserialize_with = "some",
        skip_serializing_if = "Option::is_none"
    )]
    pub to: Option<String>,
    /// A note for a worker or topic.
    #[serde(
        default,
        deserialize_with = "some",
        skip_serializing_if = "Option::is_none"
    )]
    pub to_parts: Option<EnvelopeSeat>,
    /// A control seat, stamped by the bridge on a role's message.
    #[serde(
        default,
        deserialize_with = "some",
        skip_serializing_if = "Option::is_none"
    )]
    pub seat: Option<String>,
    /// A worker or topic, stamped by the bridge.
    #[serde(
        default,
        deserialize_with = "some",
        skip_serializing_if = "Option::is_none"
    )]
    pub seat_parts: Option<EnvelopeSeat>,
    #[serde(
        default,
        deserialize_with = "some",
        skip_serializing_if = "Option::is_none"
    )]
    pub account: Option<String>,
    #[serde(
        default,
        deserialize_with = "some",
        skip_serializing_if = "Option::is_none"
    )]
    pub model: Option<String>,
    #[serde(
        default,
        deserialize_with = "some",
        skip_serializing_if = "Option::is_none"
    )]
    pub role: Option<String>,
    /// The instance a request names, if any.
    #[serde(
        default,
        deserialize_with = "some",
        skip_serializing_if = "Option::is_none"
    )]
    pub host: Option<String>,
    /// Set only by the hub on delivery from the unit's private pass subject.
    #[serde(skip)]
    pub(crate) passed: bool,
    /// Original REQ sequence carried privately on a pass. An older program passes none.
    #[serde(skip)]
    pub(crate) origin: Option<u64>,
    /// Original REQ acceptance time carried privately on a pass. An older program passes none.
    #[serde(skip)]
    pub(crate) origin_accepted_at: Option<Time>,
    /// Of a request that is passed: how often its choice of host was changed. Each choice
    /// has a copy of its own at the hub, which stores one pass once. Never sent.
    #[serde(skip)]
    pub(crate) moves: u32,
    /// Of a passed copy: when the hub took the original. Set by the service, never sent.
    #[serde(skip)]
    original: OriginalTime,
    /// A request: the time until which its sender waits. One received later is refused.
    #[serde(
        default,
        with = "compact::option",
        skip_serializing_if = "Option::is_none"
    )]
    pub until: Option<Time>,
    /// A request: the subject that its reply returns on.
    #[serde(
        default,
        deserialize_with = "some",
        skip_serializing_if = "Option::is_none"
    )]
    pub reply: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// Reader metadata, as the time in a [`Place`]: an envelope with it is the same as the one
/// without, which the hub holds.
#[derive(Debug, Clone, Copy, Default)]
struct OriginalTime(Option<Time>);

impl PartialEq for OriginalTime {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

/// What a message is about: a repository, an issue or pull request, a head; for a
/// `moved` note, the note that it names.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct About {
    #[serde(
        default,
        deserialize_with = "some",
        skip_serializing_if = "Option::is_none"
    )]
    pub repo: Option<String>,
    #[serde(
        default,
        deserialize_with = "some",
        skip_serializing_if = "Option::is_none"
    )]
    pub issue: Option<u64>,
    #[serde(
        default,
        deserialize_with = "some",
        skip_serializing_if = "Option::is_none"
    )]
    pub pr: Option<u64>,
    #[serde(
        default,
        deserialize_with = "some",
        skip_serializing_if = "Option::is_none"
    )]
    pub head: Option<String>,
    #[serde(
        default,
        deserialize_with = "some",
        skip_serializing_if = "Option::is_none"
    )]
    pub note: Option<String>,
    /// A note: the id of the ask that it answers.
    #[serde(
        default,
        deserialize_with = "some",
        skip_serializing_if = "Option::is_none"
    )]
    pub ask: Option<String>,
    /// A note: the id of the coordinator's decision that it carries out.
    #[serde(
        default,
        deserialize_with = "some",
        skip_serializing_if = "Option::is_none"
    )]
    pub step: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Envelope {
    /// Whom a note is for, in either envelope form.
    pub fn recipient(&self) -> Option<Seat> {
        self.to_parts
            .as_ref()
            .map(|parts| parts.seat.clone())
            .or_else(|| self.to.clone().map(|name| Seat::Control { name }))
    }

    /// Whose role sent the message. The publishing hub identity is `sender`.
    pub fn from_seat(&self) -> Option<Seat> {
        self.seat_parts
            .as_ref()
            .map(|parts| parts.seat.clone())
            .or_else(|| self.seat.clone().map(|name| Seat::Control { name }))
    }

    /// All that its sender fixed: not its clock, its wait or its inbox. A request asked
    /// again under its id is the same request only where this is the same.
    pub fn fixed(&self) -> Value {
        let mut env = serde_json::to_value(self).unwrap_or_default();
        if let Some(e) = env.as_object_mut() {
            for field in ["time", "until", "reply"] {
                e.remove(field);
            }
        }
        env
    }

    /// `envelope.v1`'s rules, which serde's types do not hold: each pattern and minimum.
    pub fn check(&self) -> Result<(), String> {
        let bad = |field: &str, value: &dyn fmt::Debug| Err(format!("env.{field} {value:?}"));
        if !is_id(&self.id) {
            return bad("id", &self.id);
        }
        if !is_kind(&self.kind) {
            return bad("kind", &self.kind);
        }
        if self.v < 1 {
            return bad("v", &self.v);
        }
        if !is_sender(&self.sender) {
            return bad("sender", &self.sender);
        }
        if let Some(host) = &self.host
            && (!self.kind.starts_with("req.") || !is_host(host))
        {
            return bad("host", host);
        }
        for (field, name, parts) in [
            ("to", &self.to, &self.to_parts),
            ("seat", &self.seat, &self.seat_parts),
        ] {
            if let Some(v) = name
                && !is_seat(v)
            {
                return bad(field, v);
            }
            if let Some(EnvelopeSeat { seat, .. }) = parts {
                if name.is_some() || matches!(seat, Seat::Control { .. }) {
                    return Err(format!(
                        "env.{field}_parts requires a worker or topic and no {field}"
                    ));
                }
                seat.check()
                    .map_err(|e| format!("env.{field}_parts: {e}"))?;
            }
        }
        if self.to_parts.is_some() && !self.kind.starts_with("note.") {
            return Err("env.to_parts requires a note".into());
        }
        if let Some(parts) = &self.seat_parts {
            if self.role.is_none() {
                return Err("env.seat_parts requires a role".into());
            }
            if matches!(&parts.seat, Seat::Worker { role, .. } if role == "pin")
                && (self.account.is_some() || self.model.is_some())
            {
                return Err("a pin worker has no account or model".into());
            }
        }
        match (&self.account, &self.model) {
            (None, None) => {}
            (Some(account), Some(model)) => {
                if !is_seat(account) {
                    return bad("account", account);
                }
                if !is_model(model) {
                    return bad("model", model);
                }
            }
            _ => return Err("env.account and env.model must appear together".into()),
        }
        if let Some(role) = &self.role
            && !(token(role, 32, |c, first| {
                c.is_ascii_lowercase() || (!first && c == '-')
            }))
        {
            return bad("role", role);
        }
        if let Some(reply) = &self.reply
            && !(1..=256).contains(&reply.chars().count())
        {
            return bad("reply", reply);
        }
        if let Some(about) = &self.about {
            about.check()?;
        }
        Ok(())
    }
}

impl About {
    /// `envelope.v1`'s rules for `about`.
    pub fn check(&self) -> Result<(), String> {
        let bad = |field: &str, value: &dyn fmt::Debug| Err(format!("env.about.{field} {value:?}"));
        if let Some(repo) = &self.repo
            && !is_repo(repo)
        {
            return bad("repo", repo);
        }
        for (field, n) in [("issue", self.issue), ("pr", self.pr)] {
            if n == Some(0) {
                return bad(field, &0);
            }
        }
        if let Some(head) = &self.head
            && !is_head(head)
        {
            return bad("head", head);
        }
        for (field, id) in [
            ("note", &self.note),
            ("ask", &self.ask),
            ("step", &self.step),
        ] {
            if let Some(id) = id
                && !is_id(id)
            {
                return bad(field, id);
            }
        }
        Ok(())
    }
}

/// `s` is 1 to `max` characters, each of which `ok(c, first)` accepts.
fn token(s: &str, max: usize, ok: impl Fn(char, bool) -> bool) -> bool {
    !s.is_empty() && s.len() <= max && s.chars().enumerate().all(|(i, c)| ok(c, i == 0))
}

/// A message id: `^[A-Za-z0-9_-]{1,160}$`.
pub fn is_id(s: &str) -> bool {
    token(s, 160, |c, _| {
        c.is_ascii_alphanumeric() || c == '_' || c == '-'
    })
}

/// The characters of the longest hub identity.
pub(crate) const MAX_SENDER: usize = 63;

/// A hub identity: `^[a-z0-9][a-z0-9._-]{0,62}$`.
pub fn is_sender(s: &str) -> bool {
    token(s, MAX_SENDER, |c, first| {
        c.is_ascii_lowercase() || c.is_ascii_digit() || (!first && "._-".contains(c))
    })
}

/// A fleet host, one token of a per-host identity.
pub fn is_host(s: &str) -> bool {
    token(s, 32, |c, first| {
        c.is_ascii_lowercase() || c.is_ascii_digit() || (!first && c == '-')
    })
}

/// A seat: `^[a-z0-9][a-z0-9_-]{0,31}$`.
pub fn is_seat(s: &str) -> bool {
    token(s, 32, |c, first| {
        c.is_ascii_lowercase() || c.is_ascii_digit() || (!first && "_-".contains(c))
    })
}

/// A model in req.bridge.bind.
pub fn is_model(s: &str) -> bool {
    token(s, 128, |c, _| {
        c.is_ascii_alphanumeric() || "._:/+-".contains(c)
    })
}

/// A repository: `^[A-Za-z0-9_-][A-Za-z0-9._-]{0,99}$`.
pub fn is_repo(s: &str) -> bool {
    token(s, 100, |c, first| {
        c.is_ascii_alphanumeric() || "_-".contains(c) || (!first && c == '.')
    })
}

/// A head: 40 lower-case hex digits.
pub fn is_head(s: &str) -> bool {
    s.len() == 40
        && s.chars()
            .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
}

/// One token of a kind: `[a-z][a-z0-9_-]*`.
fn is_word(s: &str) -> bool {
    token(s, usize::MAX, |c, first| {
        c.is_ascii_lowercase() || (!first && (c.is_ascii_digit() || "_-".contains(c)))
    })
}

/// A kind: `evt|req|reply` and two words or more, or `note` and one.
pub fn is_kind(s: &str) -> bool {
    let mut parts = s.split('.');
    let first = parts.next().unwrap_or_default();
    let rest: Vec<&str> = parts.collect();
    let words = rest.iter().all(|w| is_word(w));
    match first {
        "evt" | "req" | "reply" => rest.len() >= 2 && words,
        "note" => rest.len() == 1 && words,
        _ => false,
    }
}

/// A message's place: its stream and a number there that only rises and that no two
/// messages of the stream share. Two places of one stream are in the hub's order.
/// Reader metadata is private. Replace `Place { stream, seq }` literals with
/// `Place::new(&stream, seq)` and patterns with `Place { stream, seq, .. }`.
/// Serialized places still contain only `stream` and `seq`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Place {
    pub stream: String,
    pub seq: u64,
    // Reader metadata. A persisted cursor or publish receipt identifies the
    // same record by stream and sequence alone.
    #[serde(skip)]
    accepted_at: Option<Time>,
}

impl Place {
    pub fn new(stream: &str, seq: u64) -> Self {
        Self {
            stream: stream.to_owned(),
            seq,
            accepted_at: None,
        }
    }

    /// Attach the hub's original timestamp when reconstructing a delivery.
    pub fn with_accepted_at(mut self, time: Time) -> Self {
        self.accepted_at = Some(time);
        self
    }

    fn key(&self) -> (&str, u64) {
        (&self.stream, self.seq)
    }
}

impl PartialEq for Place {
    fn eq(&self, other: &Self) -> bool {
        self.key() == other.key()
    }
}

impl Eq for Place {}

impl Ord for Place {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.key().cmp(&other.key())
    }
}

impl PartialOrd for Place {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl std::hash::Hash for Place {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.key().hash(state);
    }
}

impl fmt::Display for Place {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.stream, self.seq)
    }
}

/// A document's revision, the bucket's. It only rises; 0 is none.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Revision(pub u64);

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

/// The validated routing information needed to replace a reply. It omits the request
/// body and carries its binding, including any private forwarding provenance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplyTarget {
    pub(crate) kind: String,
    pub(crate) id: String,
    pub(crate) subject: String,
    pub(crate) binding: String,
    /// Original REQ sequence. `None` where an older program passed the request or saved
    /// this target: the reply then goes without one, and is heard by its binding.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) origin: Option<u64>,
    /// Original REQ acceptance time carried across a pass so an untagged reply to the same
    /// original record stays in place even if the pass was stored later.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) origin_accepted_at: Option<Time>,
    pub(crate) place: Place,
    pub(crate) about: Option<About>,
}

#[derive(Clone, Copy)]
enum ReplyWrite {
    Replace,
    IfEmpty,
    Once,
}

impl ReplyWrite {
    fn for_body(self, body: &Value) -> Self {
        if crate::way::is_late(body) {
            Self::IfEmpty
        } else {
            self
        }
    }
}

impl ReplyTarget {
    /// Whether [`Hub::answer_once`] leaves the reply that is there, to the request `seq`,
    /// stored `at`, and bound to `binding`. Where an older program wrote no sequence on
    /// either side, only the times are there to go by: any reply stored since this delivery
    /// stays (it may belong to a newer record with another body), and an untagged reply
    /// stored between the original record and a later pass stays only when its binding
    /// matches this request.
    fn answered_by(&self, seq: Option<u64>, at: Option<Time>, binding: Option<&str>) -> bool {
        match (self.origin, seq) {
            (Some(own), Some(seq)) => seq >= own,
            _ => {
                self.place.accepted_at.is_some_and(|own| at >= Some(own))
                    || (seq.is_none()
                        && binding == Some(self.binding.as_str())
                        && self.origin_accepted_at.is_some_and(|own| at >= Some(own)))
            }
        }
    }

    /// Whether this is `held`, also as an older program saved it, without the sequence.
    fn is_of(&self, held: &Self) -> bool {
        let origin = self.origin.and(held.origin);
        let origin_accepted_at = self.origin_accepted_at.and(held.origin_accepted_at);
        *self
            == Self {
                origin,
                origin_accepted_at,
                ..held.clone()
            }
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn subject(&self) -> &str {
        &self.subject
    }

    fn check_route(kind: &str, place: &Place) -> Result<()> {
        check_name("req", kind)?;
        if place.stream != memory::REQUESTS {
            return Err(HubError::Invalid(format!("{place} is not a request place")));
        }
        Ok(())
    }

    pub(crate) fn check(&self) -> Result<()> {
        Self::check_route(&self.kind, &self.place)?;
        if self.binding.len() != 64
            || !self
                .binding
                .bytes()
                .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
        {
            return Err(HubError::Invalid(format!(
                "request {} has an invalid reply binding",
                self.id
            )));
        }
        Ok(())
    }
}

/// The refusal of an ask under an id whose reply is bound to other content.
fn another_request(id: &str, kind: &str) -> HubError {
    HubError::Invalid(format!("{id} names another request to {kind}"))
}

/// The form on the hub: the place is the hub's and is not in the bytes. A message is
/// exactly `env` and `body` (`contracts/README.md`).
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Wire {
    env: Envelope,
    body: Value,
}

/// What `msg` fixed: the hex SHA-256 of its fixed envelope and its body. A request asked
/// again under its id is the same request only where this is the same.
pub(crate) fn binding(msg: &Message) -> String {
    let mut env = msg.env.fixed();
    if msg.env.passed
        && let Some(fields) = env.as_object_mut()
    {
        // Only the unit's private pass subject can attest that the asker named no host.
        fields.remove("host");
    }
    let fixed = serde_json::json!({ "env": env, "body": msg.body });
    let digest = sha2::Sha256::digest(fixed.to_string().as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// Whether a reply that carries `tag` is to the request record `seq`. One of an older
/// program carries none and is heard by its binding alone.
fn is_reply_to(tag: Option<u64>, seq: u64) -> bool {
    tag.is_none_or(|n| n == seq)
}

enum NoteTarget<'a> {
    Legacy(&'a str),
    Seat(&'a Seat),
}

impl Message {
    /// Keep enough of this request to replace its reply after the request itself is gone.
    pub fn reply_target(&self) -> Result<ReplyTarget> {
        ReplyTarget::check_route(&self.env.kind, &self.place)?;
        let subject =
            self.env.reply.clone().ok_or_else(|| {
                HubError::NoRoute(format!("request {} has no reply", self.env.id))
            })?;
        Ok(ReplyTarget {
            kind: self.env.kind.clone(),
            id: self.env.id.clone(),
            subject,
            binding: binding(self),
            origin: self
                .env
                .origin
                .or_else(|| (!self.env.passed).then_some(self.place.seq)),
            origin_accepted_at: self.env.origin_accepted_at,
            place: self.place.clone(),
            about: self.env.about.clone().map(|mut about| {
                about.extra.clear();
                about
            }),
        })
    }

    /// When the hub stored this record. Both hubs supply it on requests
    /// and replies, including redelivery. Use `place.seq` for stream order.
    /// Decoding wire bytes with a bare [`Place::new`] gives `None`.
    pub fn accepted_at(&self) -> Option<Time> {
        self.place.accepted_at
    }

    /// When the hub took the request as its asker sent it. Of a copy that the kit passed
    /// to this host that is the time of the original, and [`Self::accepted_at`] the later
    /// one of the copy; of any other record the two are the same. `None` for a copy whose
    /// original's time was not kept: of a request that only reads, or passed by an earlier
    /// kit or on a choice that an earlier kit wrote.
    pub fn original_accepted_at(&self) -> Option<Time> {
        match self.env.original.0 {
            None if !self.env.passed => self.accepted_at(),
            original => original,
        }
    }

    /// Attach the time of the original to a copy, as the service does
    /// ([`Self::original_accepted_at`]).
    pub fn with_original_accepted_at(mut self, time: Time) -> Self {
        self.env.original = OriginalTime(Some(time));
        self
    }

    /// Derive the subject and envelope from the same destination on both hubs.
    fn address_note(&mut self, target: NoteTarget<'_>) -> Result<String> {
        if !self.env.kind.starts_with("note.") || !is_kind(&self.env.kind) {
            return Err(HubError::Invalid(format!(
                "invalid note kind {:?}",
                self.env.kind
            )));
        }
        match target {
            NoteTarget::Legacy(name) => {
                if !is_seat(name) {
                    return Err(HubError::Invalid(format!("invalid seat {name:?}")));
                }
                self.env.to = Some(name.to_owned());
                Ok(format!("note.{name}"))
            }
            NoteTarget::Seat(seat) => {
                let subject = seat.note_subject().map_err(HubError::Invalid)?;
                match seat {
                    Seat::Control { name } => self.env.to = Some(name.clone()),
                    _ => self.env.to_parts = Some(seat.clone().into()),
                }
                Ok(subject)
            }
        }
    }

    pub(crate) fn decode_on(subject: &str, bytes: &[u8], place: Place) -> Result<Self, String> {
        let mut m = Self::decode(bytes, place)?;
        if let Some(parts) = &m.env.to_parts {
            if subject != parts.seat.note_subject()? {
                return Err("env.to_parts does not match the note subject".into());
            }
        } else if subject.starts_with("note.worker.") || subject.starts_with("note.topic.") {
            return Err("a worker or topic subject requires env.to_parts".into());
        } else if let Some(name) = &m.env.to
            && subject.starts_with("note.")
        {
            let control = Seat::Control { name: name.clone() };
            if !control.note_filters()?.iter().any(|s| s == subject) {
                return Err("env.to does not match the note subject".into());
            }
        }
        if let Some(host) = &m.env.host {
            m.env.passed = subject == host_subject(&m.env.kind, host, true);
        }
        Ok(m)
    }

    /// A delayed pass can still be in the duplicate window when another
    /// request under this id arrives. Include the original REQ sequence.
    fn pass_id(&self) -> String {
        format!(
            "pass-{}-{}:{}:{}",
            self.place.seq, self.env.moves, self.env.kind, self.env.id
        )
    }

    /// Only an unaddressed request of the unit itself can be passed.
    pub(crate) fn to_host(&self, host: &str) -> Result<Self> {
        check_name("req", &self.env.kind)?;
        if self.env.host.is_some()
            || !is_host(host)
            || matches!(
                self.env.kind.splitn(3, '.').nth(2),
                Some("health" | "override")
            )
        {
            return Err(HubError::Invalid(format!(
                "cannot pass {} to {host:?}",
                self.env.kind
            )));
        }
        let mut m = self.clone();
        m.env.host = Some(host.to_owned());
        m.env.passed = true;
        m.env.origin = Some(self.place.seq);
        m.env.origin_accepted_at = self.place.accepted_at;
        Ok(m)
    }

    /// Decode the bytes of one message at its place. An envelope that `envelope.v1`
    /// refuses is not read.
    pub fn decode(bytes: &[u8], place: Place) -> Result<Self, String> {
        let object = bytes.trim_ascii_start().first() == Some(&b'{');
        Self::from_wire(object, || serde_json::from_slice(bytes), place)
    }

    /// [`Message::decode`] for a message that is already JSON, such as one from an
    /// archive. It takes the value and serializes nothing. Two checks of `decode` are of
    /// its parser and not made here, so they are the caller's: a key given twice, which a
    /// [`Value`] no longer shows, and the limit on nesting.
    pub fn from_value(value: Value, place: Place) -> Result<Self, String> {
        Self::from_wire(value.is_object(), || serde_json::from_value(value), place)
    }

    /// The checks of both forms. `Wire` takes both keys, no other, and each once, but
    /// serde also reads it from an array of the two: only an object is a message.
    fn from_wire(
        object: bool,
        read: impl FnOnce() -> serde_json::Result<Wire>,
        place: Place,
    ) -> Result<Self, String> {
        if !object {
            return Err("a message is an object of `env` and `body`".into());
        }
        let Wire { env, body } = read().map_err(|e| e.to_string())?;
        env.check()?;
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

/// The tail that a publish expects of the event stream, compared in the step that stores it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpectedTail {
    pub(crate) seq: u64,
    /// The id of the event there; `None`: any.
    pub(crate) id: Option<String>,
}

/// How the id of each fence's marker starts. A reader of the stream sees the id, so
/// [`Hub::publish`] takes none that starts so: a marker sent again into a stream made again
/// would pass for the one of the fence.
const FENCE_ID: &str = "_kit-fence-";

/// A marker event at the tail of the event stream, in one lifetime of the stream
/// ([`Hub::events_fence`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventsFence {
    /// When the hub made the stream, as [`StreamState::created`] has it.
    pub created: Time,
    /// The sequence of the marker. Read up to it before the append that it guards.
    pub seq: u64,
    /// The marker's id, which the kit made for it alone.
    id: String,
}

impl EventsFence {
    /// The fence at the marker of `kind` that `sent` is the receipt of. The stream was made
    /// at `before` and at `after` as read around the send: the marker is of that lifetime
    /// only if they are the same.
    pub(crate) fn at(kind: String, sent: SendReceipt, before: Time, after: Time) -> Result<Self> {
        let seq = sent.place.seq;
        if before != after {
            return Err(HubError::Conflict {
                key: kind,
                expected: seq,
            });
        }
        Ok(Self {
            created: before,
            seq,
            id: sent.id,
        })
    }
}

/// What a sender gives; the kit stamps the rest of the envelope.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Draft {
    pub kind: String,
    pub v: u32,
    /// `None`: a new id. The same id publishes once in a day ([`Hub::publish`]), and asks
    /// a request again.
    pub id: Option<String>,
    /// Original occurrence time for a durable event. Other messages use the hub clock.
    pub event_time: Option<Time>,
    /// What the tail of the event stream has to be when appending. Only the journal writes a
    /// draft down, and it takes none that has this.
    #[serde(skip)]
    pub expected_events_tail: Option<ExpectedTail>,
    pub about: Option<About>,
    pub seat: Option<String>,
    pub seat_parts: Option<Seat>,
    pub account: Option<String>,
    pub model: Option<String>,
    pub role: Option<String>,
    pub host: Option<String>,
    pub body: Value,
}

impl Draft {
    pub fn new(kind: impl Into<String>, body: Value) -> Self {
        Self {
            kind: kind.into(),
            v: 1,
            id: None,
            event_time: None,
            expected_events_tail: None,
            about: None,
            seat: None,
            seat_parts: None,
            account: None,
            model: None,
            role: None,
            host: None,
            body,
        }
    }

    pub fn id(mut self, id: impl Into<String>) -> Self {
        self.id = Some(id.into());
        self
    }

    /// Publish a persisted event with its original time and the same [`id`](Self::id)
    /// on every attempt. The duplicate window still starts at storage.
    pub fn event_time(mut self, time: Time) -> Self {
        self.event_time = Some(time);
        self
    }

    /// What every hub refuses of an event that [`Hub::publish`] is given.
    pub(crate) fn check_event(&self) -> Result<()> {
        check_name("evt", &self.kind)?;
        match &self.id {
            Some(id) if id.starts_with(FENCE_ID) => Err(HubError::Invalid(format!(
                "{id} is the id of a fence's marker, which is not sent again"
            ))),
            _ => Ok(()),
        }
    }

    /// This event as the marker of a fence. Only the hub that stores it holds the result:
    /// given to a [`Hub::publish`], a wrapper could keep a copy and send it again.
    pub(crate) fn into_marker(mut self) -> Result<Self> {
        if self.id.is_some() {
            return Err(HubError::Invalid("the kit gives a fence its id".into()));
        }
        self.check_event()?;
        self.id = Some(format!("{FENCE_ID}{}", new_id()));
        Ok(self)
    }

    /// Append only at this sequence. It does not tell the stream from one made again that
    /// has reached the same sequence: [`Self::expected_events_fence`] does.
    pub fn expected_events_tail(mut self, seq: u64) -> Self {
        self.expected_events_tail = Some(ExpectedTail { seq, id: None });
        self
    }

    /// Append only while the marker of `fence` is the last event, which it never is in a
    /// stream made again ([`Hub::events_fence`]). Replaces [`Self::expected_events_tail`].
    pub fn expected_events_fence(mut self, fence: &EventsFence) -> Self {
        self.expected_events_tail = Some(ExpectedTail {
            seq: fence.seq,
            id: Some(fence.id.clone()),
        });
        self
    }

    /// Address this request to one host's instance.
    pub fn host(mut self, host: impl Into<String>) -> Self {
        self.host = Some(host.into());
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

    /// A worker or topic and the role that sent the message.
    pub fn from_parts(mut self, seat: Seat, role: impl Into<String>) -> Self {
        self.seat_parts = Some(seat);
        self.role = Some(role.into());
        self
    }

    pub fn binding(mut self, account: impl Into<String>, model: impl Into<String>) -> Self {
        self.account = Some(account.into());
        self.model = Some(model.into());
        self
    }

    /// Stamp the envelope: the id, the event's saved time or the time from `clock`,
    /// and the sender.
    pub fn stamp(self, sender: &str, clock: &dyn Clock) -> (Envelope, Value) {
        let time = self
            .event_time
            .filter(|_| self.kind.starts_with("evt."))
            .unwrap_or_else(|| clock.now());
        let env = Envelope {
            id: self.id.unwrap_or_else(new_id),
            kind: self.kind,
            v: self.v,
            time,
            sender: sender.to_owned(),
            about: self.about,
            to: None,
            to_parts: None,
            seat: self.seat,
            seat_parts: self.seat_parts.map(Into::into),
            account: self.account,
            model: self.model,
            role: self.role,
            host: self.host,
            passed: false,
            origin: None,
            origin_accepted_at: None,
            moves: 0,
            original: OriginalTime::default(),
            until: None,
            reply: None,
            extra: Map::new(),
        };
        (env, self.body)
    }
}

/// For whom a draft is, as the sends take it.
pub(crate) enum For<'a> {
    Events,
    Seat(&'a Seat),
    /// A request that waits until then.
    Unit(Time),
}

/// Refuse a draft that no later send could get to the hub, by what the sends themselves
/// check: its name, its envelope, its recipient and its size. Its id, a new one where it has
/// none.
pub(crate) fn preflight(hub: &dyn Hub, draft: &Draft, to: For<'_>) -> Result<String> {
    let (env, body) = draft.clone().stamp(hub.identity(), &*hub.clock());
    let place = Place::new("", 0);
    let mut msg = Message { env, body, place };
    let kind = msg.env.kind.clone();
    match to {
        For::Events => check_name("evt", &kind)?,
        For::Seat(seat) => drop(msg.address_note(NoteTarget::Seat(seat))?),
        For::Unit(until) => {
            check_name("req", &kind)?;
            // As long as any asker's.
            nats::stamp_request(&mut msg, &"U".repeat(nats::NKEY), until);
        }
    }
    let invalid = |why: String| HubError::Invalid(format!("{kind}: {why}"));
    msg.env.check().map_err(&invalid)?;
    nats::check_size(&kind, msg.encode().len(), nats::MAX_MESSAGE_BYTES)?;
    Ok(msg.env.id)
}

/// Host requests have a separate prefix from the shared queue. Keep the entire
/// request name after the routing tokens, including any further dots.
pub(crate) const HOST_PREFIX: &str = "_req";

/// The host of an identity that takes only what is addressed to it.
pub(crate) fn needs_host(host: Option<&str>) -> Result<&str> {
    host.ok_or_else(|| {
        HubError::Invalid("only a per-host identity can take addressed requests alone".into())
    })
}

pub(crate) fn host_subject(kind: &str, host: &str, passed: bool) -> String {
    let mut parts = kind.splitn(3, '.').skip(1);
    let unit = parts.next().unwrap_or_default();
    let name = parts.next().unwrap_or_default();
    let via = if passed { "pass" } else { "ask" };
    format!("{HOST_PREFIX}.{unit}.{host}.{via}.{name}")
}

impl Envelope {
    pub(crate) fn request_subject(&self) -> String {
        match &self.host {
            None => self.kind.clone(),
            Some(host) => host_subject(&self.kind, host, self.passed),
        }
    }
}

/// A fresh message id. An id never names a second message.
pub fn new_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

/// The kind of a request's reply: the request's with `reply.` for `req.`.
pub fn reply_kind(request: &str) -> String {
    match request.strip_prefix("req.") {
        Some(rest) => format!("reply.{rest}"),
        None => format!("reply.{request}"),
    }
}

/// What a publish did (`SendReceipt` in v2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SendReceipt {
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

/// A document's value at its revision (`StateEntry` in v2).
#[derive(Debug, Clone, PartialEq)]
pub struct Doc {
    /// `doc.<unit>.<key>`.
    pub name: String,
    pub value: Value,
    pub revision: Revision,
    /// When it was written, by the hub's clock.
    pub created: Time,
}

impl Doc {
    /// A deletion on a watch has no live revision. A stored JSON null has one.
    pub fn is_deleted(&self) -> bool {
        self.revision == Revision(0)
    }
}

/// One document of a bounded listing ([`Hub::doc_rows`]).
#[derive(Debug, Clone, PartialEq)]
pub enum DocRow {
    Doc(Doc),
    /// The hub holds the document and its value cannot be read. The listing goes on.
    Unread(UnreadDoc),
}

impl DocRow {
    pub fn name(&self) -> &str {
        match self {
            Self::Doc(doc) => &doc.name,
            Self::Unread(unread) => &unread.name,
        }
    }
}

/// A listed document whose value cannot be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnreadDoc {
    pub name: String,
    /// `None` where the hub does not give it with the failure.
    pub revision: Option<Revision>,
    pub reason: String,
}

enum DocWrite {
    Create(Value),
    New(Value),
    Update(Value, Revision),
    Delete(Revision),
}

impl DocWrite {
    fn expected(&self) -> Option<Revision> {
        match self {
            Self::Create(_) | Self::New(_) => None,
            Self::Update(_, r) | Self::Delete(r) => Some(*r),
        }
    }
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

/// One message given to a reader (`DeliveryApi` in v2). Acknowledge it after the result
/// is published; one that is refused (`nak`) or dropped comes again; `term` stops it
/// coming again without an acknowledgement.
pub struct Delivery {
    pub subject: String,
    pub message: Result<Message, Malformed>,
    /// How many times it has been given, this time included.
    pub delivered: u64,
    acker: Box<dyn Acker>,
    /// In the player one running service stands in for several identities.
    pub(crate) instance: Option<Arc<dyn Hub>>,
}

impl fmt::Debug for Delivery {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Delivery")
            .field("subject", &self.subject)
            .field("message", &self.message)
            .field("delivered", &self.delivered)
            .finish_non_exhaustive()
    }
}

impl Delivery {
    pub fn new(
        subject: String,
        message: Result<Message, Malformed>,
        delivered: u64,
        acker: Box<dyn Acker>,
    ) -> Self {
        Self {
            subject,
            message,
            delivered,
            acker,
            instance: None,
        }
    }

    /// A delivery that no hub holds: every acknowledgement is a no-op. What a message
    /// given again from `doc.<unit>.aside.<id>` is.
    pub fn detached(message: Message) -> Self {
        let subject = message.env.kind.clone();
        Self::new(subject, Ok(message), 1, Box::new(Inert))
    }

    pub fn place(&self) -> &Place {
        match &self.message {
            Ok(m) => &m.place,
            Err(m) => &m.place,
        }
    }

    /// Keep only the settlement handle, releasing the payload. A bridge can
    /// index it by place and note id, renew it while held, and return it once
    /// for redelivery when ready to read the body again. Dropping it unsettled
    /// has the same effect as dropping this delivery.
    pub fn into_acker(self) -> Box<dyn Acker> {
        self.acker
    }

    /// Done with: it is not given again.
    pub async fn ack(&self) -> Result<()> {
        self.acker.ack().await
    }

    /// Relinquish the delivery and request redelivery after `delay`.
    /// If JetStream loses the confirmation but answers a probe, this returns
    /// success with a warning. Expiry may then determine the actual delay.
    pub async fn nak(&self, delay: Duration) -> Result<()> {
        self.acker.nak(delay).await
    }

    /// Never to be done: it is not given again, and it is not acknowledged.
    pub async fn term(&self) -> Result<()> {
        self.acker.term().await
    }

    /// Still at work on it: the hub waits longer before it gives it again.
    pub async fn in_progress(&self) -> Result<()> {
        self.acker.in_progress().await
    }

    /// Run `work`, and while it is polled tell the hub after each `every` that it goes on. A
    /// try that fails goes to `failed`, and the next one is made in its turn.
    pub fn keep_while<T>(
        &self,
        clock: &dyn Clock,
        every: Duration,
        failed: impl Fn(HubError),
        work: impl Future<Output = T>,
    ) -> impl Future<Output = T> {
        // Boxed before the loop has it, or each caller holds the whole work twice.
        let mut work = Box::pin(work);
        async move {
            loop {
                let next = clock.now() + every;
                let extend = async {
                    clock.until(next).await;
                    self.in_progress().await
                };
                tokio::select! {
                    biased;
                    done = &mut work => return done,
                    extended = extend => if let Err(error) = extended {
                        failed(error);
                    }
                }
            }
        }
    }
}

/// How one implementation settles one delivery.
#[async_trait]
pub trait Acker: Send + Sync {
    async fn ack(&self) -> Result<()>;
    async fn nak(&self, delay: Duration) -> Result<()>;
    async fn term(&self) -> Result<()>;
    async fn in_progress(&self) -> Result<()>;
    /// Retire an older handle when a redelivery of the same place on the
    /// same durable replaces it. Returning the old delivery on drop here
    /// could immediately displace its replacement, over and over.
    fn superseded(self: Box<Self>) {}
}

struct Inert;

#[async_trait]
impl Acker for Inert {
    async fn ack(&self) -> Result<()> {
        Ok(())
    }
    async fn nak(&self, _: Duration) -> Result<()> {
        Ok(())
    }
    async fn term(&self) -> Result<()> {
        Ok(())
    }
    async fn in_progress(&self) -> Result<()> {
        Ok(())
    }
}

/// The messages of a consumer, in the order of their places, at least once each.
pub type Deliveries = BoxStream<'static, Result<Delivery>>;

/// One seat's durable inbox. The opening snapshot includes earlier deliveries
/// still awaiting acknowledgement, even those awaiting delayed redelivery.
/// A prior holder may still settle them. Never wait for this count to arrive
/// before reading new notes.
pub struct NoteInbox {
    pub opened_pending: usize,
    /// Stream sequence delivered through at open, not an acknowledgement floor.
    pub opened_through: u64,
    pub deliveries: Deliveries,
}

/// The revisions of one document as they are written, the current one first.
pub type Revisions = BoxStream<'static, Result<Doc>>;

/// Documents in name order ([`Hub::doc_rows`]). An error is the last item.
pub type DocRows<'a> = BoxStream<'a, Result<DocRow>>;

/// `BusError` of v2, without what stays with the units that use it.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HubError {
    /// Exit code 10. For a write, the outcome may be unknown. If the hub received
    /// the write or it is still in transit, it may take effect after this error.
    #[error("hub unreachable at {url}: {reason}")]
    Unreachable { url: String, reason: String },
    /// The hub refused what this identity may not publish, write, send or read.
    #[error("the hub refused {subject}: this hub user ({who}) has no right to it")]
    Denied { subject: String, who: String },
    /// A compare-and-set lost: the key is not at the expected revision
    /// (`expected == 0`: the key already exists).
    #[error("{}", conflict_text(key, *expected))]
    Conflict { key: String, expected: u64 },
    #[error("no responder for {0}")]
    NoRoute(String),
    #[error("{0}")]
    Invalid(String),
}

fn conflict_text(key: &str, expected: u64) -> String {
    if expected == 0 {
        format!("state {key} already exists")
    } else {
        format!("state {key} is no longer at revision {expected}")
    }
}

pub type Result<T, E = HubError> = std::result::Result<T, E>;

/// Optional start for a new host's EVT durable. All its subjects share one cursor.
#[derive(Clone, Debug)]
pub struct StartBack {
    peers: Vec<String>,
    window: chrono::Duration,
}

impl StartBack {
    /// Compare the full platform (OS and architecture) from the service's settings.
    pub fn new<'a, P: PartialEq>(here: P, peers: impl IntoIterator<Item = (&'a str, P)>) -> Self {
        Self {
            peers: peers
                .into_iter()
                .filter(|(_, platform)| platform == &here)
                .map(|(host, _)| host.to_owned())
                .collect(),
            window: chrono::Duration::hours(2),
        }
    }

    /// Override the two-hour window. A negative or unrepresentable offset
    /// falls back to the whole stream.
    pub fn window(mut self, window: chrono::Duration) -> Self {
        self.window = window;
        self
    }

    async fn cutoff(&self, hub: &dyn Hub, durable: &str) -> Option<Time> {
        let host = hub.host()?;
        let identity = hub.identity().strip_suffix(host)?.strip_suffix('.')?;
        if self.window < chrono::Duration::zero()
            || hub
                .reader_state(hub.identity(), durable, EVENTS)
                .await
                .ok()?
                .is_some()
        {
            return None;
        }
        let since = hub.clock().now().checked_sub_signed(self.window)?;
        for peer in &self.peers {
            if peer == host || !is_host(peer) {
                continue;
            }
            let other = format!("{identity}.{peer}");
            if hub
                .reader_state(&other, durable, EVENTS)
                .await
                .ok()?
                .is_some()
            {
                return Some(since);
            }
        }
        None
    }
}

/// The hub, as one identity has connected to it. Each implementation is one of these:
/// [`memory::MemoryHub`] for the unit tier and the hub on NATS for the rest.
/// A write that returns [`HubError::Unreachable`] may still take effect. Retry an
/// event or note with the same id to use the duplicate window in [`Self::publish`].
/// A document write still has to meet its original revision condition when applied.
#[async_trait]
pub trait Hub: Send + Sync {
    /// The identity this connection publishes as: the envelope's sender.
    fn identity(&self) -> &str;

    /// The host of this per-host identity. A single identity has none.
    fn host(&self) -> Option<&str>;

    #[doc(hidden)]
    fn kit_timing(&self) -> crate::settings::Timing {
        crate::settings::Timing::default()
    }

    /// The clock that stamps the envelope and that a request's `until` is read against.
    fn clock(&self) -> Arc<dyn Clock>;

    /// Publish an event, `evt.<unit>.<name>`, once for its id, which holds for
    /// [`DUPLICATE_WINDOW`](crate::testing::layout::DUPLICATE_WINDOW) (a day) from when the hub stored it: under an id used again later
    /// it is another message. That is far more than the longest that an `unskip` takes to be
    /// taken over, three times [`Service::retry`](crate::Service::retry) (90 s by default), so
    /// what each of its attempts publishes under one id is there once.
    /// A new event with an expected tail is appended only if the event stream is
    /// at that sequence. A mismatch returns [`HubError::Conflict`]. A duplicate
    /// within the window still returns the original receipt.
    async fn publish(&self, event: Draft) -> Result<SendReceipt>;

    /// Send a note, of kind `note.<kind>`, to `note.<seat>`, once for its id as
    /// [`publish`](Self::publish).
    async fn send_note(&self, seat: &str, note: Draft) -> Result<SendReceipt>;

    /// Send to `note.<key>`. Use [Seat::note_filters] to take the notes of this seat.
    async fn send_note_to(&self, seat: &Seat, note: Draft) -> Result<SendReceipt>;

    /// Send a request, `req.<unit>.<name>`, and wait for its reply until `until`. The hub
    /// keeps it until its unit takes it. A draft with the id of an earlier request asks
    /// again: the unit answers what it did.
    async fn request(&self, request: Draft, until: Time) -> Result<Answer>;

    /// Take the shared requests and those for this instance. A single identity takes all.
    async fn requests(&self, unit: &str) -> Result<Deliveries>;

    /// Take only the requests for this instance, named or passed. The shared ones are
    /// never delivered here. A single identity is refused, as no request names it.
    async fn addressed_requests(&self, _unit: &str) -> Result<Deliveries> {
        Err(HubError::Invalid(
            "taking only addressed requests is unsupported".into(),
        ))
    }

    /// Give an unaddressed request to one instance of this same unit, once for
    /// each original request record and again for each move from an absent instance.
    /// During a rolling upgrade from an older router whose pass ID omitted the original
    /// sequence, a redelivery after a lost ack can store one sequence-tagged pass beside
    /// the older pass; `answer_once` preserves the first reply using the original record's
    /// acceptance time. The caller settles the original after this succeeds.
    async fn pass(&self, request: &Message, host: &str) -> Result<SendReceipt>;

    /// Answer a request on its envelope's `reply`, with the kind [`reply_kind`]; `body`
    /// is `contracts/common/reply.v1`. It replaces the reply that the subject holds.
    /// The kit's own late refusal uses the same condition as [`Self::answer_if_empty`].
    async fn answer(&self, request: &Message, body: Value) -> Result<()>;

    /// Keep the first reply to this request record. A later record under
    /// the same id can supersede it. Redelivery cannot undo that later reply.
    /// As with [`Self::answer`], a refusal as late replaces nothing.
    async fn answer_once(&self, _request: &Message, _body: Value) -> Result<()> {
        Err(HubError::Invalid(
            "per-record replies are unsupported".into(),
        ))
    }

    /// Answer only if the subject still holds no reply when the hub applies the write.
    /// If a reply is already there, leave it in place and return success.
    async fn answer_if_empty(&self, _request: &Message, _body: Value) -> Result<()> {
        Err(HubError::Invalid(
            "conditional replies are unsupported".into(),
        ))
    }

    /// Replace the reply of a request whose routing and binding were saved earlier.
    async fn replace_reply(&self, _target: &ReplyTarget, _body: Value) -> Result<()> {
        Err(HubError::Invalid(
            "saved reply targets are unsupported".into(),
        ))
    }

    /// [`Self::answer`], which itself leaves the reply that is there where the body is the
    /// kit's refusal as late. The kit does not call this: it is here for the wrappers of a
    /// hub that pass it on. `true` says that the hub took the answer, not that it is stored.
    async fn answer_first(&self, request: &Message, body: Value) -> Result<bool> {
        self.answer(request, body).await.map(|()| true)
    }

    /// Consume the events and notes that match `filters` (`evt.builder.>`, `note.w1`),
    /// from the start of their streams, under the durable name `durable`: what was
    /// acknowledged is not given again to that name.
    async fn consume(&self, durable: &str, filters: &[String]) -> Result<Deliveries>;

    /// Like [Self::consume], with an optional lookback for a new EVT reader.
    /// Wrappers that cannot forward the setting safely retain full replay.
    async fn consume_with_start(
        &self,
        durable: &str,
        filters: &[String],
        _start: Option<&StartBack>,
    ) -> Result<Deliveries> {
        self.consume(durable, filters).await
    }

    /// Open the bridge's durable on exactly this seat's note subjects. Later
    /// notes can arrive with earlier deliveries still outstanding. Use one
    /// reader per durable and [Delivery::into_acker] for held notes. An
    /// existing note durable must already have the same set of subjects.
    async fn note_inbox(&self, _durable: &str, _seat: &Seat) -> Result<NoteInbox> {
        Err(HubError::Invalid("note inboxes are unsupported".into()))
    }

    /// [`Self::note_inbox`] for the control seat `name` with its topics: the
    /// seat's two note subjects and `note.topic.<name>.*.*`, so that a topic
    /// first named after the open is read too. A serial durable of the same
    /// three subjects is upgraded in the same way.
    async fn control_inbox(&self, _durable: &str, _name: &str) -> Result<NoteInbox> {
        Err(HubError::Invalid("note inboxes are unsupported".into()))
    }

    /// [`Self::note_inbox`] whose durable the hub removes once nothing has pulled from it
    /// for `idle`. Each open sets the limit, also on a durable that has another or none,
    /// in place: what it delivered and what is held stay. So one that was retired
    /// ([`Self::retire_note_reader`]) and is not gone yet is kept. An open by
    /// [`Self::note_inbox`] takes the limit away. A durable that is gone is made again at
    /// the start of the stream: it gives every note there again, settled or not.
    async fn expiring_note_inbox(
        &self,
        _durable: &str,
        _seat: &Seat,
        _idle: std::time::Duration,
    ) -> Result<NoteInbox> {
        Err(HubError::Invalid(
            "expiring note inboxes are unsupported".into(),
        ))
    }

    /// [`Self::control_inbox`] with the limit of [`Self::expiring_note_inbox`].
    async fn expiring_control_inbox(
        &self,
        _durable: &str,
        _name: &str,
        _idle: std::time::Duration,
    ) -> Result<NoteInbox> {
        Err(HubError::Invalid(
            "expiring note inboxes are unsupported".into(),
        ))
    }

    /// The durables on NOTE of this identity, by name, each with its filters. One that ends
    /// while the hub lists them can hide another: a caller that sweeps looks again later.
    async fn note_readers(&self) -> Result<Vec<(String, Vec<String>)>> {
        Err(HubError::Invalid(
            "listing note readers is unsupported".into(),
        ))
    }

    /// Have the hub remove this identity's note durable `durable` once nothing has pulled
    /// from it for `after`: not at once, and not by a deletion, which would need a right on
    /// the readers of every unit. A pull begins that time again, and a delivery with no
    /// answer puts the end off by up to twice the hub's wait for an acknowledgement. An
    /// answer begins the time again only for a durable that was made with a limit; the end
    /// of another can come sooner, or as if there were no answer yet. So look whether it is
    /// gone, and do not count on a time.
    ///
    /// `false`: there is none, or with `empty_only` it has a note that waits or is
    /// unanswered, and stays as it was. The notes themselves stay: one that the hub does not
    /// count yet, or that comes meanwhile, is given by the durable made again.
    ///
    /// Two bridges of one host share an identity, and the hub cannot tell them apart. The
    /// caller holds the lock of the seat that the durable is of, so that no other one opens
    /// it meanwhile: the hub updates a durable by its name and has no condition on which one
    /// it is. Where one made without that lock took its place between the look and the
    /// update, this is an error, and that one has got the limit and the subjects of the one
    /// before it.
    async fn retire_note_reader(
        &self,
        _durable: &str,
        _after: std::time::Duration,
        _empty_only: bool,
    ) -> Result<bool> {
        Err(HubError::Invalid(
            "retiring note readers is unsupported".into(),
        ))
    }

    /// The event or note with the id `id`; `None`: there is none. An identity that writes
    /// notes and reads none is refused where no event has the id, published or not: it may
    /// be of a note that it sent. A unit that looks up what it may not have sent yet needs
    /// the read of the notes, by its `unit.toml` or a row of its `hub.toml`.
    async fn fetch(&self, id: &str) -> Result<Option<Message>>;

    /// The event or note stored at `place`. A copy published again under an earlier
    /// id has its own place. `None`: the stream holds no record there, as at sequence
    /// zero, which no record has, or holds one that the kit cannot read. Any other
    /// stream, that of the requests included, is [`HubError::Invalid`].
    async fn read_at(&self, _place: &Place) -> Result<Option<Message>> {
        Err(HubError::Invalid("reading by place is unsupported".into()))
    }

    /// The last place that the hub gave an event, also of one that it no longer holds;
    /// sequence zero before the first. Read once, it is the fixed upper place of a read
    /// with [`Self::event_next`], which no later event moves.
    async fn events_tail(&self) -> Result<Place> {
        Err(HubError::Invalid("bounded reads are unsupported".into()))
    }

    /// Publish `marker` and give the fence at its place, for
    /// [`Draft::expected_events_fence`]. The hub can compare the last event of the stream
    /// in the step that stores an append, and not when the stream was made. So the fence
    /// is an event that only this lifetime of the stream holds: the kit gives it an id of
    /// its own, which [`Self::publish`] refuses from anyone who sends the event again. A
    /// `marker` that has an id is [`HubError::Invalid`]. Its kind is one that the caller
    /// may publish and has a contract for.
    ///
    /// Each call stores one event. [`HubError::Conflict`]: the stream was made again
    /// meanwhile. Take another fence, as after a conflict of the append.
    ///
    /// A wrapper of another hub forwards the call. It cannot make a marker itself.
    async fn events_fence(&self, _marker: Draft) -> Result<EventsFence> {
        Err(HubError::Invalid("fenced appends are unsupported".into()))
    }

    /// The stream that holds what `of` names, asked of the hub at each call, in one
    /// answer. `of` is one event filter (`evt.forge.pr`, `evt.builder.>`), or a document
    /// or a filter over the documents of one unit (`doc.rules.fleet`,
    /// `doc.owner.thread.>`). A stream that the hub does not have is an error, as is a
    /// hub that does not answer.
    async fn stream_state(&self, _of: &str) -> Result<StreamState> {
        Err(HubError::Invalid("stream states are unsupported".into()))
    }

    /// One step of a read of the events after `after` up to and including `through`, a
    /// place that [`Self::events_tail`] gave: the event at the next place, or the gap
    /// there. Begin after sequence zero, and go on after [`EventStep::place`]. Each place
    /// up to `through` is accounted for once, so a read with no [`EventStep::Gap`] is
    /// complete. An event that none of `filters` (`evt.builder.>`) matches is only passed.
    ///
    /// It reads by place: no consumer is made, nothing is acknowledged, and what a
    /// durable name is given stays as it was. One call to the hub for each step.
    async fn event_next(
        &self,
        _filters: &[String],
        _after: &Place,
        _through: &Place,
    ) -> Result<EventStep> {
        Err(HubError::Invalid("bounded reads are unsupported".into()))
    }

    /// Up to `limit` ordered steps with the same coverage as [Self::event_next].
    /// Resume after the final place. An empty batch means end. On error retry
    /// from the previous cursor. No durable reader or acknowledgement is involved.
    async fn event_batch(
        &self,
        filters: &[String],
        after: &Place,
        through: &Place,
        limit: std::num::NonZeroUsize,
    ) -> Result<Vec<EventStep>> {
        individual_steps(self, filters, after, through, limit).await
    }

    /// Inspect a durable on EVT or NOTE without opening or changing it. Only a
    /// missing reader gives None. A failed or refused observation is an error.
    async fn reader_state(
        &self,
        _identity: &str,
        _durable: &str,
        _stream: &str,
    ) -> Result<Option<ReaderState>> {
        Err(HubError::Invalid(
            "reader information is unsupported".into(),
        ))
    }

    /// The delivery of the message at `place` to `identity`'s durable name `durable`
    /// is settled: acknowledged or terminated, so it is not given again. It confirms a
    /// settlement whose settler stopped before it could write it down. Both hubs
    /// confirm notes only through the acknowledgement floor. A later note can be
    /// acknowledged and still read as false while an earlier one is outstanding.
    async fn settled(&self, identity: &str, durable: &str, place: &Place) -> Result<bool>;

    /// `doc.<unit>.<key>` as it is now (`state_get`).
    async fn doc_get(&self, name: &str) -> Result<Option<Doc>>;

    /// The document as it was at `revision`, where that revision is one of its own.
    async fn doc_get_at(&self, name: &str, revision: Revision) -> Result<Option<Doc>>;

    /// Write the document only if it does not exist (`state_create`); else
    /// [`HubError::Conflict`] with `expected` 0.
    async fn doc_create(&self, name: &str, value: Value) -> Result<Revision>;

    /// [`Self::doc_create`] of a name that was never used: it has a conflict also where the
    /// document was deleted. So one that reaches the hub only after that deletion is
    /// refused, for as long as the hub keeps the mark of it, half a day at least. A hub
    /// around another passes this call on.
    async fn doc_create_new(&self, _name: &str, _value: Value) -> Result<Revision> {
        Err(HubError::Invalid(
            "creating under a new name is unsupported".into(),
        ))
    }

    /// Write the document only if it is still at `revision` (`state_update`); else
    /// [`HubError::Conflict`].
    async fn doc_update(&self, name: &str, value: Value, revision: Revision) -> Result<Revision>;

    /// Purge the document and its history only at its current live revision.
    /// A missing document or a stale revision gives [HubError::Conflict].
    async fn doc_delete(&self, _name: &str, _revision: Revision) -> Result<()> {
        Err(HubError::Invalid("document deletion is unsupported".into()))
    }

    /// Discard only revisions of this key strictly before a known live revision.
    /// Match the bucket's creation time and boundary atomically with the purge.
    /// Adapters must forward the generation too. Refuse if this cannot be guaranteed.
    async fn doc_purge_before(&self, _name: &str, _keep: Revision, _created: Time) -> Result<()> {
        Err(HubError::Invalid(
            "document history purge is unsupported".into(),
        ))
    }

    /// The current value, if any, then subsequent writes and deletions. A deletion
    /// gives [Doc::is_deleted] (revision zero, value null) and the watch stays open.
    /// A purge may discard unread revisions. An administrator's sweep takes old deletions
    /// too, so on NATS a watch that was not read to its end for six hours ends with an
    /// error, before a sweep may take what it lacks: watch and read again. A bucket that is deleted and made again
    /// counts its revisions anew, so the watch then ends with an error, whatever they are:
    /// watch and read the document again. A NATS reconnect also ends the watch
    /// because restoring server files can reuse a revision.
    async fn doc_watch(&self, name: &str) -> Result<Revisions>;

    /// [`Self::doc_watch`] of every document under `prefix`, whole tokens and a last dot
    /// (`doc.state.task.`): the current value of each, then each write and deletion after
    /// it, one made later too. All in the order of the writes. One reader on the hub,
    /// however many documents there are. A document that was already gone at the start can
    /// be given as deleted. Where the hub loses the reader, revisions that it still keeps
    /// can come before a document's current one, in their order.
    async fn doc_watch_all(&self, _prefix: &str) -> Result<Revisions> {
        Err(HubError::Invalid("watching a prefix is unsupported".into()))
    }

    /// Hold a copy of every document under `prefix`, whole tokens and a last dot as in
    /// [`Self::doc_watch_all`]. [`Held::newest`] gives it with everything that the hub held
    /// when it was asked, and reads only what was written since the call before. Nothing is
    /// read until the first, which reads them all, as does one that cannot show that it goes
    /// on in the same bucket.
    async fn doc_hold(&self, _prefix: &str) -> Result<Held> {
        Err(HubError::Invalid("holding a prefix is unsupported".into()))
    }

    /// Hold the live names under a whole-token prefix with the same catch-up guarantee
    /// as [`Self::doc_hold`]. Document bodies need not be readable.
    async fn doc_hold_keys(&self, _prefix: &str) -> Result<HeldKeys> {
        Err(HubError::Invalid("holding keys is unsupported".into()))
    }

    /// The names of the documents under `prefix` (`doc.bridge.note.`), in order
    /// (`state_keys`).
    async fn doc_keys(&self, prefix: &str) -> Result<Vec<String>>;

    /// One part of [`Self::doc_keys`], for a prefix with more names than a listing may
    /// hold: in order, those at or after `from`, as many as the hub's budget has room for.
    /// Ask again from [`KeyPart::next`] until there is none.
    ///
    /// Each part is a listing of its own. A name that is there throughout is in exactly one
    /// part, and one written or deleted between two parts may be in none.
    ///
    /// A hub that lists in parts exceeds its budget only where the first name of a part alone
    /// is over it. This default does not: it takes the whole of [`Self::doc_keys`], fails where
    /// that does, and gives one part. So a hub around another passes this call on.
    async fn doc_keys_from(&self, prefix: &str, from: Option<&str>) -> Result<KeyPart> {
        let mut names = self.doc_keys(prefix).await?;
        names.retain(|name| from.is_none_or(|from| name.as_str() >= from));
        Ok(KeyPart { names, next: None })
    }

    /// The current documents, including revisions, in name order as in [`Self::doc_keys`].
    /// Without batch reads, get at most `reads` documents concurrently (at least one).
    /// Fail if a listed key disappears before it can be read.
    async fn doc_list(&self, prefix: &str, reads: usize) -> Result<Vec<Doc>> {
        read_list(self, self.doc_keys(prefix).await?, reads).await
    }

    /// [`Self::doc_list`] as a stream that retains at most `reads` documents (at least
    /// one) beside the one it gives. The names are all held. Batch reads give one
    /// snapshot of the prefix, else there are at most `reads` concurrent gets.
    ///
    /// A failed listing is the error of this call. A failure after it, such as a listed
    /// key that is gone, is an `Err` and ends the stream: what came before is not the
    /// whole listing. A document that cannot be read is a [`DocRow::Unread`] and ends
    /// nothing. This default takes each [`HubError::Invalid`] of [`Self::doc_get`] for
    /// one, so a hub around another passes this call on.
    async fn doc_rows<'a>(&'a self, prefix: &str, reads: usize) -> Result<DocRows<'a>> {
        let names = self.doc_keys(prefix).await?;
        Ok(read_rows(names, reads, move |name| async move {
            let got = self.doc_get(&name).await;
            row_of(name, got)
        }))
    }
}

/// What a get of the listed document `name` gives a listing.
fn row_of(name: String, got: Result<Option<Doc>>) -> Result<DocRow> {
    match got {
        Ok(Some(doc)) => Ok(DocRow::Doc(doc)),
        Ok(None) => Err(moved(&name)),
        Err(HubError::Invalid(reason)) => Ok(DocRow::Unread(UnreadDoc {
            name,
            revision: None,
            reason,
        })),
        Err(e) => Err(e),
    }
}

fn moved(name: &str) -> HubError {
    HubError::Invalid(format!("{name} moved during listing"))
}

/// Get `names` in their order, at most `reads` ahead of the caller, to the first error.
fn read_rows<'a, F>(
    names: Vec<String>,
    reads: usize,
    get: impl FnMut(String) -> F + Send + 'a,
) -> DocRows<'a>
where
    F: Future<Output = Result<DocRow>> + Send + 'a,
{
    use futures::{StreamExt, TryStreamExt};
    let rows = futures::stream::iter(names).map(get).buffered(reads.max(1));
    // An error drops the gets with the state, so the end after it waits for none.
    futures::stream::try_unfold(rows, |mut rows| async move {
        Ok(rows.try_next().await?.map(|row| (row, rows)))
    })
    .boxed()
}

async fn read_list<H: Hub + ?Sized>(hub: &H, names: Vec<String>, reads: usize) -> Result<Vec<Doc>> {
    use futures::{StreamExt, TryStreamExt};
    futures::stream::iter(names)
        .map(|name| async move { hub.doc_get(&name).await?.ok_or_else(|| moved(&name)) })
        .buffered(reads.max(1))
        .try_collect()
        .await
}

/// One observation of a durable reader ([`Hub::reader_state`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReaderState {
    /// Compare progress only while this creation time stays the same.
    pub created: Time,
    /// Stream sequence at the acknowledgement floor. A new reader starts
    /// just before its first eligible sequence, or at the tail if none qualifies.
    pub settled: u64,
    /// Matching messages still to deliver plus outstanding deliveries.
    pub waiting: u64,
}

fn check_reader(identity: &str, durable: &str, stream: &str) -> Result<()> {
    if !is_sender(identity) || !is_token(durable) || !matches!(stream, EVENTS | NOTES) {
        return Err(HubError::Invalid(format!(
            "{identity:?}, {durable:?} on {stream:?} is not a message reader"
        )));
    }
    Ok(())
}

/// A part of the names under a prefix ([`Hub::doc_keys_from`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KeyPart {
    /// In order. It can be empty where more follow.
    pub names: Vec<String>,
    /// Where the next part begins: always after `from`, and not always a name that is there.
    /// None: this is the last.
    pub next: Option<String>,
}

/// A stream as the hub has it now, and what was asked for as that stream names it
/// ([`Hub::stream_state`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamState {
    /// [`EVENTS`], or a unit's bucket as its stream, `KV_doc_<unit>`.
    pub stream: String,
    /// The subject or filter in the stream: `evt.forge.pr`, `$KV.doc_owner.thread.>`.
    pub subject: String,
    /// When the hub made the stream, to the nanosecond. A stream that was deleted and
    /// made again has another time.
    pub created: Time,
    /// The last sequence that the stream gave, of any subject and also of a record that
    /// it no longer holds; zero before the first.
    pub last: u64,
    /// The keys of a bucket, or the subjects of [`EVENTS`], that the stream holds a record of.
    /// A deleted document counts for as long as its deletion marker is there.
    pub keys: u64,
    /// The records that it holds: each revision kept, and each marker.
    pub messages: u64,
    /// What they take on the hub. The hub in memory counts names and values alone.
    pub bytes: u64,
}

async fn individual_steps<H: Hub + ?Sized>(
    hub: &H,
    filters: &[String],
    after: &Place,
    through: &Place,
    limit: std::num::NonZeroUsize,
) -> Result<Vec<EventStep>> {
    let mut at = after.clone();
    let mut steps = Vec::new();
    for _ in 0..limit.get() {
        let step = hub.event_next(filters, &at, through).await?;
        let Some(place) = step.place() else { break };
        at = place.clone();
        steps.push(step);
        if at == *through {
            break;
        }
    }
    Ok(steps)
}

/// One step of a bounded read of the events ([`Hub::event_next`]).
#[derive(Debug, Clone, PartialEq)]
pub enum EventStep {
    /// The event at the next place.
    Event(Box<Message>),
    /// An event at the next place that the kit cannot read.
    Unread(Malformed),
    /// The stream holds an event at the next place, which no filter matches.
    Passed(Place),
    /// The stream holds no event from `first` to `last`, both included: aged out, purged
    /// or lost. What was there is not known, so the read does not cover these places.
    Gap { first: Place, last: Place },
    /// The upper place is reached.
    End,
}

impl EventStep {
    /// The last place that this step covers: where the next step goes on from, and what a
    /// reader keeps to go on from later. `None` at the end.
    pub fn place(&self) -> Option<&Place> {
        match self {
            Self::Event(m) => Some(&m.place),
            Self::Unread(m) => Some(&m.place),
            Self::Passed(place) | Self::Gap { last: place, .. } => Some(place),
            Self::End => None,
        }
    }
}

/// The step to the record at `place`, read as a delivery of it would be.
fn event_step(subject: &str, bytes: &[u8], place: Place) -> EventStep {
    match Message::decode_on(subject, bytes, place.clone()) {
        Ok(m) => EventStep::Event(Box::new(m)),
        Err(reason) => EventStep::Unread(Malformed {
            subject: subject.to_owned(),
            place,
            bytes: bytes.to_vec(),
            reason,
        }),
    }
}

/// The stream that holds what `of` names, and `of` as a subject of that stream
/// ([`Hub::stream_state`]).
fn stream_and_subject(of: &str) -> Result<(String, String)> {
    if of.starts_with("evt.") {
        check_event_filters(&[of.to_owned()])?;
        return Ok((EVENTS.to_owned(), of.to_owned()));
    }
    let parts = of
        .strip_prefix("doc.")
        .and_then(|rest| rest.split_once('.'));
    let good = |keys: &str| {
        let last = keys.split('.').count() - 1;
        let token =
            |(i, t): (usize, &str)| t == "*" || (t == ">" && i == last) || check_kv_key(t).is_ok();
        keys.split('.').enumerate().all(token)
    };
    match parts {
        Some((unit, keys)) if is_token(unit) && good(keys) => {
            let bucket = nats::bucket(unit);
            Ok((format!("KV_{bucket}"), format!("$KV.{bucket}.{keys}")))
        }
        _ => Err(HubError::Invalid(format!(
            "{of:?} is not a filter of evt. or of doc.<unit>."
        ))),
    }
}

/// Why a watch of the document `name` ended with its bucket ([`Hub::doc_watch`]).
fn bucket_made_again(name: &str) -> HubError {
    HubError::Invalid(format!(
        "the watch of {name} ended: its bucket was made again"
    ))
}

/// Filters of events only, `evt.` and tokens, `*` for one and `>` for the rest.
fn check_event_filters(filters: &[String]) -> Result<()> {
    let good = |f: &str| {
        let tokens: Vec<&str> = f.split('.').collect();
        let last = tokens.len() - 1;
        let token = |(i, t): (usize, &&str)| is_token(t) || *t == "*" || (*t == ">" && i == last);
        tokens[0] == "evt" && last > 0 && tokens.iter().enumerate().all(token)
    };
    match filters.iter().find(|f| !good(f)) {
        Some(f) => Err(HubError::Invalid(format!("{f:?} is not a filter of evt."))),
        None => Ok(()),
    }
}

/// The bounds of one step: the first sequence it may read, or `None` at the end. Both
/// places are of the events.
fn first_after(after: &Place, through: &Place) -> Result<Option<u64>> {
    if let Some(p) = [after, through].into_iter().find(|p| p.stream != EVENTS) {
        return Err(HubError::Invalid(format!("{p} is not a place of {EVENTS}")));
    }
    Ok((after.seq < through.seq).then(|| after.seq + 1))
}

/// The gap that a step from `first` finds, where the next event that the stream holds is
/// at `found`: both hubs count it here.
fn gap_before(first: u64, found: Option<u64>, through: &Place) -> Option<EventStep> {
    let last = match found {
        Some(seq) if seq == first => return None,
        Some(seq) => through.seq.min(seq - 1),
        None => through.seq,
    };
    Some(EventStep::Gap {
        first: Place::new(EVENTS, first),
        last: Place::new(EVENTS, last),
    })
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

/// NATS KV key rules: `[-/_=.a-zA-Z0-9]`, no empty dot-separated token.
pub fn check_kv_key(key: &str) -> Result<()> {
    let chars_ok = key
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "-/_=.".contains(c));
    if chars_ok && !key.is_empty() && key.split('.').all(|t| !t.is_empty()) {
        Ok(())
    } else {
        Err(HubError::Invalid(format!("invalid bucket key {key:?}")))
    }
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

/// Whether the filter `allowed` matches every subject that the name or filter `wanted`
/// matches: `evt.feed.>` covers `evt.feed.say` and `evt.feed.*`, and not `evt.>`.
pub fn covers(allowed: &str, wanted: &str) -> bool {
    let mut a = allowed.split('.');
    let mut w = wanted.split('.');
    loop {
        match (a.next(), w.next()) {
            (Some(">"), Some(_)) => return true,
            (Some("*"), Some(token)) if token != ">" => {}
            (Some(x), Some(y)) if x == y => {}
            (None, None) => return true,
            _ => return false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(name: &str) -> Doc {
        Doc {
            name: name.into(),
            value: Value::Null,
            revision: Revision(1),
            created: Time::UNIX_EPOCH,
        }
    }

    #[tokio::test]
    async fn a_bounded_listing_reads_no_further_ahead_than_asked() {
        use futures::StreamExt;
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        let names: Vec<_> = (0..20).map(|i| format!("doc.docs.{i:02}")).collect();
        for (reads, most) in [(0, 1), (1, 1), (3, 3)] {
            let read = AtomicUsize::new(0);
            let mut rows = read_rows(names.clone(), reads, |name| {
                read.fetch_add(1, SeqCst);
                async move { row_of(name.clone(), Ok(Some(doc(&name)))) }
            });
            assert_eq!(read.load(SeqCst), 0);
            let mut given = Vec::new();
            while let Some(row) = rows.next().await {
                given.push(row.unwrap().name().to_owned());
                let held = read.load(SeqCst) - given.len();
                assert!(held <= most, "{held} held for {reads}");
            }
            assert_eq!(given, names);
        }
    }

    #[tokio::test]
    async fn a_bounded_listing_names_what_it_cannot_read_and_ends_at_a_failure() {
        use futures::StreamExt;
        let away = HubError::Unreachable {
            url: "memory".into(),
            reason: "gone".into(),
        };
        for (got, end) in [
            (Ok(None), moved("doc.docs.c")),
            (Err(away.clone()), away.clone()),
        ] {
            let names = ["a", "b", "c", "d"].map(|n| format!("doc.docs.{n}"));
            let rows = read_rows(names.to_vec(), 4, |name| {
                let got = match name.as_str() {
                    "doc.docs.a" => Err(HubError::Invalid("not JSON".into())),
                    "doc.docs.c" => got.clone(),
                    _ => Ok(Some(doc(&name))),
                };
                async move { row_of(name, got) }
            });
            let unread = UnreadDoc {
                name: "doc.docs.a".into(),
                revision: None,
                reason: "not JSON".into(),
            };
            assert_eq!(
                rows.collect::<Vec<_>>().await,
                [
                    Ok(DocRow::Unread(unread)),
                    Ok(DocRow::Doc(doc("doc.docs.b"))),
                    Err(end),
                ]
            );
        }
    }

    #[tokio::test]
    async fn a_bounded_listing_ends_at_a_failure_without_another_get() {
        use futures::{FutureExt, StreamExt};
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        // With two reads the second get is under way, and never ends.
        for reads in [1, 2] {
            let started = AtomicUsize::new(0);
            let names = vec!["doc.docs.a".into(), "doc.docs.b".into()];
            let mut rows = read_rows(names, reads, |name: String| {
                started.fetch_add(1, SeqCst);
                async move {
                    if name == "doc.docs.b" {
                        std::future::pending::<()>().await;
                    }
                    row_of(name, Ok(None))
                }
            });
            let first = rows.next().now_or_never().unwrap();
            assert_eq!(first, Some(Err(moved("doc.docs.a"))));
            assert_eq!(rows.next().now_or_never(), Some(None));
            assert_eq!(started.load(SeqCst), reads);
        }
    }

    #[tokio::test]
    async fn a_bounded_listing_shows_a_key_that_goes_and_a_refused_list() {
        use futures::StreamExt;
        let clock = Arc::new(crate::clock::ScriptedClock::at_epoch());
        let hub = memory::MemoryHub::new(clock);
        let docs = hub.connect("docs");
        let mut at = Vec::new();
        for name in ["doc.docs.b", "doc.docs.a", "doc.docs.c"] {
            at.push(docs.doc_create(name, Value::Null).await.unwrap());
        }
        docs.doc_delete("doc.docs.b", at[0]).await.unwrap();
        let rows = docs.doc_rows("doc.docs.", 1).await.unwrap();
        // Listed, and deleted before it is read.
        docs.doc_delete("doc.docs.c", at[2]).await.unwrap();
        let rows: Vec<_> = rows.collect().await;
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].as_ref().unwrap().name(), "doc.docs.a");
        assert_eq!(rows[1], Err(moved("doc.docs.c")));
        hub.reads("reader", &["doc.other.>".into()]);
        let refused = hub.connect("reader");
        let refused = refused.doc_rows("doc.docs.", 1).await.map(drop);
        assert!(matches!(refused, Err(HubError::Denied { .. })));
    }

    #[test]
    fn only_events_take_a_saved_time() {
        let clock = crate::ScriptedClock::at_epoch();
        for kind in ["req.a.x", "note.x", "reply.a.x"] {
            let (env, _) = Draft::new(kind, Value::Null)
                .event_time(Time::UNIX_EPOCH)
                .stamp("a", &clock);
            assert_eq!(env.time, clock.now());
        }
    }

    #[test]
    fn saved_reply_target_keeps_the_original_binding_after_a_pass() {
        let clock = crate::clock::ScriptedClock::at_epoch();
        let (mut env, body) =
            Draft::new("req.builder.artifact", serde_json::json!({"step":"report"}))
                .stamp("tester", &clock);
        env.reply = Some("_reply.builder.test.reply".into());
        let t0 = clock.now();
        let original = Message {
            env,
            body,
            place: Place::new("REQ", 1).with_accepted_at(t0),
        };
        let mut passed = original.to_host("host-a").unwrap();
        let t_pass = t0 + chrono::Duration::seconds(300);
        passed.place = Place::new("REQ", 2).with_accepted_at(t_pass);
        let target = passed.reply_target().unwrap();
        let saved = serde_json::to_value(&target).unwrap();
        let saved: ReplyTarget = serde_json::from_value(saved).unwrap();
        let wire = Message::decode(&passed.encode(), passed.place.clone()).unwrap();
        assert_eq!(saved.binding, binding(&original));
        assert_eq!(saved.place, passed.place);
        assert_eq!(saved.origin, Some(original.place.seq));
        assert_eq!(saved.origin_accepted_at, Some(t0));
        // An untagged reply stored between the original record (t=0) and a later pass
        // (t=300) counts only when its binding matches; one stored at or after the
        // delivery itself stays even with another binding (it may answer a newer record).
        let t_reply = t0 + chrono::Duration::seconds(1);
        let t_after = t_pass + chrono::Duration::seconds(1);
        assert!(target.answered_by(None, Some(t_reply), Some(&target.binding)));
        assert!(!target.answered_by(None, Some(t_reply), Some("other")));
        assert!(!target.answered_by(None, Some(t_reply), None));
        assert!(target.answered_by(None, Some(t_after), Some("other")));
        assert!(target.answered_by(None, Some(t_after), None));
        assert!(!target.answered_by(
            None,
            Some(t0 - chrono::Duration::seconds(1)),
            Some(&target.binding)
        ));
        // An older program passes no sequence: that of the copy is not the asker's.
        passed.env.origin = None;
        passed.env.origin_accepted_at = None;
        assert_eq!(passed.reply_target().unwrap().origin, None);
        assert_eq!(passed.reply_target().unwrap().origin_accepted_at, None);
        assert_ne!(saved.binding, binding(&wire));
    }

    #[test]
    fn a_filter_covers_what_it_matches() {
        for (allowed, wanted, covered) in [
            ("evt.feed.say", "evt.feed.say", true),
            ("evt.feed.>", "evt.feed.say", true),
            ("evt.feed.>", "evt.feed.*", true),
            ("evt.feed.>", "evt.feed.>", true),
            ("evt.*.up", "evt.feed.up", true),
            ("evt.feed.say", "evt.feed.>", false),
            ("evt.feed.say", "evt.feed.*", false),
            ("evt.feed.>", "evt.>", false),
            ("evt.feed.>", "evt.feed", false),
            ("evt.*.up", "evt.>", false),
            ("evt.*.up", "evt.*.>", false),
            ("evt.feed.say", "evt.feed.say.more", false),
            ("doc.keeper.shelf.>", "doc.keeper.shelf", false),
            ("doc.keeper.shelf.>", "doc.keeper.shelves.x", false),
        ] {
            assert_eq!(covers(allowed, wanted), covered, "{allowed} over {wanted}");
        }
    }

    #[test]
    fn a_name_is_a_subject_of_one_stream() {
        for (of, stream, subject) in [
            ("evt.forge.pr", "EVT", "evt.forge.pr"),
            ("evt.*.up", "EVT", "evt.*.up"),
            ("evt.>", "EVT", "evt.>"),
            ("doc.rules.fleet", "KV_doc_rules", "$KV.doc_rules.fleet"),
            ("doc.a-b.k/1=x.y", "KV_doc_a-b", "$KV.doc_a-b.k/1=x.y"),
            (
                "doc.owner.thread.>",
                "KV_doc_owner",
                "$KV.doc_owner.thread.>",
            ),
            ("doc.owner.*.open", "KV_doc_owner", "$KV.doc_owner.*.open"),
        ] {
            let got = stream_and_subject(of).unwrap();
            assert_eq!(got, (stream.to_owned(), subject.to_owned()), "{of}");
        }
        for of in [
            "",
            "evt",
            "evt.",
            "evt.>.x",
            "evt.a b",
            "note.w1",
            "req.rules.x",
            "doc",
            "doc.rules",
            "doc.rules.",
            "doc..x",
            "doc.*.x",
            "doc.>",
            "doc.rules.a..b",
            "doc.rules.>.x",
            "doc.rules.a*",
            "doc.rules.a b",
            "$KV.doc_rules.fleet",
        ] {
            let got = stream_and_subject(of);
            assert!(matches!(got, Err(HubError::Invalid(_))), "{of:?}: {got:?}");
        }
    }

    #[test]
    fn only_a_request_can_name_a_fleet_host() {
        let env = |kind: &str, host: &str| {
            Draft::new(kind, Value::Null)
                .host(host)
                .stamp("asker", &crate::ScriptedClock::at_epoch())
                .0
        };
        let req = "req.worker.run";
        for host in ["a", "0", "a-1-", &"a".repeat(32)] {
            let e = env(req, host);
            e.check().unwrap();
            assert_eq!(e.fixed()["host"], host);
        }
        for host in [
            "",
            "-a",
            "a.b",
            "a_b",
            "A",
            "é",
            "a b",
            "*",
            &"a".repeat(33),
        ] {
            assert!(env(req, host).check().is_err(), "{host}");
        }
        for kind in ["evt.worker.up", "note.assign", "reply.worker.run"] {
            assert!(env(kind, "h").check().is_err(), "{kind}");
        }
    }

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
        assert_eq!(reply_kind("req.rules.set"), "reply.rules.set");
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
    fn seat_extensions_survive_an_aside_without_changing_the_address() {
        let wire = serde_json::json!({
            "env": {
                "id": "a", "kind": "note.assign", "v": 1,
                "time": "20261218T000000Z", "sender": "bridge", "role": "designer",
                "to_parts": {"kind":"worker", "role":"impl", "repo":"a.b", "issue":1,
                             "later":{"x":[1,2]}},
                "seat_parts": {"kind":"topic", "name":"a_b", "repo":"x", "issue":2,
                               "later":false}
            },
            "body": {}
        });
        let bytes = serde_json::to_vec(&wire).unwrap();
        let place = Place::new(NOTES, 1);
        let m = Message::decode_on("note.worker.impl.a_2eb.1", &bytes, place.clone()).unwrap();
        assert_eq!(
            m.env.recipient().unwrap(),
            Seat::from_key("worker.impl.a_2eb.1").unwrap()
        );
        assert_eq!(
            m.env.from_seat().unwrap(),
            Seat::from_key("topic.a_5fb.x.2").unwrap()
        );
        assert_eq!(m.to_json(), wire);
        let aside = crate::Aside {
            message: m.to_json(),
            place,
            accepted_at: None,
            skip: None,
            unskip: None,
            extra: Map::new(),
        };
        assert_eq!(aside.message().unwrap().to_json(), wire);
    }

    #[test]
    fn only_a_note_on_its_own_subject_can_address_a_worker_or_topic() {
        let place = Place::new(NOTES, 1);
        let (mut env, body) = Draft::new("note.assign", Value::Null)
            .stamp("noter", &crate::ScriptedClock::at_epoch());
        let subject = "note.topic.a.x.1";
        let bytes = serde_json::to_vec(&serde_json::json!({"env":env,"body":body})).unwrap();
        assert!(Message::decode_on(subject, &bytes, place.clone()).is_err());
        env.to_parts = Some(Seat::from_key("topic.a.x.1").unwrap().into());
        for kind in ["evt.x.y", "req.x.y", "reply.x.y"] {
            env.kind = kind.into();
            let bytes = serde_json::to_vec(&serde_json::json!({"env":env,"body":body})).unwrap();
            assert!(Message::decode(&bytes, place.clone()).is_err(), "{kind}");
        }
    }

    #[test]
    fn a_message_keeps_what_it_does_not_know() {
        let text = r#"{"env":{"id":"a","kind":"evt.x.y","v":1,"time":"20261218T000000Z",
            "sender":"x","about":{"repo":"r","later":1},"later":true},"body":{"n":1}}"#;
        let m = Message::decode(text.as_bytes(), Place::new(EVENTS, 4)).unwrap();
        assert_eq!(m.env.extra["later"], Value::Bool(true));
        assert_eq!(m.env.about.as_ref().unwrap().extra["later"], 1);
        let again = Message::decode(&m.encode(), Place::new(EVENTS, 4)).unwrap();
        assert_eq!(again, m);
        // The hub knows its own record by it, and nothing of the time is sent.
        let timed = m.clone().with_original_accepted_at(Time::UNIX_EPOCH);
        assert_eq!(timed.original_accepted_at(), Some(Time::UNIX_EPOCH));
        assert_eq!(timed, m);
        assert_eq!(timed.encode(), m.encode());
        assert!(m.to_json()["env"]["time"] == "20261218T000000Z");
        assert!(Message::decode(b"{\"env\":{}}", Place::new(EVENTS, 1)).is_err());
        let mut three = m.to_json();
        three["also"] = Value::Null;
        let three = serde_json::to_vec(&three).unwrap();
        assert!(Message::decode(&three, Place::new(EVENTS, 4)).is_err());
    }

    /// Both ways to read a message take the same ones, but for the nesting, and give the
    /// same message.
    #[test]
    fn a_message_from_a_value_is_the_one_from_its_bytes() {
        use serde_json::json;
        let read = |value: Value| {
            let place = Place::new(EVENTS, 4).with_accepted_at(Time::UNIX_EPOCH);
            let bytes = serde_json::to_vec(&value).unwrap();
            let decoded = Message::decode(&bytes, place.clone());
            let owned = Message::from_value(value.clone(), place.clone());
            assert_eq!(owned.is_ok(), decoded.is_ok(), "{value}: {owned:?}");
            if let (Ok(owned), Ok(decoded)) = (&owned, &decoded) {
                assert_eq!(owned, decoded);
                assert_eq!(owned.place, place);
                assert_eq!(owned.accepted_at(), place.accepted_at);
                assert_eq!(owned.to_json(), value);
            }
            owned
        };
        let env = json!({ "id": "a", "kind": "evt.x.y", "v": 1, "time": "20261218T000000Z",
            "sender": "x", "about": { "repo": "r", "later": 1 }, "later": { "n": [1, null] } });
        for body in [
            json!({ "n": 1.5 }),
            json!([1, { "a": null }]),
            json!("s"),
            Value::Null,
        ] {
            let m = read(json!({ "env": env, "body": body })).unwrap();
            assert_eq!(m.body, body);
            assert_eq!(m.env.extra["later"], env["later"]);
            assert_eq!(m.env.about.unwrap().extra["later"], 1);
        }
        for value in [
            json!([env, {}]),
            json!([]),
            json!("env"),
            Value::Null,
            json!({}),
            json!({ "env": env }),
            json!({ "body": {} }),
            json!({ "env": env, "body": {}, "also": null }),
            json!({ "env": [], "body": {} }),
            json!({ "env": null, "body": {} }),
        ] {
            assert!(read(value.clone()).is_err(), "{value}");
        }
        // Refused by the types of the envelope, and by `Envelope::check`.
        for (field, bad) in [
            ("v", json!("1")),
            ("time", json!("yesterday")),
            ("reply", Value::Null),
            ("about", json!(["r"])),
            ("id", json!("")),
            ("kind", json!("evt.x")),
            ("v", json!(0)),
            ("sender", json!("X")),
            ("host", json!("host-a")),
            ("about", json!({ "issue": 0 })),
        ] {
            let mut env = env.clone();
            env[field] = bad;
            assert!(read(json!({ "env": env, "body": {} })).is_err(), "{env}");
        }
        for field in ["id", "kind", "v", "time", "sender"] {
            let mut env = env.clone();
            env.as_object_mut().unwrap().remove(field);
            assert!(read(json!({ "env": env, "body": {} })).is_err(), "{field}");
        }
        // The limit on nesting is of the parser of bytes alone.
        let deep = (0..128).fold(Value::Null, |inner, _| Value::Array(vec![inner]));
        let value = json!({ "env": env, "body": deep });
        let place = Place::new(EVENTS, 4);
        assert!(Message::decode(&serde_json::to_vec(&value).unwrap(), place.clone()).is_err());
        assert_eq!(Message::from_value(value, place).unwrap().body, deep);
    }

    /// `envelope.v1`'s examples: each `ok` one is read, and no `bad` one.
    #[test]
    fn an_envelope_that_envelope_v1_refuses_is_not_read() {
        let dir = crate::testing::data::contracts().join("common/envelope.v1.examples");
        let mut seen = 0;
        for (kind, good) in [("ok", true), ("bad", false)] {
            for entry in std::fs::read_dir(dir.join(kind)).unwrap() {
                let path = entry.unwrap().path();
                let env: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
                let bytes = serde_json::to_vec(&serde_json::json!({ "env": env, "body": {} }));
                let read = Message::decode(&bytes.unwrap(), Place::new(EVENTS, 1));
                assert_eq!(read.is_ok(), good, "{}: {read:?}", path.display());
                seen += 1;
            }
        }
        assert!(seen >= 2);
        // Not an object of two keys, or a typed field's null: not read.
        let good = serde_json::json!({ "id": "a", "kind": "evt.feed.say", "v": 1,
            "time": "20261218T000000Z", "sender": "feed" });
        let seq = serde_json::to_vec(&serde_json::json!([good, {}])).unwrap();
        assert!(Message::decode(&seq, Place::new(EVENTS, 1)).is_err());
        let env = good.to_string();
        let twice = [
            format!(r#"{{"env":{env},"env":{env},"body":{{}}}}"#),
            format!(r#"{{"env":{env},"body":{{}},"body":1}}"#),
            format!(
                r#"{{"env":{},"body":{{}}}}"#,
                env.replacen('{', r#"{"v":2,"#, 1)
            ),
        ];
        for bytes in twice {
            let read = Message::decode(bytes.as_bytes(), Place::new(EVENTS, 1));
            assert!(read.is_err(), "{bytes}: {read:?}");
        }
        for field in [
            "reply",
            "about",
            "until",
            "to",
            "host",
            "seat_parts",
            "to_parts",
            "account",
            "model",
        ] {
            let mut env = good.clone();
            env[field] = Value::Null;
            let bytes = serde_json::to_vec(&serde_json::json!({ "env": env, "body": {} }));
            let read = Message::decode(&bytes.unwrap(), Place::new(EVENTS, 1));
            assert!(read.is_err(), "{field}: {read:?}");
        }
        let ok = |kind: &str| is_kind(kind);
        assert!(ok("evt.builder.not_run") && ok("note.assign") && ok("reply.rules.set"));
        assert!(!ok("evt.built") && !ok("note.a.b") && !ok("evt.Builder.x") && !ok("x.y.z"));
    }

    // From `crates/bus/src/lib.rs`.
    #[test]
    fn conflict_messages() {
        let e = HubError::Conflict {
            key: "prs".into(),
            expected: 0,
        };
        assert_eq!(e.to_string(), "state prs already exists");
        let e = HubError::Conflict {
            key: "prs".into(),
            expected: 7,
        };
        assert_eq!(e.to_string(), "state prs is no longer at revision 7");
    }

    // From `crates/bus/src/lib.rs`; its `check_state_key` half is v2's §8 and stays.
    #[test]
    fn kv_keys() {
        for ok in [
            "build-1",
            "build-1.w1.hgl-compiler-992",
            "landed.log",
            "a/b=c",
            "x_y",
        ] {
            assert!(check_kv_key(ok).is_ok(), "{ok}");
        }
        for bad in ["", ".a", "a.", "a..b", "a b", "a*", "a>"] {
            assert!(check_kv_key(bad).is_err(), "{bad}");
        }
    }

    // From `crates/bus/src/lib.rs`.
    #[tokio::test]
    async fn detached_delivery_is_inert() {
        let env = Draft::new("evt.x.y", Value::Null)
            .stamp("x", &crate::ScriptedClock::at_epoch())
            .0;
        let m = Message {
            env,
            body: Value::Null,
            place: Place::new(EVENTS, 3),
        };
        let d = Delivery::detached(m);
        d.ack().await.unwrap();
        d.nak(Duration::from_secs(15)).await.unwrap();
        d.in_progress().await.unwrap();
        d.term().await.unwrap();
        assert_eq!((d.place().seq, d.delivered), (3, 1));
    }
}
