//! The hub on NATS JetStream: the [`Hub`] trait as one hub identity has connected to the
//! server that [`crate::testing::layout`] laid out.
//!
//! Moved from v2's `crates/bus`: the connection and the watch for permissions violations
//! behind [`HubError::Denied`] (`lib.rs`: `Bus::open`, `guarded`; `connect.rs`:
//! `connect_with`), publishing once for an id (`feed.rs`), the durable consumer with
//! explicit acknowledgement and fetch by id (`notes.rs`, `feed.rs`: `event_find`), the
//! documents (`state.rs`, `kv_read.rs`), an earlier revision by sequence (`build.rs`:
//! `history_by_sequence`) and the bounded reader (`reader.rs`). A bucket for each unit,
//! `doc_<unit>`, is in place of `HGL_STATE`. Each unit has an account of its own, as v2's
//! `Accounts` layout gives each role one, and reaches the hub's account through what it
//! exports to it, under [`API_PREFIX`]: the hub, not the kit, holds a unit to its names.
//!
//! A request is kept in the stream [`REQUESTS`] (work-queue retention) until the unit's
//! one durable consumer, `req_<unit>`, has taken it and acknowledged it. Its
//! `Nats-Msg-Id` is its subject and id, so an ask again under the id stores nothing new
//! within the duplicate window. Its reply goes to the stream [`REPLIES`] on the subject
//! that the envelope's `reply` names, [`reply_subject`]: the same for each ask under the
//! id, published only by the unit, read only by the asker, the last one kept a day.

use std::collections::HashMap;
use std::future::Future;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_nats::jetstream::{
    self, AckKind, ErrorCode,
    consumer::{AckPolicy, DeliverPolicy, PullConsumer, pull},
    context::Publish,
    kv,
    stream::{ConsumerError, ConsumerErrorKind},
};
use async_trait::async_trait;
use futures::StreamExt;
use serde_json::Value;
use sha2::Digest;

use crate::clock::{Clock, Time};
use crate::hub::cred::Credential;
use crate::hub::{
    Acker, Answer, Deliveries, Delivery, Doc, Draft, EVENTS, Hub, HubError, Malformed, Message,
    NOTES, Place, Result, Revision, Revisions, SendReceipt, check_kv_key, check_name, is_kind,
    is_seat, reply_kind, unit_of,
};

/// Where a unit's account finds the hub's JetStream API (v2's `HUB_API_PREFIX`).
pub const API_PREFIX: &str = "JS.HUB.API";
/// The stream that keeps a request until its unit has taken it.
pub const REQUESTS: &str = crate::hub::memory::REQUESTS;
/// The stream of replies, the last one on each reply subject.
pub const REPLIES: &str = "REPLY";
/// The first token of a reply subject.
pub const REPLY_PREFIX: &str = "_reply";
/// Revisions kept for each key of a unit's bucket (v2's `STATE_HISTORY`).
pub const HISTORY: i64 = 5;
/// A delivery not acknowledged in this time comes again (v2's `INBOX_ACK_WAIT`).
pub const ACK_WAIT: Duration = Duration::from_secs(300);
/// Largest message, the encoded JSON, that is sent (v2's `MAX_NOTE_BYTES`).
pub const MAX_MESSAGE_BYTES: usize = 1 << 20;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Longest single pull; a longer wait is a pull again, so a reconnect is noticed.
const MAX_PULL: Duration = Duration::from_secs(30);
/// Largest batch one stream read asks for.
const READ_BATCH: usize = 256;
/// How long an ephemeral reader outlives its last use: no unit may delete a consumer.
const READER_IDLE: Duration = Duration::from_secs(5);
/// Pauses, in milliseconds, between attempts to open a reader at the consumer limit.
/// Together they outlast [`READER_IDLE`], so a finished reader's slot comes free.
const LIMIT_PAUSES_MS: [u64; 8] = [100, 200, 400, 800, 1600, 2000, 2000, 2000];

/// The bucket of a unit's documents.
pub fn bucket(unit: &str) -> String {
    format!("doc_{unit}")
}

/// The one durable consumer that takes a unit's requests.
pub fn request_consumer(unit: &str) -> String {
    format!("req_{unit}")
}

/// The durable consumer of `identity` under the name `durable`: `.` of the identity is
/// `+`, and `~` parts the two, neither of which an identity or a durable name holds.
pub fn consumer_name(identity: &str, durable: &str) -> String {
    format!("{}~{durable}", identity.replace('.', "+"))
}

/// The subject that the reply to the request `kind` of `id`, to `unit`, returns on, for
/// the asker of public key `nkey`: `_reply.<unit>.<nkey>.<digest of kind and id>`.
pub fn reply_subject(unit: &str, nkey: &str, kind: &str, id: &str) -> String {
    let digest = sha2::Sha256::digest(format!("{kind}\0{id}").as_bytes());
    let hex: String = digest[..16].iter().map(|b| format!("{b:02x}")).collect();
    format!("{REPLY_PREFIX}.{unit}.{nkey}.{hex}")
}

/// A connection to the hub on NATS, as one identity.
pub struct NatsHub {
    client: async_nats::Client,
    js: jetstream::Context,
    identity: String,
    nkey: String,
    url: String,
    clock: Arc<dyn Clock>,
    /// The hub's permissions violations on this connection, newest last (a few kept).
    denied: Arc<Mutex<Vec<String>>>,
    /// Woken on each violation, so a refused publish fails at once.
    denied_tick: Arc<tokio::sync::Notify>,
    stores: tokio::sync::Mutex<HashMap<String, kv::Store>>,
}

impl std::fmt::Debug for NatsHub {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut s = f.debug_struct("NatsHub");
        s.field("identity", &self.identity).field("url", &self.url);
        s.finish_non_exhaustive()
    }
}

impl NatsHub {
    /// Connect to `url` as the identity whose credential is in `seed_file`.
    pub async fn connect(url: &str, seed_file: &Path, clock: Arc<dyn Clock>) -> Result<Self> {
        let credential = Credential::load(seed_file)?;
        Self::connect_with(url, &credential, clock).await
    }

    /// Connect to `url` with `credential`.
    pub async fn connect_with(url: &str, cred: &Credential, clock: Arc<dyn Clock>) -> Result<Self> {
        let denied: Arc<Mutex<Vec<String>>> = Arc::default();
        let denied_tick = Arc::new(tokio::sync::Notify::new());
        let (seen, tick) = (denied.clone(), denied_tick.clone());
        let client = async_nats::ConnectOptions::new()
            .name(format!("hgl-ai {}", cred.identity))
            .connection_timeout(CONNECT_TIMEOUT)
            // An identity may subscribe to its own inbox only (hgl-ai#111).
            .custom_inbox_prefix(cred.inbox_prefix())
            .event_callback(move |ev| {
                let (seen, tick) = (seen.clone(), tick.clone());
                async move {
                    if let async_nats::Event::ServerError(async_nats::ServerError::Other(m)) = &ev
                        && m.to_ascii_lowercase().contains("permissions violation")
                    {
                        tracing::warn!("hub: {m}");
                        if let Ok(mut d) = seen.lock() {
                            d.push(m.clone());
                            let n = d.len();
                            d.drain(..n.saturating_sub(16));
                        }
                        tick.notify_waiters();
                    }
                }
            })
            .nkey(cred.seed().to_owned())
            .connect(url)
            .await
            .map_err(|e| HubError::Unreachable {
                url: url.to_owned(),
                reason: e.to_string(),
            })?;
        Ok(Self {
            js: jetstream::with_prefix(client.clone(), API_PREFIX),
            client,
            identity: cred.identity.clone(),
            nkey: cred.public_key(),
            url: url.to_owned(),
            clock,
            denied,
            denied_tick,
            stores: tokio::sync::Mutex::default(),
        })
    }

    /// The deliveries of `consumer`, settled on this connection.
    fn deliveries(&self, consumer: PullConsumer) -> Deliveries {
        let client = self.client.clone();
        let each = move |m| Ok(delivery(m, client.clone()));
        pulled(consumer).map(each).boxed()
    }

    /// Take a recorded violation for `subject`, if the hub reported one.
    fn take_denied(&self, subject: &str) -> bool {
        let Ok(mut d) = self.denied.lock() else {
            return false;
        };
        let quoted = format!("\"{subject}\"");
        let at = d.iter().position(|m| m.contains(&quoted));
        at.map(|i| d.remove(i)).is_some()
    }

    fn denial(&self, subject: &str) -> HubError {
        HubError::Denied {
            subject: subject.to_owned(),
            who: self.identity.clone(),
        }
    }

    /// Run a publish to `subject`, failing at once with [`HubError::Denied`] when the hub
    /// reports a permissions violation for it, instead of waiting out the reply timeout.
    async fn guarded<T>(&self, subject: &str, fut: impl Future<Output = Result<T>>) -> Result<T> {
        let refused = async {
            loop {
                let woken = self.denied_tick.notified();
                if self.take_denied(subject) {
                    return;
                }
                woken.await;
            }
        };
        tokio::select! {
            r = fut => r.map_err(|e| match self.take_denied(subject) {
                true => self.denial(subject),
                false => e,
            }),
            () = refused => Err(self.denial(subject)),
        }
    }

    /// A NATS failure: [`HubError::Unreachable`] where the hub did not answer, else
    /// [`HubError::Invalid`].
    fn failed(&self, what: &str, e: impl Into<async_nats::Error>) -> HubError {
        let e: async_nats::Error = e.into();
        let reason = missing_hint(format!("{what}: {e}"));
        let connected = self.client.connection_state() == async_nats::connection::State::Connected;
        match is_unreachable(&*e) || !connected {
            true => HubError::Unreachable {
                url: self.url.clone(),
                reason,
            },
            false => HubError::Invalid(reason),
        }
    }

    /// Stamp `draft` as this identity.
    fn message(&self, draft: Draft) -> Message {
        let (env, body) = draft.stamp(&self.identity, self.clock.as_ref());
        let place = Place::new("", 0);
        Message { env, body, place }
    }

    /// Publish `msg` on `subject` once for `msg_id` and return where the hub put it.
    async fn put_once(&self, subject: &str, msg_id: &str, msg: &Message) -> Result<SendReceipt> {
        let bytes = msg.encode();
        if bytes.len() > MAX_MESSAGE_BYTES {
            let n = bytes.len();
            let why = format!("{subject}: {n} bytes encoded; the limit is {MAX_MESSAGE_BYTES}");
            return Err(HubError::Invalid(why));
        }
        let publish = Publish::build().message_id(msg_id).payload(bytes.into());
        let what = format!("publishing {subject}");
        let ack = self
            .guarded(subject, async {
                let ack = self.js.send_publish(subject.to_owned(), publish).await;
                ack.map_err(|e| self.failed(&what, e))?
                    .await
                    .map_err(|e| self.failed(&what, e))
            })
            .await?;
        Ok(SendReceipt {
            id: msg.env.id.clone(),
            place: Place::new(&ack.stream, ack.sequence),
            duplicate: ack.duplicate,
        })
    }

    /// The store of `bucket`, opened once.
    async fn store(&self, bucket: &str) -> Result<kv::Store> {
        let mut stores = self.stores.lock().await;
        if let Some(store) = stores.get(bucket) {
            return Ok(store.clone());
        }
        let subject = format!("{API_PREFIX}.STREAM.INFO.KV_{bucket}");
        let store = self.guarded(&subject, async {
            let store = self.js.get_key_value(bucket).await;
            store.map_err(|e| self.failed(&format!("opening bucket {bucket}"), e))
        });
        let store = store.await?;
        stores.insert(bucket.to_owned(), store.clone());
        Ok(store)
    }

    async fn stream(&self, name: &str) -> Result<jetstream::stream::Stream<()>> {
        let stream = self.js.get_stream_no_info(name).await;
        stream.map_err(|e| self.failed(&format!("opening stream {name}"), e))
    }

    /// Create or update the consumer `config` on `stream`, guarded on the subject that
    /// creates it, which names its filter: a durable where it has a durable name, else an
    /// ephemeral reader of its own name, waiting out the consumer limit.
    async fn consumer(&self, stream: &str, config: pull::Config) -> Result<PullConsumer> {
        let config = match config.durable_name {
            Some(_) => config,
            None => pull::Config {
                name: Some(crate::hub::new_id()),
                ack_policy: AckPolicy::None,
                inactive_threshold: READER_IDLE,
                memory_storage: true,
                ..config
            },
        };
        let name = config.durable_name.clone().or(config.name.clone());
        let filter = match config.filter_subject.as_str() {
            "" => String::new(),
            f => format!(".{f}"),
        };
        let name = name.unwrap_or_default();
        let subject = format!("{API_PREFIX}.CONSUMER.CREATE.{stream}.{name}{filter}");
        let s = self.stream(stream).await?;
        let made = past_the_limit(|| s.create_consumer(config.clone()));
        let made = self.guarded(&subject, async {
            let what = format!("opening {stream}/{name}");
            Box::pin(made).await.map_err(|e| self.failed(&what, e))
        });
        made.await
    }

    /// Read the reader `reader` to its end, until `visit` says it has what it wants.
    async fn read_to_end(
        &self,
        reader: &PullConsumer,
        what: &str,
        mut visit: impl FnMut(&jetstream::Message) -> bool,
    ) -> Result<()> {
        loop {
            let batch = reader.fetch().max_messages(READ_BATCH).messages().await;
            let mut batch = batch.map_err(|e| self.failed(what, e))?;
            let mut pending = None;
            while let Some(m) = batch.next().await {
                let m = m.map_err(|e| self.failed(what, e))?;
                pending = m.info().ok().map(|i| i.pending);
                if visit(&m) {
                    return Ok(());
                }
            }
            if pending.is_none_or(|p| p == 0) {
                return Ok(());
            }
        }
    }

    /// The message of `stream` whose `Nats-Msg-Id` is `id`: every header read, the first
    /// that matches fetched whole (`event_find`).
    async fn find(&self, stream: &str, id: &str) -> Result<Option<Message>> {
        let config = pull::Config {
            deliver_policy: DeliverPolicy::All,
            headers_only: true,
            ..Default::default()
        };
        let reader = self.consumer(stream, config).await?;
        let mut found = None;
        self.read_to_end(&reader, &format!("reading {stream}"), |m| {
            let msg_id = m
                .headers
                .as_ref()
                .and_then(|h| h.get(async_nats::header::NATS_MESSAGE_ID));
            if msg_id.is_some_and(|v| v.as_str() == id) {
                found = m.info().ok().map(|i| i.stream_sequence);
            }
            found.is_some()
        })
        .await?;
        let Some(seq) = found else {
            return Ok(None);
        };
        let raw = self.stream(stream).await?.get_raw_message(seq).await;
        let raw = raw.map_err(|e| self.failed(&format!("reading {stream}/{seq}"), e))?;
        Ok(Message::decode(&raw.payload, Place::new(stream, seq)).ok())
    }

    async fn write(
        &self,
        name: &str,
        value: Value,
        expected: Option<Revision>,
    ) -> Result<Revision> {
        let (unit, key) = check_doc(name)?;
        let bucket = bucket(unit);
        let bytes = serde_json::to_vec(&value).expect("a value is JSON").into();
        let store = self.store(&bucket).await?;
        let conflict = |expected| HubError::Conflict {
            key: name.to_owned(),
            expected,
        };
        let subject = format!("{API_PREFIX}.$KV.{bucket}.{key}");
        let written = self.guarded(&subject, async {
            match expected {
                None => store.create(key, bytes).await.map_err(|e| match e.kind() {
                    kv::CreateErrorKind::AlreadyExists => conflict(0),
                    _ => self.failed(&format!("creating {name}"), e),
                }),
                Some(r) => store
                    .update(key, bytes, r.0)
                    .await
                    .map_err(|e| match e.kind() {
                        kv::UpdateErrorKind::WrongLastRevision => conflict(r.0),
                        _ => self.failed(&format!("writing {name}"), e),
                    }),
            }
        });
        written.await.map(Revision)
    }
}

/// The messages of `consumer`, one pull at a time, so a message is given only to a
/// reader that waits for it; a pull that fails is made again.
fn pulled(consumer: PullConsumer) -> impl futures::Stream<Item = jetstream::Message> + Send {
    futures::stream::unfold(consumer, |consumer| async move {
        loop {
            match next_of(&consumer).await {
                Ok(Some(msg)) => return Some((msg, consumer)),
                Ok(None) => {}
                Err(e) => {
                    // The hub went away or refused the pull: wait, and pull again.
                    tracing::debug!("pulling: {e}");
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            }
        }
    })
}

/// The next message of `consumer`, or `None` where none came in one pull.
async fn next_of(c: &PullConsumer) -> std::result::Result<Option<jetstream::Message>, String> {
    let batch = c.batch().max_messages(1).expires(MAX_PULL).messages().await;
    let mut batch = batch.map_err(|e| e.to_string())?;
    // A hang guard: a pull that the hub dropped with its connection never ends itself.
    match tokio::time::timeout(MAX_PULL + Duration::from_secs(5), batch.next()).await {
        Ok(Some(Ok(m))) => Ok(Some(m)),
        Ok(Some(Err(e))) => Err(e.to_string()),
        Ok(None) | Err(_) => Ok(None),
    }
}

fn place_of(msg: &jetstream::Message) -> (Place, u64) {
    match msg.info() {
        Ok(i) => (
            Place::new(i.stream, i.stream_sequence),
            u64::try_from(i.delivered).unwrap_or(1),
        ),
        Err(_) => (Place::new("", 0), 1),
    }
}

fn delivery(msg: jetstream::Message, client: async_nats::Client) -> Delivery {
    let subject = msg.subject.to_string();
    let (place, delivered) = place_of(&msg);
    let message = Message::decode(&msg.payload, place.clone()).map_err(|reason| Malformed {
        subject: subject.clone(),
        place,
        bytes: msg.payload.to_vec(),
        reason,
    });
    let settled = AtomicBool::new(false);
    let acker = NatsAck {
        msg: Some(msg),
        client,
        settled,
    };
    Delivery::new(subject, message, delivered, Box::new(acker))
}

/// One delivery's settlement on JetStream.
struct NatsAck {
    msg: Option<jetstream::Message>,
    client: async_nats::Client,
    settled: AtomicBool,
}

fn unsettled(e: async_nats::Error) -> HubError {
    let reason = format!("settling a delivery: {e}");
    HubError::Unreachable {
        url: String::new(),
        reason,
    }
}

impl NatsAck {
    fn first(&self) -> bool {
        !self.settled.swap(true, Ordering::SeqCst)
    }

    async fn signal(&self, kind: AckKind, settles: bool) -> Result<()> {
        let Some(msg) = self.msg.as_ref().filter(|_| !settles || self.first()) else {
            return Ok(());
        };
        msg.ack_with(kind).await.map_err(unsettled)?;
        self.client.flush().await.map_err(|e| unsettled(e.into()))
    }
}

#[async_trait]
impl Acker for NatsAck {
    async fn ack(&self) -> Result<()> {
        match (&self.msg, self.first()) {
            (Some(msg), true) => msg.double_ack().await.map_err(unsettled),
            _ => Ok(()),
        }
    }

    async fn nak(&self, delay: Duration) -> Result<()> {
        let delay = (!delay.is_zero()).then_some(delay);
        self.signal(AckKind::Nak(delay), true).await
    }

    async fn term(&self) -> Result<()> {
        self.signal(AckKind::Term, true).await
    }

    async fn in_progress(&self) -> Result<()> {
        self.signal(AckKind::Progress, false).await
    }
}

impl Drop for NatsAck {
    /// A delivery dropped unsettled, as by a reader that stopped, comes again at once.
    fn drop(&mut self) {
        let rt = tokio::runtime::Handle::try_current();
        if let (Some(msg), true, Ok(rt)) = (self.msg.take(), self.first(), rt) {
            let client = self.client.clone();
            rt.spawn(async move {
                drop(msg.ack_with(AckKind::Nak(None)).await);
                drop(client.flush().await);
            });
        }
    }
}

/// A stream or bucket that the hub does not have (JetStream 10059) says what makes it
/// (`missing`).
fn missing_hint(reason: String) -> String {
    match reason.contains("error code 10059") {
        true => format!("{reason}; the hub's layout is not applied"),
        false => reason,
    }
}

/// Whether a JetStream request failed because the hub timed out or had no responders
/// (exit 10), rather than a refusal (`is_unreachable_request`).
fn is_unreachable(err: &(dyn std::error::Error + 'static)) -> bool {
    use jetstream::context::{PublishError, PublishErrorKind, RequestError, RequestErrorKind};
    let mut cur: Option<&(dyn std::error::Error + 'static)> = Some(err);
    while let Some(e) = cur {
        if let Some(req) = e.downcast_ref::<RequestError>() {
            return matches!(
                req.kind(),
                RequestErrorKind::TimedOut | RequestErrorKind::NoResponders
            );
        }
        if let Some(p) = e.downcast_ref::<PublishError>() {
            return matches!(
                p.kind(),
                PublishErrorKind::TimedOut | PublishErrorKind::BrokenPipe
            );
        }
        cur = e.source();
    }
    false
}

/// `create` again after each pause while it is refused at the consumer limit; any other
/// answer, and the last refusal, is returned (`reader::past_the_limit`).
async fn past_the_limit<T, F>(
    mut create: impl FnMut() -> F,
) -> std::result::Result<T, ConsumerError>
where
    F: Future<Output = std::result::Result<T, ConsumerError>>,
{
    for pause in LIMIT_PAUSES_MS {
        match create().await {
            Err(e) if at_limit(&e) => {
                tracing::debug!("no consumer slot for a reader, retrying in {pause} ms: {e}");
                tokio::time::sleep(Duration::from_millis(pause)).await;
            }
            answer => return answer,
        }
    }
    create().await
}

fn at_limit(e: &ConsumerError) -> bool {
    matches!(
        e.kind(),
        ConsumerErrorKind::JetStream(api) if api.error_code() == ErrorCode::MAXIMUM_CONSUMERS_LIMIT
    )
}

/// A KV message that holds a value, not a delete or a purge (`kv_read::is_put`).
fn is_put(headers: Option<&async_nats::HeaderMap>) -> bool {
    let Some(headers) = headers else { return true };
    if let Some(op) = headers.get("KV-Operation") {
        return !matches!(op.as_str(), "DEL" | "PURGE");
    }
    !headers
        .get("Nats-Marker-Reason")
        .is_some_and(|reason| matches!(reason.as_str(), "MaxAge" | "Purge" | "Remove"))
}

fn doc_of(name: &str, bytes: &[u8], revision: u64, created: time::OffsetDateTime) -> Result<Doc> {
    let value = serde_json::from_slice(bytes)
        .map_err(|e| HubError::Invalid(format!("{name} at {revision} is not JSON: {e}")))?;
    let created = chrono::DateTime::from_timestamp(created.unix_timestamp(), created.nanosecond());
    Ok(Doc {
        name: name.to_owned(),
        value,
        revision: Revision(revision),
        created: created.unwrap_or_default(),
    })
}

/// `doc.<unit>.<key>`: the unit a token, and the key a bucket key, `a/b=c` too.
fn check_doc(name: &str) -> Result<(&str, &str)> {
    let invalid = || HubError::Invalid(format!("{name:?} is not a doc.<unit>.<key>"));
    let rest = name.strip_prefix("doc.").ok_or_else(invalid)?;
    let (unit, key) = rest.split_once('.').ok_or_else(invalid)?;
    if !is_token(unit) {
        return Err(invalid());
    }
    check_kv_key(key)?;
    Ok((unit, key))
}

fn is_token(t: &str) -> bool {
    let ok = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
    !t.is_empty() && t.chars().all(ok)
}

/// A subscription filter of `evt.` or `note.`: tokens, or `*`, and `>` last.
fn stream_of_filter(f: &str) -> Option<&'static str> {
    let tokens: Vec<&str> = f.split('.').collect();
    let last = tokens.len() - 1;
    let good = |(i, t): (usize, &&str)| (*t == ">" && i == last) || *t == "*" || is_token(t);
    match (tokens.iter().enumerate().all(good), tokens[0]) {
        (true, "evt") => Some(EVENTS),
        (true, "note") => Some(NOTES),
        _ => None,
    }
}

#[async_trait]
impl Hub for NatsHub {
    fn identity(&self) -> &str {
        &self.identity
    }

    fn clock(&self) -> Arc<dyn Clock> {
        self.clock.clone()
    }

    async fn publish(&self, event: Draft) -> Result<SendReceipt> {
        check_name("evt", &event.kind)?;
        let subject = event.kind.clone();
        let msg = self.message(event);
        self.put_once(&subject, &msg.env.id, &msg).await
    }

    async fn send_note(&self, seat: &str, note: Draft) -> Result<SendReceipt> {
        // `envelope.v1`: a kind `note.<word>`, to a seat.
        if !is_kind(&note.kind) || !note.kind.starts_with("note.") || !is_seat(seat) {
            let why = format!("a note of kind {:?} to seat {seat:?}", note.kind);
            return Err(HubError::Invalid(why));
        }
        let subject = format!("note.{seat}");
        let mut msg = self.message(note);
        msg.env.to = Some(seat.to_owned());
        self.put_once(&subject, &msg.env.id, &msg).await
    }

    async fn request(&self, request: Draft, until: Time) -> Result<Answer> {
        check_name("req", &request.kind)?;
        let subject = request.kind.clone();
        let mut msg = self.message(request);
        let id = msg.env.id.clone();
        let unit = unit_of(&subject).unwrap_or_default();
        let reply = reply_subject(unit, &self.nkey, &subject, &id);
        msg.env.until = Some(until);
        msg.env.reply = Some(reply.clone());
        self.put_once(&subject, &format!("{subject}:{id}"), &msg)
            .await?;
        // The reply, there already for an ask again, or to come.
        let config = pull::Config {
            deliver_policy: DeliverPolicy::LastPerSubject,
            filter_subject: reply.clone(),
            ..Default::default()
        };
        let mut replies = Box::pin(pulled(self.consumer(REPLIES, config).await?));
        let wait = async {
            while let Some(m) = replies.next().await {
                match Message::decode(&m.payload, place_of(&m).0) {
                    Ok(r) => return Answer::Reply(Box::new(r)),
                    Err(why) => tracing::warn!("a reply on {reply} that is not read: {why}"),
                }
            }
            Answer::NoAnswer { id: id.clone() }
        };
        Ok(tokio::select! {
            answer = wait => answer,
            () = self.clock.until(until) => Answer::NoAnswer { id: id.clone() },
        })
    }

    async fn requests(&self, unit: &str) -> Result<Deliveries> {
        if !is_token(unit) {
            return Err(HubError::Invalid(format!("{unit:?} is not a unit")));
        }
        check_name("req", &format!("req.{unit}.x"))?;
        let config = pull::Config {
            durable_name: Some(request_consumer(unit)),
            description: Some(format!("the requests of {unit}")),
            filter_subject: format!("req.{unit}.>"),
            ack_policy: AckPolicy::Explicit,
            ack_wait: ACK_WAIT,
            max_deliver: -1,
            ..Default::default()
        };
        let consumer = self.consumer(REQUESTS, config).await?;
        Ok(self.deliveries(consumer))
    }

    async fn answer(&self, request: &Message, body: Value) -> Result<()> {
        let (id, kind) = (&request.env.id, &request.env.kind);
        let subject = request.env.reply.clone();
        let subject =
            subject.ok_or_else(|| HubError::NoRoute(format!("request {id} has no reply")))?;
        // `reply.v1`: it names the request it answers.
        if body.get("id").and_then(Value::as_str) != Some(id.as_str()) {
            let why = format!("a reply to {id} names another request");
            return Err(HubError::Invalid(why));
        }
        // On a reply subject of the unit that the request is to.
        let unit = unit_of(kind).unwrap_or_default();
        let rest = subject.strip_prefix(&format!("{REPLY_PREFIX}.{unit}."));
        let tokens: Vec<&str> = rest.unwrap_or_default().split('.').collect();
        if !kind.starts_with("req.") || tokens.len() != 2 || !tokens.iter().all(|t| is_token(t)) {
            let why = format!("{subject} is not a reply subject of {kind}");
            return Err(HubError::Invalid(why));
        }
        let mut draft = Draft::new(reply_kind(kind), body);
        draft.about = request.env.about.clone();
        let reply = self.message(draft);
        self.put_once(&subject, &reply.env.id, &reply)
            .await
            .map(drop)
    }

    async fn consume(&self, durable: &str, filters: &[String]) -> Result<Deliveries> {
        if !is_token(durable) {
            return Err(HubError::Invalid(format!(
                "{durable:?} is not a durable name"
            )));
        }
        if let Some(f) = filters.iter().find(|f| stream_of_filter(f).is_none()) {
            let why = format!("{f:?} is not a filter of evt. or note.");
            return Err(HubError::Invalid(why));
        }
        let mut all = Vec::new();
        for stream in [EVENTS, NOTES] {
            let of = |f: &&String| stream_of_filter(f) == Some(stream);
            let filter_subjects: Vec<String> = filters.iter().filter(of).cloned().collect();
            if filter_subjects.is_empty() {
                continue;
            }
            let config = pull::Config {
                durable_name: Some(consumer_name(&self.identity, durable)),
                description: Some(format!("{durable} of {}", self.identity)),
                ack_policy: AckPolicy::Explicit,
                ack_wait: ACK_WAIT,
                max_deliver: -1,
                filter_subjects,
                ..Default::default()
            };
            all.push(self.deliveries(self.consumer(stream, config).await?));
        }
        Ok(futures::stream::select_all(all).boxed())
    }

    async fn fetch(&self, id: &str) -> Result<Option<Message>> {
        for stream in [EVENTS, NOTES] {
            if let Some(m) = self.find(stream, id).await? {
                return Ok(Some(m));
            }
        }
        Ok(None)
    }

    /// Settled only at or below the consumer's acknowledgement floor: JetStream says no
    /// more of one message, so one settled above it reads as not settled yet.
    async fn settled(&self, identity: &str, durable: &str, place: &Place) -> Result<bool> {
        let s = self.stream(&place.stream).await?;
        match s.consumer_info(consumer_name(identity, durable)).await {
            Ok(info) => Ok(info.ack_floor.stream_sequence >= place.seq),
            Err(e) if e.kind() == jetstream::context::ConsumerInfoErrorKind::NotFound => Ok(false),
            Err(e) => Err(self.failed("reading a consumer", e)),
        }
    }

    async fn doc_get(&self, name: &str) -> Result<Option<Doc>> {
        let (unit, key) = check_doc(name)?;
        let entry = self.store(&bucket(unit)).await?.entry(key).await;
        match entry.map_err(|e| self.failed(&format!("reading {name}"), e))? {
            Some(e) if e.operation == kv::Operation::Put => {
                doc_of(name, &e.value, e.revision, e.created).map(Some)
            }
            _ => Ok(None),
        }
    }

    async fn doc_get_at(&self, name: &str, revision: Revision) -> Result<Option<Doc>> {
        let (unit, key) = check_doc(name)?;
        let bucket = bucket(unit);
        let store = self.store(&bucket).await?;
        // Not the store's own get by revision, which prints where the subject differs.
        match store.stream.direct_get(revision.0).await {
            Ok(m)
                if m.subject.as_str() == format!("$KV.{bucket}.{key}")
                    && is_put(Some(&m.headers)) =>
            {
                doc_of(name, &m.payload, m.sequence, m.time).map(Some)
            }
            Ok(_) => Ok(None),
            Err(e) if e.kind() == jetstream::stream::DirectGetErrorKind::NotFound => Ok(None),
            Err(e) => Err(self.failed(&format!("reading {name} at {revision}"), e)),
        }
    }

    async fn doc_create(&self, name: &str, value: Value) -> Result<Revision> {
        self.write(name, value, None).await
    }

    async fn doc_update(&self, name: &str, value: Value, revision: Revision) -> Result<Revision> {
        self.write(name, value, Some(revision)).await
    }

    /// On a reader from the current revision: a watch's push consumer cannot deliver to
    /// another account.
    async fn doc_watch(&self, name: &str) -> Result<Revisions> {
        let (unit, key) = check_doc(name)?;
        let bucket = bucket(unit);
        let config = pull::Config {
            deliver_policy: DeliverPolicy::LastPerSubject,
            filter_subject: format!("$KV.{bucket}.{key}"),
            ..Default::default()
        };
        let reader = self.consumer(&format!("KV_{bucket}"), config).await?;
        let name = name.to_owned();
        let docs = pulled(reader).filter(|m| std::future::ready(is_put(m.headers.as_ref())));
        Ok(docs
            .map(move |m| {
                let info = m.info().map_err(|e| HubError::Invalid(e.to_string()))?;
                doc_of(&name, &m.payload, info.stream_sequence, info.published)
            })
            .boxed())
    }

    async fn doc_keys(&self, prefix: &str) -> Result<Vec<String>> {
        let invalid = || HubError::Invalid(format!("{prefix:?} is not under doc.<unit>."));
        let rest = prefix.strip_prefix("doc.").ok_or_else(invalid)?;
        let (unit, keys) = rest.split_once('.').ok_or_else(invalid)?;
        let bucket = bucket(unit);
        let config = pull::Config {
            deliver_policy: DeliverPolicy::LastPerSubject,
            filter_subject: format!("$KV.{bucket}.>"),
            headers_only: true,
            ..Default::default()
        };
        let reader = self.consumer(&format!("KV_{bucket}"), config).await?;
        let mut out = Vec::new();
        let stem = format!("$KV.{bucket}.");
        self.read_to_end(&reader, &format!("listing {prefix}"), |m| {
            let key = m.subject.as_str().strip_prefix(&stem).unwrap_or_default();
            if key.starts_with(keys) && is_put(m.headers.as_ref()) {
                out.push(format!("doc.{unit}.{key}"));
            }
            false
        })
        .await?;
        out.sort();
        out.dedup();
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refusal(code: u64) -> ConsumerError {
        let api = serde_json::from_value(serde_json::json!({
            "code": 400, "err_code": code, "description": "refused"
        }))
        .unwrap();
        ConsumerErrorKind::JetStream(api).into()
    }

    /// Run `past_the_limit` against a hub that refuses `refusals` times with `code`.
    async fn run(code: u64, refusals: usize) -> (bool, usize, Duration) {
        let started = tokio::time::Instant::now();
        let mut calls = 0;
        let answer = past_the_limit(|| {
            calls += 1;
            let refused = calls <= refusals;
            async move { if refused { Err(refusal(code)) } else { Ok(()) } }
        })
        .await;
        (answer.is_ok(), calls, started.elapsed())
    }

    #[tokio::test(start_paused = true)]
    async fn a_reader_refused_at_the_limit_is_retried_until_a_slot_is_free() {
        let (ok, calls, waited) = run(10026, 3).await;
        assert_eq!((ok, calls), (true, 4));
        assert_eq!(waited, Duration::from_millis(100 + 200 + 400));
    }

    #[tokio::test(start_paused = true)]
    async fn the_retries_end_after_outlasting_an_idle_reader() {
        let (ok, calls, waited) = run(10026, usize::MAX).await;
        assert_eq!((ok, calls), (false, LIMIT_PAUSES_MS.len() + 1));
        assert!(waited > READER_IDLE, "{waited:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn another_refusal_is_not_retried() {
        let (ok, calls, waited) = run(10059, 1).await;
        assert_eq!((ok, calls, waited), (false, 1, Duration::ZERO));
    }

    /// A deleted or purged key holds no value; a marker of age or removal neither.
    #[test]
    fn kv_puts() {
        let mut h = async_nats::HeaderMap::new();
        assert!(is_put(None) && is_put(Some(&h)));
        h.insert("KV-Operation", "DEL");
        assert!(!is_put(Some(&h)));
        let mut m = async_nats::HeaderMap::new();
        m.insert("Nats-Marker-Reason", "MaxAge");
        assert!(!is_put(Some(&m)));
    }

    #[test]
    fn missing_hint() {
        let e =
            super::missing_hint("stream EVT: stream not found (code 404, error code 10059)".into());
        assert!(e.contains("layout is not applied"), "{e}");
        assert!(!super::missing_hint("stream EVT: timed out".into()).contains("layout"));
    }

    #[test]
    fn names() {
        assert_eq!(
            consumer_name("bridge.host-a", "bridge"),
            "bridge+host-a~bridge"
        );
        assert_ne!(consumer_name("a.b", "c"), consumer_name("a", "b~c"));
        let r = reply_subject("lander", "UKEY", "req.lander.land", &"x".repeat(160));
        assert!(r.starts_with("_reply.lander.UKEY.") && r.len() < 64, "{r}");
        assert_ne!(r, reply_subject("lander", "UKEY", "req.lander.land", "y"));
        assert_eq!(check_doc("doc.u.a/b=c").unwrap(), ("u", "a/b=c"));
        for bad in ["doc.u", "doc..k", "doc.u.a b", "evt.u.k", "doc.u.k."] {
            assert!(check_doc(bad).is_err(), "{bad}");
        }
        assert_eq!(stream_of_filter("evt.*.up"), Some(EVENTS));
        assert_eq!(stream_of_filter("note.w1"), Some(NOTES));
        for bad in ["evt..x", "evt.a b", "evt.>.x", "req.a.>", "doc.a.>"] {
            assert_eq!(stream_of_filter(bad), None, "{bad}");
        }
    }
}
