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
//! A request is kept in the stream [`REQUESTS`] (work-queue retention, no age) until the
//! shared or host consumer has taken it and acknowledged it. Its
//! `Nats-Msg-Id` is its kind and id, so an ask again under the id stores nothing new
//! within the duplicate window. Its reply goes to the stream [`REPLIES`] on the subject
//! that the envelope's `reply` names, [`reply_subject`]: the same for each ask under the
//! id by one key, published only by the unit, a reader of it made only by an identity of
//! the asker's key, the last one kept a day.
//!
//! The envelope's sender is the identity that the hub knows the key as: the layout marks
//! each key's rights with its identity ([`IDENTITY_MARK`]), the hub answers each key its
//! own rights ([`USER_INFO`]), and a credential whose `user` names another is refused. A
//! reply carries the binding of its request ([`REQUEST_HEADER`]), so an ask again under the
//! id with other content is not given that reply.
//!
//! What a unit reads is its `unit.toml`'s `consumes`, where the layout was given it. The
//! hub itself refuses a bucket, a key of one, and the notes. It does not see the filters
//! of a durable that has several, nor the subject behind a sequence, so of the events it
//! gives a unit the stream, and this client refuses the subjects that the hub's marks on
//! the key ([`READ_MARK`]) do not name.
//!
//! setting Every pull_for: 2s | file | rules: fallback for kit.pull_for

use std::collections::{BTreeSet, HashMap};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_nats::StatusCode;
use async_nats::jetstream::{
    self, AckKind, ErrorCode,
    consumer::{AckPolicy, DeliverPolicy, FromConsumer, IntoConsumerConfig, PullConsumer, pull},
    context::{Publish, PublishErrorKind},
    kv,
    message::StreamMessage,
    stream::{
        ConsumerCreateStrictErrorKind, ConsumerError, ConsumerErrorKind, ConsumerUpdateErrorKind,
    },
};
use async_trait::async_trait;
use futures::stream::BoxStream;
use futures::{Stream, StreamExt, TryStreamExt};
use serde_json::Value;
use sha2::Digest;

use crate::clock::{Clock, Time, whole_second_up};
use crate::hub::cred::Credential;
use crate::hub::{
    Acker, Answer, Deliveries, Delivery, Doc, DocRow, DocRows, DocWrite, Draft, EVENTS, EventStep,
    EventsFence, ExpectedTail, HOST_PREFIX, Held, Hub, HubError, Malformed, Message, NOTES,
    NoteInbox, NoteTarget, Place, ReplyTarget, ReplyWrite, Result, Revision, Revisions, Seat,
    SendReceipt, StreamState, UnreadDoc, ack_wait, another_request, binding, bucket_made_again,
    check_durable, check_event_filters, check_inbox_filters, check_kv_key, check_limit,
    check_message_stream, check_name, control_inbox_filters, covers, event_step,
    expiring_control_filters, expiring_note_filters, first_after, gap_before, is_host, is_reply_to,
    is_sender, is_token, matches, needs_host, reply_kind, returns, stream_and_subject, unit_of,
};
use crate::settings::{self, Every};

mod direct;
mod held;
pub mod maintenance;
mod recovery;
use recovery::{Backoff, Recovery, Renewal};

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
/// The most that a delivery neither acknowledged nor extended takes to come again (v2's
/// `INBOX_ACK_WAIT`): the default of `[kit] ack_wait`, for the requests of a service, and of
/// `serial_ack_wait`, for events and notes, and the wait of a seat's inbox.
pub const ACK_WAIT: Duration = Duration::from_secs(300);
/// No cap on the deliveries that a durable has given and not had settled: one held, or put
/// off for a while, keeps its slot, so under a cap enough of them stop what comes after. For
/// a seat's inbox and a unit's requests; a durable of events or notes is serial.
const UNCAPPED: i64 = -1;
/// Largest message, the encoded JSON, that is sent (v2's `MAX_NOTE_BYTES`).
pub const MAX_MESSAGE_BYTES: usize = 1 << 20;
/// Largest document: a message and what a unit keeps beside it, as a held message's
/// place, reason and consumer.
pub const MAX_DOC_BYTES: usize = MAX_MESSAGE_BYTES + (64 << 10);
/// The first token of the subject that the layout denies each identity to subscribe to,
/// `_identity.<identity>`: a mark that grants nothing, by which the hub says which
/// identity a key is.
pub const IDENTITY_MARK: &str = "_identity";
/// The layout marks per-host keys separately. A fixed identity may also contain dots.
pub(crate) const HOST_MARK: &str = "_host";
/// The marks of what a key reads, `_read.<filter>` for each event, note and document
/// filter or a narrow `info.<stream>` or `canary.<bucket>` grant. Like [`IDENTITY_MARK`]
/// the marks grant nothing on the server. A key with none is of a layout that was
/// given no `unit.toml`: it reads all that the hub lets it.
pub(crate) const READ_MARK: &str = "_read";
/// Where an identity asks the hub what it knows of its own key: account and rights.
pub const USER_INFO: &str = "$SYS.REQ.USER.INFO";
/// The header of a reply that binds it to what its request fixed: the hex SHA-256 of
/// the request's fixed envelope and body ([`binding`]).
pub const REQUEST_HEADER: &str = "Hgl-Request";
/// Original REQ sequence on passes and replies, independent of the content binding. An
/// older program writes none.
const REQUEST_SEQ: &str = "Hgl-Request-Sequence";
/// Original REQ acceptance time carried on passes so an untagged legacy reply to the same
/// original record is preserved even if the pass is stored later. An older program writes none.
const REQUEST_ACCEPTED_AT: &str = "Hgl-Request-Accepted-At";

/// The request sequence that `headers` give, `None` without the header. One that cannot be
/// read is an error: only a missing one is an older program's.
fn request_seq(headers: Option<&async_nats::HeaderMap>) -> Result<Option<u64>, String> {
    let Some(seq) = headers.and_then(|h| h.get(REQUEST_SEQ)) else {
        return Ok(None);
    };
    let seq = seq.as_str();
    let read = seq.parse().map(Some);
    read.map_err(|e| format!("{REQUEST_SEQ} {seq:?}: {e}"))
}

/// The original request acceptance time that `headers` give, `None` without the header.
fn request_accepted_at(headers: Option<&async_nats::HeaderMap>) -> Result<Option<Time>, String> {
    let Some(at) = headers.and_then(|h| h.get(REQUEST_ACCEPTED_AT)) else {
        return Ok(None);
    };
    let at = at.as_str();
    chrono::DateTime::parse_from_rfc3339(at)
        .map(|t| Some(t.with_timezone(&chrono::Utc)))
        .map_err(|e| format!("{REQUEST_ACCEPTED_AT} {at:?}: {e}"))
}

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Longest single pull; a longer wait is a pull again, so a reconnect is noticed.
const MAX_PULL: Duration = Duration::from_secs(30);
/// Seconds of one pull of a durable, where the host file does not say.
const PULL_FOR: u64 = 2;
/// Largest batch one stream read asks for.
const READ_BATCH: usize = 256;
/// Budget for retained names in one document key listing.
pub const DEFAULT_KEY_LISTING_BYTES: usize = 256 << 20;
/// How long an ephemeral reader outlives its last use: no unit may delete a consumer.
const READER_IDLE: Duration = Duration::from_secs(5);
/// Pauses, in milliseconds, between attempts to open a reader at the consumer limit.
/// Together they outlast [`READER_IDLE`], so a finished reader's slot comes free.
const LIMIT_PAUSES_MS: [u64; 8] = [100, 200, 400, 800, 1600, 2000, 2000, 2000];
/// Longest wait for the hub to confirm a settlement (v2's `SIGNAL_WAIT`).
const SIGNAL_WAIT: Duration = Duration::from_secs(10);
/// Times a reader makes its consumer again, each time a pull then fails, before it
/// ends with the failure: a consumer that the hub lost is made again, one that it will
/// not keep is not hidden.
const REOPENS: u32 = 3;
/// How long a watch may be behind the hub. A sweep leaves each marker for twice that, so a
/// watch is given each deletion or ends.
const UNREAD: Duration = Duration::from_secs(6 * 3600);

/// The bucket of a unit's documents.
pub fn bucket(unit: &str) -> String {
    format!("doc_{unit}")
}

/// The shared durable consumer of a unit's unaddressed requests.
pub fn request_consumer(unit: &str) -> String {
    format!("req_{unit}")
}

/// The other durable and its disjoint filter. One identity takes every host.
pub(crate) fn host_consumer(unit: &str, host: Option<&str>) -> (String, String) {
    let name = format!("req_{unit}~{}", host.unwrap_or_default());
    let filter = match host {
        Some(h) => format!("{HOST_PREFIX}.{unit}.{h}.>"),
        None => format!("{HOST_PREFIX}.{unit}.>"),
    };
    (name, filter)
}

/// One of the durables of a unit's requests. They differ in name and filter alone.
fn request_config(unit: &str, name: String, filter: String) -> Result<pull::Config> {
    if !is_token(unit) {
        return Err(HubError::Invalid(format!("{unit:?} is not a unit")));
    }
    check_name("req", &format!("req.{unit}.x"))?;
    Ok(pull::Config {
        durable_name: Some(name),
        description: Some(format!("the requests of {unit}")),
        filter_subject: filter,
        ack_policy: AckPolicy::Explicit,
        ack_wait: ack_wait::here(),
        max_deliver: -1,
        // A way that answers not yet is put off: it must not hold up the requests after
        // it, one of which may be what it waits for (hgl-ai#4669).
        max_ack_pending: UNCAPPED,
        ..Default::default()
    })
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

/// The characters of a public key.
pub(crate) const NKEY: usize = 56;

/// Give a request its deadline and its reply subject, for the asker of `nkey`. The deadline
/// is a whole second, as the envelope carries it: where the wait ends, the unit reads the
/// request as late.
pub(crate) fn stamp_request(msg: &mut Message, nkey: &str, until: Time) -> (Time, String) {
    let until = whole_second_up(until);
    let (kind, id) = (&msg.env.kind, &msg.env.id);
    let reply = reply_subject(unit_of(kind).unwrap_or_default(), nkey, kind, id);
    (msg.env.until, msg.env.reply) = (Some(until), Some(reply.clone()));
    (until, reply)
}

pub(crate) fn check_size(subject: &str, bytes: usize, room: usize) -> Result<()> {
    if bytes <= room {
        return Ok(());
    }
    let why = format!("{subject}: {bytes} bytes encoded; the limit is {MAX_MESSAGE_BYTES}");
    Err(HubError::Invalid(why))
}

/// A connection to the hub on NATS, as one identity.
pub struct NatsHub {
    timing: settings::Timing,
    host: Option<String>,
    conn: Arc<Conn>,
    nkey: String,
    clock: Arc<dyn Clock>,
    /// API subjects refused on this connection, each reported once.
    fallback: Mutex<BTreeSet<String>>,
    /// How much a listing of names reads before it asks a reader.
    names_bytes: Mutex<crate::settings::Count>,
    stores: tokio::sync::Mutex<HashMap<String, kv::Store>>,
    key_listing_bytes: usize,
    #[cfg(feature = "integration")]
    subject_reads: AtomicU64,
    #[cfg(feature = "integration")]
    header_reads: [AtomicU64; 2],
    #[cfg(feature = "integration")]
    key_reads: [AtomicU64; 2],
    #[cfg(feature = "integration")]
    body_reads: AtomicU64,
    #[cfg(feature = "integration")]
    deletion_reads: AtomicU64,
    /// What [`NatsHub::find`] has read of [`EVENTS`] and of [`NOTES`].
    ids: [tokio::sync::Mutex<Ids>; 2],
}

/// The message ids of a stream, read once: a stream of many messages is not read from
/// its start for each fetch (hgl-ai#4308).
#[derive(Default, serde::Serialize, serde::Deserialize)]
struct Ids {
    #[serde(skip)]
    line: u64,
    /// When the stream was made: one made again has other messages at its places.
    made: Option<i128>,
    /// Every message through this sequence has been read.
    through: u64,
    /// The last header seen and its storage timestamp. A restore can reuse
    /// sequence numbers on the same server, even with the same creation time.
    anchor: Option<(u64, i128)>,
    /// Keep the old boundary until the suffix has been validated, even
    /// if the pull or the following INFO is interrupted.
    previous: Option<(u64, i128)>,
    /// Intervals skipped by the header reader or removed after a body lookup.
    /// An older snapshot can put these back without changing the anchor.
    gaps: Vec<(u64, u64)>,
    /// The stream's first sequence, below which no place is kept.
    from: u64,
    /// Stream order, sharing the id with the lookup table.
    order: std::collections::VecDeque<(u64, Arc<str>)>,
    /// The first and the last place of each id.
    places: HashMap<Arc<str>, (u64, u64)>,
    /// Only repeated ids need links from one copy to the next.
    next: HashMap<u64, u64>,
    #[cfg(test)]
    #[serde(skip)]
    expiry_visits: usize,
}

/// Counted before the new connection carries anything.
fn connects(conn: &Conn) -> u64 {
    conn.client.statistics().connects.load(Ordering::SeqCst)
}

impl Ids {
    fn first(&self, id: &str) -> Option<u64> {
        self.places.get(id).map(|p| p.0)
    }

    fn skip_to(&mut self, last: u64) {
        if last > self.through {
            let first = self.from.max(self.through + 1);
            if first <= last {
                self.gaps.push((first, last));
            }
            self.through = last;
        }
    }

    /// A reader opened after INFO can deliver a newer record first.
    /// Record the gap through the captured tail and leave that record for
    /// the next bounded read.
    fn header(&mut self, last: u64, seq: u64, time: i128, id: Option<&str>) -> bool {
        if seq > last {
            self.skip_to(last);
        } else {
            self.anchor = Some((seq, time));
            self.add(id, seq);
        }
        self.through == last
    }

    fn add(&mut self, id: Option<&str>, seq: u64) {
        self.skip_to(seq - 1);
        if let Some(id) = id {
            let key: Arc<str> = id.into();
            self.order.push_back((seq, key.clone()));
            self.places
                .entry(key)
                .and_modify(|(_, last)| {
                    self.next.insert(*last, seq);
                    *last = seq;
                })
                .or_insert((seq, seq));
        }
        self.through = seq;
    }

    /// The first copy was deleted, possibly from the middle of the stream.
    fn lost_first(&mut self, id: &str, seq: u64) {
        if let Some((_, last)) = self.gaps.last_mut()
            && last.checked_add(1) == Some(seq)
        {
            *last = seq;
        } else {
            self.gaps.push((seq, seq));
        }
        self.unlink(id, seq);
    }

    fn unlink(&mut self, id: &str, seq: u64) {
        if let Some(next) = self.next.remove(&seq) {
            self.places.get_mut(id).unwrap().0 = next;
        } else {
            self.places.remove(id);
        }
    }

    /// Advance to the first surviving copy without rereading unrelated headers.
    fn drop_below(&mut self, from: u64) {
        while let Some((seq, _)) = self.order.front() {
            #[cfg(test)]
            {
                self.expiry_visits += 1;
            }
            if *seq >= from {
                break;
            }
            let (seq, id) = self.order.pop_front().unwrap();
            // A body read may already have discovered a hole here.
            if self.first(&id) == Some(seq) {
                self.unlink(&id, seq);
            }
        }
        if from > self.from {
            self.gaps.retain(|&(_, last)| last >= from);
            self.from = from;
        }
    }
}

/// One bounded lookup, including any suffix read after a cached body expired.
struct Lookup<'a> {
    id: &'a str,
    last: u64,
    initial_gaps: usize,
    lost_body: bool,
}

impl<'a> Lookup<'a> {
    fn new(id: &'a str, last: u64, ids: &Ids) -> Self {
        Self {
            id,
            last,
            initial_gaps: ids.gaps.len(),
            lost_body: false,
        }
    }

    /// Each deletion advances along the indexed chain, independently of
    /// the retry budget for a stream replacement.
    async fn retained<T, F>(
        &mut self,
        ids: &mut Ids,
        mut read: impl FnMut(u64) -> F,
    ) -> Result<Option<T>>
    where
        F: Future<Output = Result<Option<T>>> + Send,
    {
        while let Some(seq) = ids.first(self.id) {
            if let Some(value) = read(seq).await? {
                return Ok(Some(value));
            }
            ids.lost_first(self.id, seq);
            self.lost_body = true;
        }
        Ok(None)
    }

    /// A new header gap could hide the requested ID. A duplicate may have
    /// arrived before that header or a known body expired. Historical gaps
    /// alone must not make an ordinary miss chase a busy stream.
    fn retry_miss(&self, ids: &Ids, tail: u64) -> bool {
        tail > self.last && (self.lost_body || ids.gaps.len() > self.initial_gaps)
    }
}

impl std::fmt::Debug for NatsHub {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut s = f.debug_struct("NatsHub");
        s.field("identity", &self.conn.identity)
            .field("url", &self.conn.url);
        s.finish_non_exhaustive()
    }
}

/// What the hub's calls, its readers and its settlements share: the connection, as one
/// identity, and its watch for permissions violations.
struct Conn {
    recovery: Recovery,
    doc_wait: Option<Duration>,
    client: async_nats::Client,
    js: jetstream::Context,
    create_for: Mutex<Every>,
    identity: String,
    url: String,
    denials: Arc<Denials>,
    /// What the key reads by its marks, as the hub said on connecting; `None`: no limit.
    reads: Option<Vec<String>>,
    /// The key may write notes.
    writes_notes: bool,
}

/// The hub's permissions violations on one connection, newest last (a few kept).
#[derive(Default)]
struct Denials {
    seen: Mutex<Vec<String>>,
    /// Woken on each violation, so a refused publish fails at once.
    tick: tokio::sync::Notify,
}

impl Denials {
    fn record(&self, m: &str) {
        if let Ok(mut d) = self.seen.lock() {
            d.push(m.to_owned());
            let n = d.len();
            d.drain(..n.saturating_sub(16));
        }
        self.tick.notify_waiters();
    }

    /// Take a recorded violation for `subject`, if the hub reported one.
    fn take(&self, subject: &str) -> bool {
        let Ok(mut d) = self.seen.lock() else {
            return false;
        };
        let quoted = format!("\"{subject}\"");
        let at = d.iter().position(|m| m.contains(&quoted));
        at.map(|i| d.remove(i)).is_some()
    }

    /// Ends once the hub has reported a violation for `subject`. It waits for the next
    /// one before it looks, so one reported between the look and the wait wakes it.
    async fn refused(&self, subject: &str) {
        loop {
            let woken = self.tick.notified();
            tokio::pin!(woken);
            woken.as_mut().enable();
            if self.take(subject) {
                return;
            }
            woken.await;
        }
    }
}

#[derive(serde::Deserialize)]
struct ConsumerPage<T> {
    total: usize,
    consumers: Option<Vec<T>>,
}

impl Conn {
    fn denial(&self, subject: &str) -> HubError {
        HubError::Denied {
            subject: subject.to_owned(),
            who: self.identity.clone(),
        }
    }

    /// Refuse a read of the name or filter `wanted` that the key's marks do not cover.
    fn check_read(&self, wanted: &str) -> Result<()> {
        match &self.reads {
            Some(reads) if !reads.iter().any(|f| covers(f, wanted)) => Err(self.denial(wanted)),
            _ => Ok(()),
        }
    }

    fn reads_notes(&self) -> bool {
        let reads = self.reads.as_ref();
        reads.is_none_or(|r| r.iter().any(|f| f.starts_with("note.")))
    }

    fn connected(&self) -> bool {
        self.client.connection_state() == async_nats::connection::State::Connected
    }

    /// A local revision conflict skips the publish that normally reports a denial.
    /// Ask for the current grants only on that path, including any layout reload.
    async fn check_publish(&self, subject: &str) -> Result<()> {
        let info = self
            .recovery
            .run(&self.url, USER_INFO, || user_info(&self.client, &self.url))
            .await?;
        match may_publish(&info, subject) {
            true => Ok(()),
            false => Err(self.denial(subject)),
        }
    }

    // Client::request inherits the document wait. Bound one non-document
    // reply at a time, so progress on one page never shortens the next.
    async fn reply<T>(&self, what: &str, call: impl Future<Output = T>) -> Result<T> {
        if self.doc_wait.is_some() {
            tokio::time::timeout(SIGNAL_WAIT, call)
                .await
                .map_err(|_| self.away(format!("{what}: no answer")))
        } else {
            Ok(call.await)
        }
    }

    async fn retry<T, F: Future<Output = Result<T>>>(
        &self,
        subject: &str,
        mut attempt: impl FnMut() -> F,
    ) -> Result<T> {
        self.retry_operation(subject, || {
            let call = Box::pin(attempt());
            async move { self.reply(subject, call).await? }
        })
        .await
    }

    // Compound operations bound each reply themselves.
    async fn retry_operation<T, F: Future<Output = Result<T>>>(
        &self,
        subject: &str,
        mut attempt: impl FnMut() -> F,
    ) -> Result<T> {
        self.recovery
            .run(&self.url, subject, || self.guarded(subject, attempt()))
            .await
    }

    async fn consumer_pages<T, F: Future<Output = Result<ConsumerPage<T>>>>(
        &self,
        subject: &str,
        mut page: impl FnMut(usize) -> F,
    ) -> Result<Vec<T>> {
        let mut all = Vec::new();
        loop {
            let offset = all.len();
            let next = self.retry(subject, || page(offset)).await?;
            all.extend(next.consumers.unwrap_or_default());
            if all.len() == offset || all.len() >= next.total {
                return Ok(all);
            }
        }
    }

    // connect_waiting leaves the document timeout and any repeat to its caller.
    async fn document<T, F: Future<Output = Result<T>>>(
        &self,
        subject: &str,
        mut call: impl FnMut() -> F,
    ) -> Result<T> {
        if let Some(wait) = self.doc_wait {
            self.guarded(subject, async {
                tokio::time::timeout(wait, Box::pin(call()))
                    .await
                    .map_err(|_| self.away(format!("{subject}: no answer in {wait:?}")))?
            })
            .await
        } else {
            self.retry(subject, call).await
        }
    }

    /// Run a publish to `subject`, failing at once with [`HubError::Denied`] when the hub
    /// reports a permissions violation for it, instead of waiting out the reply timeout.
    async fn guarded<T>(&self, subject: &str, fut: impl Future<Output = Result<T>>) -> Result<T> {
        tokio::select! {
            r = fut => r.map_err(|e| match self.denials.take(subject) {
                true => self.denial(subject),
                false => e,
            }),
            () = self.denials.refused(subject) => Err(self.denial(subject)),
        }
    }

    /// A NATS failure: [`HubError::Unreachable`] where the hub did not answer, else
    /// [`HubError::Invalid`].
    fn failed(&self, what: &str, e: impl Into<async_nats::Error>) -> HubError {
        let e: async_nats::Error = e.into();
        let reason = missing_hint(format!("{what}: {e}"));
        match is_unreachable(&*e) || !self.connected() {
            true => self.away(reason),
            false => HubError::Invalid(reason),
        }
    }

    fn away(&self, reason: String) -> HubError {
        HubError::Unreachable {
            url: self.url.clone(),
            reason,
        }
    }

    /// Give a delivery back by its acknowledgement subject; the hub has confirmed it.
    async fn nak(&self, reply: async_nats::Subject) -> Result<()> {
        let asked = self.client.request(reply, AckKind::Nak(None).into());
        match tokio::time::timeout(SIGNAL_WAIT, asked).await {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(e)) => Err(self.failed("giving back a delivery", e)),
            Err(_) => Err(self.away(format!("giving back: no answer in {SIGNAL_WAIT:?}"))),
        }
    }

    async fn stream(&self, name: &str) -> Result<jetstream::stream::Stream<()>> {
        let stream = self.js.get_stream_no_info(name).await;
        stream.map_err(|e| self.failed(&format!("opening stream {name}"), e))
    }

    async fn last_for_subject(&self, stream: &str, filter: &str) -> Result<Option<StreamMessage>> {
        let subject = format!("{API_PREFIX}.DIRECT.GET.{stream}.{filter}");
        let stream = self.stream(stream).await?;
        self.retry(&subject, || async {
            match stream.direct_get_last_for_subject(filter).await {
                Ok(m) => Ok(Some(m)),
                Err(e) if e.kind() == jetstream::stream::DirectGetErrorKind::NotFound => Ok(None),
                Err(e) => Err(self.failed(&format!("reading the last of {filter}"), e)),
            }
        })
        .await
    }

    /// What the hub says of stream `name` now: a request at each call.
    async fn stream_info(&self, name: &str) -> Result<jetstream::stream::Info> {
        let subject = format!("{API_PREFIX}.STREAM.INFO.{name}");
        self.retry(&subject, || async {
            let stream = self.js.get_stream(name).await;
            let stream = stream.map_err(|e| self.failed(&format!("reading stream {name}"), e))?;
            Ok(stream.cached_info().clone())
        })
        .await
    }

    async fn consumer_info(
        &self,
        stream: &str,
        name: &str,
    ) -> Result<Option<jetstream::consumer::Info>> {
        let subject = format!("{API_PREFIX}.CONSUMER.INFO.{stream}.{name}");
        let s = self.stream(stream).await?;
        self.retry(&subject, || async {
            match s.consumer_info(name).await {
                Ok(info) => Ok(Some(info)),
                Err(e) if e.kind() == jetstream::context::ConsumerInfoErrorKind::NotFound => {
                    Ok(None)
                }
                Err(e) => Err(self.failed("reading a consumer", e)),
            }
        })
        .await
    }

    async fn create_strict(
        &self,
        opening: &mut Opening,
        stream: &str,
        subject: &str,
        config: &pull::Config,
        what: &str,
    ) -> Result<Option<PullConsumer>> {
        match Box::pin(self.create(opening, stream, subject, config, "create"))
            .await
            .map_err(jetstream::stream::ConsumerCreateStrictError::from)
        {
            Ok(consumer) => Ok(Some(consumer)),
            Err(e) if e.kind() == ConsumerCreateStrictErrorKind::AlreadyExists => Ok(None),
            Err(e) => Err(self.failed(what, e)),
        }
    }

    /// Strict creation also binds an identical durable atomically. On conflict
    /// keep the winner's start, including when a later version omits start_back.
    /// Of an inbox only a cap or another inactivity limit needs an update. Never
    /// rewrite one that has neither, even on a reconnect.
    async fn open_strict(
        &self,
        opening: &mut Opening,
        stream: &str,
        name: &str,
        subject: &str,
        config: &pull::Config,
    ) -> Result<PullConsumer> {
        let what = format!("opening {stream}/{name}");
        let s = self.stream(stream).await?;
        let strict = self
            .recovery
            .serial(config)
            .unwrap_or_else(|| config.clone());
        for _ in 0..REOPENS {
            if let Some(c) = self
                .create_strict(opening, stream, subject, &strict, &what)
                .await?
            {
                return Ok(c);
            }
            // Another opener won, possibly with the subjects reversed.
            // If the consumer disappeared, restart with strict creation.
            let Some(info) = self.consumer_info(stream, name).await? else {
                continue;
            };
            let bound = if stream == EVENTS {
                self.bind_event(&s, info, config).await?
            } else {
                self.bind_inbox(&s, info, config).await?
            };
            if let Some(c) = bound {
                return Ok(c);
            }
        }
        Err(self.away(format!("{what}: consumer repeatedly disappeared")))
    }

    // The inspected start belongs only to this generation. Never pass it
    // to a create, even a strict one. None restarts with the caller's start.
    async fn bind_event(
        &self,
        stream: &jetstream::stream::Stream<()>,
        info: jetstream::consumer::Info,
        config: &pull::Config,
    ) -> Result<Option<PullConsumer>> {
        let what = format!("binding {EVENTS}/{}", info.name);
        let current = &info.config;
        if current.headers_only || current.ack_policy != config.ack_policy {
            return Err(HubError::Invalid(format!(
                "{what}: incompatible event consumer"
            )));
        }
        // Updating by name with a short wait could shorten a legacy
        // replacement's wait. Bind a matching short reader without writing.
        if current.ack_wait != config.ack_wait
            && current.ack_wait == self.recovery.serial_wait
            && current.durable_name == config.durable_name
            && current.filter_subjects == config.filter_subjects
            && current.filter_subject == config.filter_subject
            && current.max_ack_pending == config.max_ack_pending
            && current.max_deliver == config.max_deliver
            && current.backoff == config.backoff
        {
            let Some(live) = self.consumer_info(EVENTS, &info.name).await? else {
                return Ok(None);
            };
            if live.created != info.created || live.config != *current {
                return Ok(None);
            }
            let bound = pull::Config::try_from_consumer_config(live.config.clone())
                .map_err(|e| self.failed(&what, e))?;
            return Ok(Some(PullConsumer::new(bound, live, self.js.clone())));
        }
        let mut wanted = config.clone();
        wanted.deliver_policy = current.deliver_policy;
        match self.reply(&what, stream.update_consumer(wanted)).await? {
            Ok(c) => Ok(Some(c)),
            Err(e) if e.kind() == ConsumerUpdateErrorKind::DoesNotExist => Ok(None),
            Err(e) => Err(self.failed(&what, e)),
        }
    }

    /// A strict-create conflict can be an older, capped reader or a
    /// compatible inbox. None means it disappeared during the upgrade.
    async fn bind_inbox(
        &self,
        stream: &jetstream::stream::Stream<()>,
        info: jetstream::consumer::Info,
        config: &pull::Config,
    ) -> Result<Option<PullConsumer>> {
        let what = format!("binding {NOTES}/{}", info.name);
        let mut current = pull::Config::try_from_consumer_config(info.config.clone())
            .map_err(|e| self.failed(&what, e))?;
        let filters = if current.filter_subject.is_empty() {
            &current.filter_subjects[..]
        } else {
            std::slice::from_ref(&current.filter_subject)
        };
        check_inbox_filters(&info.name, filters, &config.filter_subjects)?;
        if current.ack_policy != config.ack_policy
            || current.headers_only
            || current.durable_name != config.durable_name
            || current.max_deliver != config.max_deliver
            || (current.ack_wait != config.ack_wait
                && !(current.max_ack_pending == 1 && current.ack_wait < config.ack_wait))
            || current.deliver_policy != config.deliver_policy
        {
            return Err(HubError::Invalid(format!(
                "{what}: incompatible note consumer"
            )));
        }
        // A shorter limit is one to end it by, a longer one of older settings.
        if current.max_ack_pending == UNCAPPED
            && current.inactive_threshold == config.inactive_threshold
        {
            return Ok(Some(PullConsumer::new(current, info, self.js.clone())));
        }
        current.max_ack_pending = UNCAPPED;
        current.ack_wait = config.ack_wait;
        current.inactive_threshold = config.inactive_threshold;
        self.update_inbox(stream, current, info.created, &what)
            .await
    }

    /// Give the note durable of `info` the limit `after`. False: it is gone.
    async fn retire(&self, info: jetstream::consumer::Info, after: Duration) -> Result<bool> {
        let what = format!("retiring {NOTES}/{}", info.name);
        let mut config = pull::Config::try_from_consumer_config(info.config)
            .map_err(|e| self.failed(&what, e))?;
        config.inactive_threshold = after;
        let stream = self.stream(NOTES).await?;
        let updated = self.update_inbox(&stream, config, info.created, &what);
        Ok(updated.await?.is_some())
    }

    /// Update the note durable made at `created` in place. `config` is its own
    /// but for what changes: its subjects and other settings are preserved.
    /// JetStream updates by name with no condition on the generation: another
    /// one has got `config`, which is an error. What it had is not known, and a
    /// second write could hit a third, so none is made. The lock of the seat
    /// keeps others from making one meanwhile. None means that it is gone.
    async fn update_inbox(
        &self,
        stream: &jetstream::stream::Stream<()>,
        config: pull::Config,
        created: time::OffsetDateTime,
        what: &str,
    ) -> Result<Option<PullConsumer>> {
        match self.reply(what, stream.update_consumer(config)).await? {
            Ok(c) if c.cached_info().created == created => Ok(Some(c)),
            Ok(c) => {
                // After a restart JetStream 2.15.3 can reply with the recovery
                // time and the old settings. INFO has the original creation
                // time and the applied settings. Bind with that snapshot too.
                let name = c.cached_info().name.clone();
                drop(c);
                let Some(info) = Box::pin(self.consumer_info(NOTES, &name)).await? else {
                    return Ok(None);
                };
                if info.created != created {
                    return Err(HubError::Invalid(format!("{what}: replaced during update")));
                }
                let current = pull::Config::try_from_consumer_config(info.config.clone())
                    .map_err(|e| self.failed(what, e))?;
                Ok(Some(PullConsumer::new(current, info, self.js.clone())))
            }
            Err(e) if e.kind() == ConsumerUpdateErrorKind::DoesNotExist => Ok(None),
            Err(e) => Err(self.failed(what, e)),
        }
    }

    /// Create or update the consumer `config` on `stream`, guarded on the subject that
    /// creates it, which names its filter: a durable where it has a durable name, else an
    /// ephemeral reader of a new name, waiting out the consumer limit.
    async fn open(&self, stream: &str, config: pull::Config) -> Result<PullConsumer> {
        Box::pin(self.open_with(&mut Opening::default(), stream, config)).await
    }

    async fn open_with(
        &self,
        opening: &mut Opening,
        stream: &str,
        config: pull::Config,
    ) -> Result<PullConsumer> {
        let strict = config.durable_name.is_some()
            && (stream == EVENTS || (stream == NOTES && config.max_ack_pending == UNCAPPED));
        let (config, name, subject) = named_consumer(stream, config);
        let mut backoff = self.recovery.begin();
        loop {
            let attempt = self.guarded(&subject, async {
                if strict {
                    return self
                        .open_strict(opening, stream, &name, &subject, &config)
                        .await;
                }
                let what = format!("opening {stream}/{name}");
                if let Some(short) = self.recovery.serial(&config)
                    && let Some(c) = self
                        .create_strict(opening, stream, &subject, &short, &what)
                        .await?
                {
                    return Ok(c);
                }
                Box::pin(self.create(opening, stream, &subject, &config, ""))
                    .await
                    .map_err(|e| self.failed(&what, e))
            });
            match backoff
                .attempt(&self.url, &subject, Box::pin(attempt))
                .await
            {
                Err(e @ HubError::Unreachable { .. }) if !opening.exhausted() => {
                    backoff.wait(&subject, e).await?
                }
                result => {
                    if result.is_ok() {
                        backoff.answered(&subject);
                    }
                    return result;
                }
            }
        }
    }

    // async-nats 0.42 uses Client::request for CREATE, so Context::set_timeout
    // cannot extend it. Send the same JetStream request with its own deadline.
    async fn create(
        &self,
        opening: &mut Opening,
        stream: &str,
        subject: &str,
        config: &pull::Config,
        action: &str,
    ) -> std::result::Result<PullConsumer, ConsumerError> {
        use jetstream::response::Response;
        let payload = serde_json::json!({
            "stream_name": stream, "config": config.clone().into_consumer_config(), "action": action
        })
        .to_string();
        let info = retry_create(
            opening,
            subject,
            self.recovery.limit,
            || create_attempt(&mut self.create_for.lock().unwrap(), self.recovery.limit),
            || async {
                let request = async_nats::Request::new()
                    .payload(payload.clone().into())
                    .timeout(None);
                let reply = self
                    .client
                    .send_request(subject.to_owned(), request)
                    .await
                    .map_err(jetstream::context::RequestError::from)?;
                match serde_json::from_slice(&reply.payload)
                    .map_err(|_| ConsumerErrorKind::Other)?
                {
                    Response::Ok::<jetstream::consumer::Info>(info) => Ok(info),
                    Response::Err { error } => Err(ConsumerErrorKind::JetStream(error).into()),
                }
            },
        )
        .await?;
        let config = pull::Config::try_from_consumer_config(info.config.clone())
            .map_err(|_| ConsumerErrorKind::InvalidConsumerType)?;
        Ok(PullConsumer::new(config, info, self.js.clone()))
    }
}

impl NatsHub {
    /// Connect to `url` as the identity whose credential is in `seed_file`.
    pub async fn connect(url: &str, seed_file: &Path, clock: Arc<dyn Clock>) -> Result<Self> {
        let credential = Credential::read(seed_file)?;
        Self::connect_with(url, &credential, clock).await
    }

    /// As [`Self::connect`], for a unit that goes on where the hub is slow to answer: each
    /// write and read of one document has `wait`, in place of the client's 5 and 10 s.
    /// A write without an answer is not sent again, and may be there.
    pub async fn connect_waiting(
        url: &str,
        seed_file: &Path,
        clock: Arc<dyn Clock>,
        wait: Duration,
    ) -> Result<Self> {
        Self::open(url, &Credential::read(seed_file)?, clock, Some(wait)).await
    }

    /// Connect to `url` with `credential`.
    pub async fn connect_with(url: &str, cred: &Credential, clock: Arc<dyn Clock>) -> Result<Self> {
        Self::open(url, cred, clock, None).await
    }

    async fn open(
        url: &str,
        cred: &Credential,
        clock: Arc<dyn Clock>,
        wait: Option<Duration>,
    ) -> Result<Self> {
        let denials = Arc::new(Denials::default());
        let seen = denials.clone();
        let client = waiting(async_nats::ConnectOptions::new(), wait)
            .name(format!("hgl-ai {}", cred.identity))
            .connection_timeout(CONNECT_TIMEOUT)
            // An identity may subscribe to its own inbox only (hgl-ai#111).
            .custom_inbox_prefix(cred.inbox_prefix())
            .event_callback(move |ev| {
                let seen = seen.clone();
                async move {
                    if let async_nats::Event::ServerError(async_nats::ServerError::Other(m)) = &ev
                        && m.to_ascii_lowercase().contains("permissions violation")
                    {
                        tracing::warn!("hub: {m}");
                        seen.record(m);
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
        // The sender is the identity the hub knows the key as, not the file's word for it.
        let recovery = Recovery::read(settings::process_path().ok());
        let info = recovery
            .run(url, USER_INFO, || user_info(&client, url))
            .await?;
        let (known, host) = identity_of(&info)?;
        if known != cred.identity {
            let why = format!(
                "the hub knows this key as {known}, not as {}: the credential's `user` is wrong",
                cred.identity
            );
            return Err(HubError::Invalid(why));
        }
        let conn = Conn {
            recovery,
            doc_wait: wait,
            js: context(&client, None),
            create_for: Mutex::new(create_setting(settings::process_path().ok())),
            client,
            identity: known,
            url: url.to_owned(),
            denials,
            reads: read_marks(&info),
            writes_notes: may_publish(&info, "note.x"),
        };
        Ok(Self {
            timing: settings::Timing::default(),
            host,
            conn: Arc::new(conn),
            nkey: cred.public_key(),
            clock,
            fallback: Mutex::default(),
            names_bytes: Mutex::new(direct::names_setting(settings::process_path().ok())),
            stores: tokio::sync::Mutex::default(),
            key_listing_bytes: DEFAULT_KEY_LISTING_BYTES,
            #[cfg(feature = "integration")]
            subject_reads: Default::default(),
            #[cfg(feature = "integration")]
            header_reads: Default::default(),
            #[cfg(feature = "integration")]
            key_reads: Default::default(),
            #[cfg(feature = "integration")]
            body_reads: Default::default(),
            #[cfg(feature = "integration")]
            deletion_reads: Default::default(),
            ids: Default::default(),
        })
    }

    /// Limit the retained names of each key listing, including the listing on
    /// a consumer fallback of `doc_list`. Exceeding the budget fails the read. Split
    /// direct reads also count the deleted names that the hub lists.
    pub fn with_key_listing_limit(mut self, bytes: usize) -> Self {
        self.key_listing_bytes = bytes;
        self
    }

    /// Key listing deliveries of a reader and how many carried a body.
    #[cfg(feature = "integration")]
    pub fn key_reads(&self) -> (u64, u64) {
        (
            self.key_reads[0].load(Ordering::Relaxed),
            self.key_reads[1].load(Ordering::Relaxed),
        )
    }

    /// Raw subject requests, EVT headers and NOTE headers read on this connection.
    #[cfg(feature = "integration")]
    pub fn read_counts(&self) -> (u64, u64, u64) {
        (
            self.subject_reads.load(Ordering::Relaxed),
            self.header_reads[0].load(Ordering::Relaxed),
            self.header_reads[1].load(Ordering::Relaxed),
        )
    }

    /// Raw by-sequence requests and bulk deletion lists on this connection.
    #[cfg(feature = "integration")]
    pub fn index_reads(&self) -> (u64, u64) {
        (
            self.body_reads.load(Ordering::Relaxed),
            self.deletion_reads.load(Ordering::Relaxed),
        )
    }

    /// A private, signed snapshot for the same credential and running server.
    /// The caller controls checkpoint frequency and storage. No payloads are saved.
    /// Only streams with full subject access are included.
    pub async fn checkpoint_ids(&self, credential: &Credential) -> Result<Vec<u8>> {
        if credential.public_key() != self.nkey {
            return Err(HubError::Invalid("wrong checkpoint credential".into()));
        }
        let events = self.ids[0].lock().await;
        let notes = self.ids[1].lock().await;
        let line = connects(&self.conn);
        let server = self.conn.client.server_info().server_id;
        // Header reads cover the whole stream. A partial export would make
        // a denied ID look absent on resume, so omit that stream entirely.
        let current = |ids: &Ids, filter: &str| {
            ids.line == line && ids.made.is_some() && self.conn.check_read(filter).is_ok()
        };
        let data = (
            "kit.ids.v1",
            &server,
            current(&events, "evt.>").then_some(&*events),
            current(&notes, "note.>").then_some(&*notes),
        );
        let data = serde_json::to_vec(&data).map_err(|e| HubError::Invalid(e.to_string()))?;
        let signature = credential
            .keypair()
            .sign(&data)
            .map_err(|e| HubError::Invalid(e.to_string()))?;
        if server.is_empty() || line != connects(&self.conn) {
            return Err(self
                .conn
                .away("connection changed during checkpoint".into()));
        }
        let mut bytes = signature;
        bytes.extend(data);
        Ok(bytes)
    }

    /// Install a checkpoint before the first fetch. Ignore stale or damaged
    /// bytes. Each stream is checked against live INFO before any lookup.
    pub fn with_id_checkpoint(mut self, bytes: &[u8]) -> Self {
        // Ed25519 signatures are 64 bytes.
        let Some((signature, data)) = bytes.split_at_checked(64) else {
            return self;
        };
        let Ok(key) = nkeys::KeyPair::from_public_key(&self.nkey) else {
            return self;
        };
        if key.verify(data, signature).is_err() {
            return self;
        }
        type Snapshot = (String, String, Option<Ids>, Option<Ids>);
        let Ok((version, server, events, notes)) = serde_json::from_slice::<Snapshot>(data) else {
            return self;
        };
        let line = connects(&self.conn);
        if version == "kit.ids.v1"
            && !server.is_empty()
            && server == self.conn.client.server_info().server_id
        {
            for (slot, (saved, filter)) in self
                .ids
                .iter_mut()
                .zip([(events, "evt.>"), (notes, "note.>")])
            {
                if let Some(mut ids) = saved
                    && self.conn.check_read(filter).is_ok()
                {
                    ids.line = line;
                    *slot.get_mut() = ids;
                }
            }
        }
        self
    }

    /// A reader of the consumer `config` on `stream`, made again where the hub loses it.
    async fn reader(&self, stream: &str, config: pull::Config) -> Result<Reader> {
        let began = Moment::now();
        let consumer = self.conn.open(stream, config.clone()).await?;
        let durable = config.durable_name.is_some();
        Ok(Reader {
            pull_for: durable.then(|| {
                PullFor::new(
                    settings::process_path().ok(),
                    settings::SERVICE_TIMING
                        .try_with(Clone::clone)
                        .unwrap_or_else(|_| self.timing.clone()),
                )
            }),
            conn: self.conn.clone(),
            stream: stream.to_owned(),
            config,
            consumer,
            last: None,
            given: Arc::default(),
            watched: None,
            caught_up: Arc::new(Mutex::new(began)),
        })
    }

    /// Both paths update the same durable in place, preserving pending deliveries.
    fn durable(&self, durable: &str, filter_subjects: Vec<String>) -> pull::Config {
        let identity = &self.conn.identity;
        pull::Config {
            durable_name: Some(consumer_name(identity, durable)),
            description: Some(format!("{durable} of {identity}")),
            // Serial by default so the ack floor confirms each settlement, a term too.
            max_ack_pending: 1,
            ack_policy: AckPolicy::Explicit,
            ack_wait: ACK_WAIT,
            max_deliver: -1,
            filter_subjects,
            ..Default::default()
        }
    }

    /// The deliveries of `reader`, settled on this connection.
    fn deliveries(&self, reader: Reader) -> Deliveries {
        let conn = self.conn.clone();
        if reader.config.max_ack_pending != 1 {
            return recovery::driven(
                pulled(reader)
                    .map(move |m| m.and_then(|m| delivery(m, conn.clone(), None)))
                    .boxed(),
            );
        }
        let owner = conn.clone();
        recovery::serial_deliveries(
            pulled(reader),
            conn.recovery,
            move |msg| {
                let reply = msg.reply.as_ref().map(|r| r.to_string());
                let conn = owner.clone();
                move || {
                    let reply = reply.clone();
                    let conn = conn.clone();
                    async move {
                        let reply =
                            reply.ok_or_else(|| HubError::Invalid("missing ack subject".into()))?;
                        conn.client
                            .publish(reply, AckKind::Progress.into())
                            .await
                            .map_err(|e| conn.failed("extending serial delivery", e))
                    }
                }
            },
            move |msg, renewal| delivery(msg, conn.clone(), Some(renewal)),
        )
    }

    /// The inbox `durable` on the note subjects `filters`, with the inactivity
    /// limit `idle`; zero is none.
    async fn inbox(
        &self,
        durable: &str,
        filters: Vec<String>,
        idle: Duration,
    ) -> Result<NoteInbox> {
        check_durable(durable)?;
        let mut config = self.durable(durable, filters);
        // Any finite cap could hide the answer behind that many held notes.
        // Reader still pulls just one message on demand, including on reopen.
        config.max_ack_pending = UNCAPPED;
        config.inactive_threshold = idle;
        let reader = self.reader(NOTES, config).await?;
        let info = reader.consumer.cached_info();
        Ok(NoteInbox {
            opened_pending: info.num_ack_pending,
            opened_through: info.delivered.stream_sequence,
            deliveries: self.inbox_deliveries(reader),
        })
    }

    /// Pending notes can predate the current filters, and a pull by name can
    /// reach a replacement durable without a reopen. Stop on a foreign subject
    /// before constructing an acker whose drop would immediately NAK the note.
    fn inbox_deliveries(&self, reader: Reader) -> Deliveries {
        let filters = reader.config.filter_subjects.clone();
        let conn = self.conn.clone();
        checked_inbox(pulled(reader), move |msg| {
            if !filters.iter().any(|f| matches(f, msg.subject.as_str())) {
                return Err(HubError::Invalid(
                    "note delivered outside the seat's inbox subjects".into(),
                ));
            }
            delivery(msg, conn.clone(), None)
        })
    }

    async fn note(&self, target: NoteTarget<'_>, note: Draft) -> Result<SendReceipt> {
        let mut msg = self.message(note);
        let subject = msg.address_note(target)?;
        self.put_once(&subject, &msg.env.id, &msg).await
    }

    /// Store an event that [`Hub::publish`] takes, or the marker of a fence.
    async fn put_event(&self, mut event: Draft) -> Result<SendReceipt> {
        let subject = event.kind.clone();
        let expected = event.expected_events_tail.take();
        let msg = self.message(event);
        if expected.is_none() {
            return self.put_once(&subject, &msg.env.id, &msg).await;
        }
        let sent = self
            .put_where(&subject, &msg.env.id, &msg, None, None, expected)
            .await?;
        Ok(sent.expect("an event publish returns a receipt or a conflict"))
    }

    /// Stamp `draft` as this identity.
    fn message(&self, draft: Draft) -> Message {
        let (env, body) = draft.stamp(&self.conn.identity, self.clock.as_ref());
        let place = Place::new("", 0);
        Message { env, body, place }
    }

    /// Publish `msg` on `subject` once for `msg_id` and return where the hub put it.
    async fn put_once(&self, subject: &str, msg_id: &str, msg: &Message) -> Result<SendReceipt> {
        self.put_with(subject, msg_id, msg, None).await
    }

    /// [`Self::put_once`], with `headers` beside the kit's own. An envelope that
    /// `envelope.v1` refuses is not sent: a reader could not read it.
    async fn put_with(
        &self,
        subject: &str,
        msg_id: &str,
        msg: &Message,
        headers: Option<async_nats::HeaderMap>,
    ) -> Result<SendReceipt> {
        let sent = self
            .put_where(subject, msg_id, msg, headers, None, None)
            .await?;
        Ok(sent.expect("a put on no condition is stored"))
    }

    /// As [`Self::put_with`], optionally checking the last subject sequence
    /// atomically with storage. A mismatch returns `None`.
    async fn put_where(
        &self,
        subject: &str,
        msg_id: &str,
        msg: &Message,
        headers: Option<async_nats::HeaderMap>,
        expected_subject: Option<u64>,
        expected_events_tail: Option<ExpectedTail>,
    ) -> Result<Option<SendReceipt>> {
        msg.env
            .check()
            .map_err(|why| HubError::Invalid(format!("{subject}: {why}")))?;
        let bytes = msg.encode();
        // A pass can add one bounded host field to a full-sized ask. The stream
        // already has room for this and the headers.
        let room = MAX_MESSAGE_BYTES + if msg.env.passed { 64 } else { 0 };
        check_size(subject, bytes.len(), room)?;
        let publish = match headers {
            Some(h) => Publish::build().headers(h),
            None => Publish::build(),
        };
        let publish = publish.message_id(msg_id).payload(bytes.into());
        let publish = match &expected_events_tail {
            Some(ExpectedTail { seq, id }) => {
                let publish = publish.expected_last_sequence(*seq);
                match id {
                    Some(id) => publish.expected_last_message_id(id),
                    None => publish,
                }
            }
            None => publish,
        };
        let publish = match expected_subject {
            Some(seq) => publish.expected_last_subject_sequence(seq),
            None => publish,
        };
        let what = format!("publishing {subject}");
        let conn = &self.conn;
        let send = || async {
            let ack = conn
                .js
                .send_publish(subject.to_owned(), publish.clone())
                .await;
            let ack = ack.map_err(|e| conn.failed(&what, e))?.await;
            if let (Some(expected), Err(e)) = (&expected_events_tail, &ack) {
                match e.kind() {
                    PublishErrorKind::WrongLastSequence => {
                        return self
                            .duplicate_event_ack(subject, msg_id, expected.seq)
                            .await;
                    }
                    // The hub looks up the id before it compares the last one.
                    PublishErrorKind::WrongLastMessageId => {
                        return Err(HubError::Conflict {
                            key: subject.to_owned(),
                            expected: expected.seq,
                        });
                    }
                    _ => {}
                }
            }
            ack.map_err(|e| match e.kind() {
                PublishErrorKind::WrongLastSequence if expected_subject.is_some() => {
                    HubError::Conflict {
                        key: subject.to_owned(),
                        expected: expected_subject.unwrap_or_default(),
                    }
                }
                _ => conn.failed(&what, e),
            })
        };
        // An immediate-deadline ask still stores once (hub_suite).
        // No retry of that one send can start after the deadline.
        let ack = if msg.env.until.is_some_and(|t| t <= self.clock.now()) && !msg.env.passed {
            conn.recovery
                .begin()
                .attempt(&conn.url, &what, conn.guarded(subject, send()))
                .await
        } else {
            conn.retry_operation(subject, send).await
        };
        let ack = match ack {
            Err(HubError::Conflict { .. }) if expected_subject.is_some() => return Ok(None),
            ack => ack?,
        };
        Ok(Some(SendReceipt {
            id: msg.env.id.clone(),
            place: Place::new(&ack.stream, ack.sequence),
            duplicate: ack.duplicate,
        }))
    }

    /// Some JetStream versions check the expected sequence before looking up the id.
    /// An invalid rollup is rejected after that lookup, so this publish can recover
    /// a live duplicate receipt without storing anything if the id has expired.
    async fn probe_duplicate_ack(
        &self,
        js: &jetstream::Context,
        subject: &str,
        id: &str,
    ) -> Result<Option<jetstream::publish::PublishAck>> {
        use std::error::Error as _;

        let probe = Publish::build()
            .message_id(id)
            .header("Nats-Rollup", "invalid");
        let conn = &self.conn;
        let what = format!("checking the duplicate receipt for {subject}");
        let ack = js
            .send_publish(subject.to_owned(), probe)
            .await
            .map_err(|e| conn.failed(&what, e))?
            .await;
        match ack {
            Ok(ack) if ack.duplicate => Ok(Some(ack)),
            Err(e)
                if e.source()
                    .and_then(|source| source.downcast_ref::<jetstream::Error>())
                    .is_some_and(|error| error.error_code() == ErrorCode::STREAM_ROLLUP_FAILED) =>
            {
                Ok(None)
            }
            Err(e) => Err(conn.failed(&what, e)),
            Ok(_) => Err(HubError::Invalid(format!(
                "{what}: the hub stored the probe"
            ))),
        }
    }

    async fn duplicate_event_ack(
        &self,
        subject: &str,
        id: &str,
        expected: u64,
    ) -> Result<jetstream::publish::PublishAck> {
        match self.probe_duplicate_ack(&self.conn.js, subject, id).await? {
            Some(ack) => Ok(ack),
            None => Err(HubError::Conflict {
                key: subject.to_owned(),
                expected,
            }),
        }
    }

    async fn answer_to(&self, request: &Message, body: Value, write: ReplyWrite) -> Result<()> {
        let write = write.for_body(&body);
        let mut target = request.reply_target()?;
        target.about.clone_from(&request.env.about);
        self.answer_target(&target, body, write).await
    }

    async fn answer_target(
        &self,
        target: &ReplyTarget,
        body: Value,
        write: ReplyWrite,
    ) -> Result<()> {
        target.check()?;
        let (id, kind, subject) = (&target.id, &target.kind, &target.subject);
        // `reply.v1`: it names the request it answers.
        if body.get("id").and_then(Value::as_str) != Some(id.as_str()) {
            let why = format!("a reply to {id} names another request");
            return Err(HubError::Invalid(why));
        }
        // On the reply subject of this request, of the unit that it is to: its asker's
        // key, and the digest of its kind and id.
        let unit = unit_of(kind).unwrap_or_default();
        let rest = subject.strip_prefix(&format!("{REPLY_PREFIX}.{unit}."));
        let tokens: Vec<&str> = rest.unwrap_or_default().split('.').collect();
        let ours = match tokens[..] {
            [nkey, _] if is_token(nkey) => *subject == reply_subject(unit, nkey, kind, id),
            _ => false,
        };
        if !ours {
            let why = format!("{subject} is not the reply subject of {kind} {id}");
            return Err(HubError::Invalid(why));
        }
        let mut draft = Draft::new(reply_kind(kind), body);
        draft.about = target.about.clone();
        let reply = self.message(draft);
        let mut headers = async_nats::HeaderMap::new();
        headers.insert(REQUEST_HEADER, target.binding.as_str());
        if let Some(seq) = target.origin {
            headers.insert(REQUEST_SEQ, seq.to_string().as_str());
        }
        loop {
            let expected = match write {
                ReplyWrite::Replace => None,
                ReplyWrite::IfEmpty => Some(0),
                ReplyWrite::Once => match self.conn.last_for_subject(REPLIES, subject).await? {
                    None => Some(0),
                    Some(last) => {
                        let at = stored_place(REPLIES, last.sequence, last.time)?.accepted_at;
                        let bound = last.headers.get(REQUEST_HEADER).map(|v| v.as_str());
                        match request_seq(Some(&last.headers)) {
                            Ok(seq) if target.answered_by(seq, at, bound) => return Ok(()),
                            // No asker takes one whose sequence cannot be read.
                            _ => Some(last.sequence),
                        }
                    }
                },
            };
            let stored = self
                .put_where(
                    subject,
                    &reply.env.id,
                    &reply,
                    Some(headers.clone()),
                    expected,
                    None,
                )
                .await?;
            if stored.is_some() || !matches!(write, ReplyWrite::Once) {
                return Ok(());
            }
            // Another writer won. Compare its request before trying again.
        }
    }

    /// The store of `bucket`, opened once.
    async fn store(&self, bucket: &str) -> Result<kv::Store> {
        let mut stores = self.stores.lock().await;
        if let Some(store) = stores.get(bucket) {
            return Ok(store.clone());
        }
        let subject = format!("{API_PREFIX}.STREAM.INFO.KV_{bucket}");
        let conn = &self.conn;
        let store = conn.document(&subject, || async {
            // Only the KV store inherits the custom publish acknowledgement wait.
            let store = context(&conn.client, conn.doc_wait)
                .get_key_value(bucket)
                .await;
            store.map_err(|e| conn.failed(&format!("opening bucket {bucket}"), e))
        });
        let store = store.await?;
        stores.insert(bucket.to_owned(), store.clone());
        Ok(store)
    }

    /// The last entry of `key` in `bucket`, for the document `name`. Guarded: the layout
    /// may give an identity some keys of a bucket and not others.
    async fn entry(&self, bucket: &str, key: &str, name: &str) -> Result<Option<kv::Entry>> {
        let store = self.store(bucket).await?;
        let subject = format!("{API_PREFIX}.DIRECT.GET.KV_{bucket}.$KV.{bucket}.{key}");
        let conn = &self.conn;
        let entry = conn.document(&subject, || async {
            let entry = store.entry(key).await;
            entry.map_err(|e| conn.failed(&format!("reading {name}"), e))
        });
        entry.await
    }

    // A restricted identity needs a filtered consumer even for one revision.
    // With a caller-selected wait, issue one CREATE and at most one NEXT.
    async fn filtered_once(
        &self,
        store: &kv::Store,
        config: pull::Config,
        what: &str,
    ) -> Result<Option<jetstream::Message>> {
        let conn = &self.conn;
        let stream = &store.stream_name;
        let (config, name, subject) = named_consumer(stream, config);
        let reader = conn
            .document(&subject, || async {
                store
                    .stream
                    .create_consumer(config.clone())
                    .await
                    .map_err(|e| conn.failed(what, e))
            })
            .await?;
        if reader.cached_info().num_pending == 0 {
            return Ok(None);
        }
        let subject = format!("{API_PREFIX}.CONSUMER.MSG.NEXT.{stream}.{name}");
        conn.document(&subject, || async {
            let mut batch = reader
                .fetch()
                .max_messages(1)
                .messages()
                .await
                .map_err(|e| conn.failed(what, e))?;
            let message = batch
                .next()
                .await
                .ok_or_else(|| conn.away(format!("{what}: missing revision reply")))?
                .map_err(|e| conn.failed(what, e))?;
            let info = message
                .info()
                .map_err(|e| HubError::Invalid(e.to_string()))?;
            if info.consumer_sequence != 1 {
                return Err(conn.away(format!("{what}: first delivery missing")));
            }
            Ok(Some(message))
        })
        .await
    }

    /// Read the reader `reader` of `stream` until the last message says that none is left,
    /// or `visit` says it has what it wants. False where the read is not known to be whole
    /// ([`Batches`]): the caller asks a new reader, or fails. The wait for each message is
    /// bounded, so a hub that stops answering does not hold it (`kv_read::read`). A batch has
    /// the whole budget of `backoff` instead: the hub reads the values of large documents to
    /// give their headers.
    async fn read_to_end(
        &self,
        reader: &PullConsumer,
        stream: &str,
        what: &str,
        backoff: &mut Backoff,
        mut visit: impl FnMut(&jetstream::Message) -> Result<bool>,
    ) -> Result<bool> {
        let info = reader.cached_info();
        let mut batches = Batches::new(info.num_pending);
        let mut through = match info.config.deliver_policy {
            DeliverPolicy::ByStartSequence { start_sequence } => start_sequence.saturating_sub(1),
            _ => 0,
        };
        let subject = format!("{API_PREFIX}.CONSUMER.MSG.NEXT.{stream}.{}", info.name);
        let conn = &self.conn;
        let late = |_| conn.away(format!("{what}: no answer in {CONNECT_TIMEOUT:?}"));
        let read = async {
            while let Some(count) = batches.next() {
                let after = through;
                let batch = async {
                    // Keep the status and description of a rejected pull. The
                    // fetch iterator turns them into a single error string.
                    let inbox = async_nats::Subject::from(conn.client.new_inbox());
                    let replies = conn
                        .client
                        .subscribe(inbox.clone())
                        .await
                        .map_err(|e| conn.failed(what, e))?;
                    let request = pull::BatchConfig {
                        batch: count,
                        no_wait: true,
                        ..Default::default()
                    };
                    reader
                        .request_batch(request, inbox)
                        .await
                        .map_err(|e| conn.failed(what, e))?;
                    Ok(replies.take(count).enumerate().map(Ok))
                };
                // Whether `visit` has what it wants, and whether the hub refused the size.
                let (mut wanted, mut too_large) = (false, false);
                let given = |(index, message): (usize, async_nats::Message)| {
                    match message.status.unwrap_or(StatusCode::OK) {
                        StatusCode::OK => {}
                        StatusCode::NOT_FOUND | StatusCode::TIMEOUT => return Ok(true),
                        status
                            if index == 0
                                && count > 1
                                && batch_too_large(status, message.description.as_deref()) =>
                        {
                            too_large = true;
                            return Ok(true);
                        }
                        status => {
                            return Err(HubError::Invalid(format!(
                                "{what}: {status} {:?}",
                                message.description
                            )));
                        }
                    }
                    let m = jetstream::Message {
                        message,
                        context: conn.js.clone(),
                    };
                    let info = m.info().map_err(|e| HubError::Invalid(e.to_string()))?;
                    if !batches.given(info.consumer_sequence, info.pending) {
                        return Err(conn.away(format!("{what}: a message was lost")));
                    }
                    through = info.stream_sequence;
                    wanted = visit(&m)?;
                    Ok(wanted)
                };
                let batch = visit_batch(batch, given, &late);
                backoff
                    .scan_attempt(&conn.url, what, Some(after), Box::pin(batch))
                    .await?;
                backoff.progressed(what, through);
                if wanted {
                    return Ok(true);
                }
                match too_large {
                    true => batches.limit = count / 2,
                    false => batches.pulled(),
                }
            }
            Ok(batches.whole())
        };
        conn.guarded(&subject, read).await
    }

    async fn next_subject(&self, filter: &str, first: u64) -> Result<Option<StreamMessage>> {
        #[cfg(feature = "integration")]
        self.subject_reads.fetch_add(1, Ordering::Relaxed);
        let subject = format!("{API_PREFIX}.STREAM.MSG.GET.{EVENTS}");
        let conn = &self.conn;
        let stream = conn.stream(EVENTS).await?;
        let found = conn.retry(&subject, || async {
            match stream.get_first_raw_message_by_subject(filter, first).await {
                Ok(raw) => Ok(Some(raw)),
                Err(e) if e.kind() == jetstream::stream::RawMessageErrorKind::NoMessageFound => {
                    Ok(None)
                }
                Err(e) => Err(conn.failed(&format!("reading {EVENTS}/{first}"), e)),
            }
        });
        found.await
    }

    /// A matching creation time and tail alone cannot distinguish a
    /// restored snapshot from the original stream. Check the last indexed
    /// record and any holes a restore might have filled.
    async fn same_history(
        &self,
        stream: &str,
        state: &jetstream::stream::State,
        ids: &Ids,
    ) -> Result<bool> {
        for (seq, time) in [ids.previous, ids.anchor].into_iter().flatten() {
            if seq < state.first_sequence {
                continue;
            }
            let stored = if seq == state.last_sequence {
                Some(state.last_timestamp.unix_timestamp_nanos())
            } else {
                self.raw(stream, seq)
                    .await?
                    .map(|m| m.time.unix_timestamp_nanos())
            };
            if stored != Some(time) {
                return Ok(false);
            }
        }
        if !ids
            .gaps
            .iter()
            .any(|&(_, last)| last >= state.first_sequence)
        {
            return Ok(true);
        }
        // STREAM.INFO can return all deleted sequences in one reply. Check
        // interval lengths so even a long purge needs no per-place requests.
        #[derive(serde::Deserialize)]
        struct Details {
            first_seq: u64,
            last_seq: u64,
            #[serde(default)]
            deleted: Vec<u64>,
        }
        #[derive(serde::Deserialize)]
        struct Reply {
            state: Details,
        }
        let subject = format!("{API_PREFIX}.STREAM.INFO.{stream}");
        let conn = &self.conn;
        #[cfg(feature = "integration")]
        self.deletion_reads.fetch_add(1, Ordering::Relaxed);
        let reply = conn
            .retry(&subject, || async {
                let response = conn
                    .client
                    .request(subject.clone(), r#"{"deleted_details":true}"#.into())
                    .await
                    .map_err(|e| conn.failed("reading stream deletions", e))?;
                serde_json::from_slice::<Reply>(&response.payload)
                    .map_err(|e| conn.away(format!("reading {stream} deletions: {e}")))
            })
            .await?;
        let Details {
            first_seq,
            last_seq,
            mut deleted,
        } = reply.state;
        if first_seq < ids.from || last_seq < ids.through {
            return Ok(false);
        }
        deleted.sort_unstable();
        Ok(ids.gaps.iter().all(|&(first, last)| {
            let first = first.max(first_seq);
            first > last
                || (deleted.partition_point(|&seq| seq <= last)
                    - deleted.partition_point(|&seq| seq < first)) as u64
                    == last - first + 1
        }))
    }

    /// The first message of `stream` whose `Nats-Msg-Id` is `id`, fetched whole
    /// (`event_find`). Each header is read once and its id kept. One whose subject the key
    /// does not read is refused.
    async fn find(&self, stream: &str, id: &str) -> Result<Option<Message>> {
        let mut ids = self.ids[usize::from(stream == NOTES)].lock().await;
        for _ in 0..=REOPENS {
            // Check the stream's lifetime even for a hit: the same id may be at
            // the same sequence in a new stream, with an earlier copy there too.
            let line = connects(&self.conn);
            let info = self.conn.stream_info(stream).await?;
            if line != connects(&self.conn) {
                continue;
            }
            let last = info.state.last_sequence;
            let made = Some(info.created.unix_timestamp_nanos());
            if ids.line != line
                || ids.made != made
                || last < ids.through
                || info.state.first_sequence < ids.from
                // A failed suffix read left two boundaries. Validate both
                // before replacing the older one. Otherwise the final check
                // below covers the entire lookup in one pass.
                || (ids.previous.is_some() && !self.same_history(stream, &info.state, &ids).await?)
            {
                *ids = Ids {
                    line,
                    made,
                    ..Ids::default()
                };
            }
            ids.previous = None;
            ids.drop_below(info.state.first_sequence);
            let read = |seq| self.raw(stream, seq);
            let mut lookup = Lookup::new(id, last, &ids);
            let mut raw = lookup.retained(&mut ids, read).await?;
            if raw.is_none() && last > ids.through {
                ids.previous = ids.anchor;
                self.read_ids(stream, last, &mut ids).await?;
                raw = lookup.retained(&mut ids, read).await?;
            }
            let now = self.conn.stream_info(stream).await?;
            if now.created != info.created
                || now.state.last_sequence < ids.through
                || now.state.first_sequence < ids.from
                || !self.same_history(stream, &now.state, &ids).await?
                || line != connects(&self.conn)
            {
                *ids = Ids::default();
                continue;
            }
            ids.previous = None;
            match raw {
                // Keep the prefix and take a fresh bounded tail.
                None if lookup.retry_miss(&ids, now.state.last_sequence) => continue,
                None => return Ok(None),
                Some(raw) if msg_id(&raw.headers) == Some(id) => return self.found(stream, raw),
                Some(_) => *ids = Ids::default(),
            }
        }
        Err(self
            .conn
            .away(format!("reading {stream}: the message kept changing")))
    }

    fn found(&self, stream: &str, raw: StreamMessage) -> Result<Option<Message>> {
        self.conn.check_read(raw.subject.as_str())?;
        let place = stored_place(stream, raw.sequence, raw.time)?;
        Ok(Message::decode_on(raw.subject.as_str(), &raw.payload, place).ok())
    }

    async fn raw(&self, stream: &str, seq: u64) -> Result<Option<StreamMessage>> {
        #[cfg(feature = "integration")]
        self.body_reads.fetch_add(1, Ordering::Relaxed);
        let conn = &self.conn;
        let from = conn.stream(stream).await?;
        let subject = format!("{API_PREFIX}.STREAM.MSG.GET.{stream}");
        conn.retry(&subject, || self.raw_once(&from, stream, seq))
            .await
    }

    async fn raw_once<T: Sync>(
        &self,
        from: &jetstream::stream::Stream<T>,
        stream: &str,
        seq: u64,
    ) -> Result<Option<StreamMessage>> {
        match from.get_raw_message(seq).await {
            Ok(raw) => Ok(Some(raw)),
            Err(e) if e.kind() == jetstream::stream::RawMessageErrorKind::NoMessageFound => {
                Ok(None)
            }
            Err(e) => Err(self.conn.failed(&format!("reading {stream}/{seq}"), e)),
        }
    }

    /// Read the headers of `stream` that came after those in `ids`, through its last one.
    /// The hub does not send a lost one again: the read fails there, and the next goes on
    /// from it. One that ends early, with a message deleted meanwhile or the last ones lost,
    /// is read on by a new reader, whose count is of what the hub still holds: only that
    /// tells the two apart.
    async fn read_ids(&self, stream: &str, last: u64, ids: &mut Ids) -> Result<()> {
        let mut backoff = self.conn.recovery.begin();
        let mut incomplete = 0;
        while incomplete <= REOPENS {
            // No reader where nothing is new: the hub keeps each one a while.
            if last <= ids.through {
                return Ok(());
            }
            match self.read_ids_on(stream, last, ids, &mut backoff).await {
                Ok(true) => return Ok(()),
                Ok(false) => incomplete += 1,
                Err(e) => backoff.wait("reading message ids", e).await?,
            }
        }
        let why = format!("reading {stream}: no read of it was whole");
        Err(self.conn.away(why))
    }

    /// One read of [`Self::read_ids`]: whether it gave all that its reader was to give.
    async fn read_ids_on(
        &self,
        stream: &str,
        last: u64,
        ids: &mut Ids,
        backoff: &mut Backoff,
    ) -> Result<bool> {
        let config = pull::Config {
            deliver_policy: match ids.through {
                0 => DeliverPolicy::All,
                n => DeliverPolicy::ByStartSequence {
                    start_sequence: n + 1,
                },
            },
            headers_only: true,
            ..Default::default()
        };
        let reader = backoff
            .attempt(
                &self.conn.url,
                "opening headers",
                self.conn.open(stream, config),
            )
            .await?;
        let due = reader.cached_info().num_pending;
        if due == 0 {
            // Those through `last` are deleted.
            ids.skip_to(last);
            return Ok(true);
        }
        let what = format!("reading {stream}");
        let (mut read, mut lost) = (0, false);
        self.read_to_end(&reader, stream, &what, backoff, |m| {
            match m.info() {
                Ok(i) if i.consumer_sequence == read + 1 => {
                    read += 1;
                    #[cfg(feature = "integration")]
                    self.header_reads[usize::from(stream == NOTES)].fetch_add(1, Ordering::Relaxed);
                    return Ok(ids.header(
                        last,
                        i.stream_sequence,
                        i.published.unix_timestamp_nanos(),
                        m.headers.as_ref().and_then(msg_id),
                    ));
                }
                _ => lost = true,
            }
            Ok(lost)
        })
        .await?;
        match lost {
            true => Err(self
                .conn
                .away(format!("{what}: a message after {} was lost", ids.through))),
            false if ids.through == last || read >= due => {
                ids.skip_to(last);
                Ok(true)
            }
            false => Ok(false),
        }
    }

    async fn write(&self, name: &str, change: DocWrite) -> Result<Revision> {
        let (unit, key) = check_doc(name)?;
        let bucket = bucket(unit);
        // Both opening the bucket and looking up the key can retry. A
        // restored bucket may reuse the caller's revision during either.
        let conn = &self.conn;
        let line = connects(conn);
        let store = self.store(&bucket).await?;
        let subject = format!("{API_PREFIX}.$KV.{bucket}.{key}");
        let expected = change.expected();
        let conflict = || HubError::Conflict {
            key: name.to_owned(),
            expected: expected.map_or(0, |r| r.0),
        };
        // Freeze the compare-and-set before retrying. In particular, never
        // chase a newer purge marker after a create lost its answer.
        let once = matches!(change, DocWrite::New(_));
        let current = self.entry(&bucket, key, name).await?;
        check_write_line(name, line, connects(conn))?;
        let mut revision = match (expected, current) {
            (None, None) => 0,
            // For once: a deletion is the key's last message too, so the hub refuses it.
            (None, Some(e)) if !once && e.operation != kv::Operation::Put => e.revision,
            (Some(r), Some(e)) if e.operation == kv::Operation::Put && e.revision == r.0 => r.0,
            _ => {
                conn.check_publish(&subject).await?;
                return Err(conflict());
            }
        };
        let value = match change {
            DocWrite::Create(v) | DocWrite::New(v) | DocWrite::Update(v, _) => {
                Some(serde_json::to_vec(&v).expect("a value is JSON"))
            }
            DocWrite::Delete(_) => None,
        };
        let js = context(&conn.client, conn.doc_wait);
        let publish_subject = kv_publish_subject(&store, API_PREFIX, key);
        // Recheck after each pause, before sending the conditional write.
        loop {
            let candidate = crate::hub::new_id();
            // Preserve previously valid documents that exactly fill MAX_DOC_BYTES
            // with only the CAS header: omit Nats-Msg-Id when adding it would
            // exceed the bucket limit, and do not blindly retry if its reply is lost.
            let write_id = value
                .as_ref()
                .is_none_or(|bytes| {
                    bytes.len() + doc_put_header_bytes(revision, Some(&candidate)) <= MAX_DOC_BYTES
                })
                .then_some(candidate);
            let mut publish = Publish::build().expected_last_subject_sequence(revision);
            if let Some(id) = &write_id {
                publish = publish.message_id(id.as_str());
            }
            publish = match &value {
                Some(bytes) => publish.payload(bytes.clone().into()),
                None => publish
                    .header("KV-Operation", "PURGE")
                    .header("Nats-Rollup", "sub"),
            };
            let mut attempts = 0;
            let mut send_once = || {
                attempts += 1;
                let publish = publish.clone();
                async {
                    if !conn.connected() {
                        return Err(conn.away(format!("disconnected before writing {name}")));
                    }
                    check_write_line(name, line, connects(conn))?;
                    let ack = js
                        .send_publish(publish_subject.clone(), publish)
                        .await
                        .map_err(|e| conn.failed(&format!("writing {name}"), e))?
                        .await;
                    ack.map(|ack| Revision(if value.is_some() { ack.sequence } else { 0 }))
                        .map_err(|e| match e.kind() {
                            PublishErrorKind::WrongLastSequence => conflict(),
                            _ => conn.failed(&format!("writing {name}"), e),
                        })
                }
            };
            let written = if write_id.is_some() {
                conn.document(&subject, send_once).await
            } else {
                let wait = conn.doc_wait.unwrap_or(conn.recovery.limit);
                conn.guarded(&subject, async {
                    tokio::time::timeout(wait, send_once())
                        .await
                        .map_err(|_| conn.away(format!("{subject}: no answer in {wait:?}")))?
                })
                .await
            };
            // A sweep may have removed the deletion marker. Only a definite
            // refusal on the first send permits a new condition. Never follow
            // a newer marker, or change the condition after a lost answer.
            if expected.is_none()
                && revision != 0
                && attempts == 1
                && matches!(written, Err(HubError::Conflict { .. }))
            {
                revision = 0;
                continue;
            }
            let Err(err @ HubError::Conflict { .. }) = written else {
                return written;
            };
            if attempts == 1 {
                return Err(err);
            }
            let Some(write_id) = write_id else {
                return Err(err);
            };
            check_write_line(name, line, connects(conn))?;
            // An earlier send can be what moved the document on. Check the hub's
            // duplicate index first (recovers this write's exact revision even
            // after a later overwrite within the window), then the live entry's
            // message id for an answer lost longer than the duplicate window.
            let recovered = conn
                .document(&subject, || async {
                    if !conn.connected() {
                        return Err(conn.away(format!("disconnected before checking {name}")));
                    }
                    check_write_line(name, line, connects(conn))?;
                    self.probe_duplicate_ack(&js, &publish_subject, &write_id)
                        .await
                })
                .await?;
            check_write_line(name, line, connects(conn))?;
            if let Some(ack) = recovered {
                tracing::info!(name, "the hub has the write whose answer was lost");
                return Ok(Revision(if value.is_some() { ack.sequence } else { 0 }));
            }
            let live = conn
                .last_for_subject(&store.stream_name, &format!("$KV.{bucket}.{key}"))
                .await?;
            let live = live
                .as_ref()
                .map(|m| (Revision(m.sequence), msg_id(&m.headers)));
            let landed = resolve_readback(
                name,
                line,
                connects(conn),
                live,
                Revision(revision),
                &write_id,
                err,
            )?;
            tracing::info!(name, "the document has the write whose answer was lost");
            return Ok(if value.is_some() { landed } else { Revision(0) });
        }
    }
}

/// Header bytes JetStream counts against `MAX_DOC_BYTES` for a conditional
/// document put with `Nats-Expected-Last-Subject-Sequence` and optional `Nats-Msg-Id`.
fn doc_put_header_bytes(revision: u64, write_id: Option<&str>) -> usize {
    let cas = b"NATS/1.0\r\nNats-Expected-Last-Subject-Sequence: \r\n\r\n".len()
        + revision.checked_ilog10().unwrap_or(0) as usize
        + 1;
    let id = write_id.map_or(0, |id| b"Nats-Msg-Id: \r\n".len() + id.len());
    cas + id
}

fn kv_publish_subject(store: &kv::Store, api_prefix: &str, key: &str) -> String {
    let mut subject = String::new();
    if store.use_jetstream_prefix {
        subject.push_str(api_prefix);
        subject.push('.');
    }
    subject.push_str(store.put_prefix.as_ref().unwrap_or(&store.prefix));
    subject.push_str(key);
    subject
}

/// The revision of a write at `after` whose answer was lost, where the document's
/// latest entry carries this write's unique `Nats-Msg-Id` past `after`.
fn landed(
    live: Option<(Revision, Option<&str>)>,
    after: Revision,
    write_id: &str,
) -> Option<Revision> {
    match live {
        Some((at, Some(id))) if at > after && id == write_id => Some(at),
        _ => None,
    }
}

/// Verify connection continuity before interpreting a readback, so a reconnect to a
/// restored bucket never turns an uncertain write into a definite conflict.
fn resolve_readback(
    name: &str,
    line: u64,
    current_line: u64,
    live: Option<(Revision, Option<&str>)>,
    after: Revision,
    write_id: &str,
    conflict: HubError,
) -> Result<Revision> {
    check_write_line(name, line, current_line)?;
    landed(live, after, write_id).ok_or(conflict)
}

fn check_write_line(name: &str, line: u64, current: u64) -> Result<()> {
    if current != line {
        tracing::warn!(
            name,
            "connection changed, stopping document write to avoid a reused revision"
        );
        return Err(HubError::Invalid(format!(
            "writing {name}: connection changed, revision may have been reused"
        )));
    }
    Ok(())
}

/// What a reader pulls: one consumer, which it can make again. A trait so that how a
/// reader recovers is tested without a hub.
#[async_trait]
trait Pull: Send + 'static {
    type Item: Send + 'static;
    /// One pull: a message, or none in the time of one pull. [`HubError::Denied`] is
    /// final; any other failure may be a consumer that the hub lost.
    async fn pull(&mut self, window: Duration) -> Result<Option<Self::Item>>;
    /// A watch must end if the connection changed even during a successful pull.
    fn continuity(&self) -> Result<()> {
        Ok(())
    }
    /// Make the consumer again.
    async fn reopen(&mut self) -> Result<()>;
    /// Whether the client is connected; away, it connects again by itself.
    fn connected(&self) -> bool;
    fn recovery(&self) -> Recovery;
    fn url(&self) -> &str;
    fn resume_after_loss(&self) -> bool {
        false
    }
    fn operation(&self) -> String;
}

/// A consumer as one reader pulls it.
struct Reader {
    conn: Arc<Conn>,
    stream: String,
    /// As it was asked for: an ephemeral reader is made again under a new name.
    config: pull::Config,
    consumer: PullConsumer,
    /// The stream sequence of the last message given, after which an ephemeral reader
    /// made again starts.
    last: Option<u64>,
    /// The number, among the consumer's deliveries, of the last one that this reader read.
    given: Arc<AtomicU64>,
    /// Document, bucket creation and connection generation at watch creation.
    watched: Option<(String, time::OffsetDateTime, u64)>,
    /// All that the hub had then was given since, or there was nothing.
    caught_up: Arc<Mutex<Moment>>,
    /// Of a durable: how long the hub keeps one pull.
    pull_for: Option<PullFor>,
}

/// A time by the clock of the day, which a host that sleeps does not stop, and by one that
/// nobody sets back.
#[derive(Debug, Clone, Copy)]
struct Moment {
    wall: Time,
    steady: std::time::Instant,
}

impl Moment {
    fn now() -> Self {
        Self {
            wall: chrono::Utc::now(),
            steady: std::time::Instant::now(),
        }
    }

    /// The longer of the two.
    fn since(self, earlier: Self) -> Duration {
        let wall = (self.wall - earlier.wall).to_std().unwrap_or_default();
        wall.max(self.steady.saturating_duration_since(earlier.steady))
    }
}

/// `[kit] pull_for` of the host file: a reader of a durable that stops is waited for until
/// the hub has ended its last pull, so it is short.
struct PullFor {
    every: Every,
    /// The value and why it is not the file's, as last logged.
    said: Option<(u64, Option<String>)>,
}

impl PullFor {
    fn new(file: Option<PathBuf>, timing: settings::Timing) -> Self {
        Self {
            every: Every::new(file, "pull_for", PULL_FOR, MAX_PULL.as_secs()).with_timing(timing),
            said: None,
        }
    }

    /// The value in force, read again at each pull and logged as it changes.
    fn now(&mut self) -> Duration {
        let refused = self.every.reread();
        let now = Some((self.every.secs, refused));
        if self.said != now {
            match now.as_ref().and_then(|(_, refused)| refused.as_ref()) {
                Some(why) => tracing::warn!(%why, "pulling"),
                None => tracing::info!("pulling: [kit] pull_for is {}s", self.every.secs),
            }
            self.said = now;
        }
        Duration::from_secs(self.every.secs)
    }
}

/// A pull that the hub has not answered.
///
/// One of a durable whose reader stops is not ended: it is heard to its end, and what the
/// hub gave it goes back. To unsubscribe loses that message until its ack wait is over. The
/// hub gives it to an inbox that is gone, and across accounts it is not told: one on its
/// way, one picked meanwhile, or the next one of all, for a pull whose inbox went before
/// the hub had taken it in.
struct Pulling {
    conn: Arc<Conn>,
    answers: Option<async_nats::Subscriber>,
    /// How long to wait for the expiry reply.
    guard: Duration,
    /// Of a durable, whose messages are acknowledged.
    gives_back: bool,
    /// The hub said that it had nothing to give.
    none: bool,
}

impl Pulling {
    /// The one message, or none in the time of the pull.
    async fn answer(&mut self) -> Result<Option<jetstream::Message>> {
        let Some(answers) = &mut self.answers else {
            return Ok(None);
        };
        // A hang guard: a pull that the hub dropped with its connection never ends itself.
        let guard = self.guard;
        let answer = tokio::time::timeout(guard, answers.next()).await;
        // Nothing more comes.
        self.answers = None;
        let Ok(Some(message)) = answer else {
            return Err(self
                .conn
                .away(format!("pulling: no answer within {guard:?}")));
        };
        match message.status.unwrap_or(StatusCode::OK) {
            StatusCode::OK => Ok(Some(jetstream::Message {
                message,
                context: self.conn.js.clone(),
            })),
            StatusCode::TIMEOUT | StatusCode::NOT_FOUND => {
                self.none = true;
                Ok(None)
            }
            // No responders on NEXT can mean the consumer was deleted.
            // A connected reader must reopen and check its bucket generation.
            status => {
                let why = message.description.unwrap_or_default();
                let why = std::io::Error::other(format!("{status} {why}"));
                Err(self.conn.failed("pulling", why))
            }
        }
    }

    async fn give_back(mut self) {
        let given = match self.answer().await {
            Ok(Some(m)) => m.message.reply,
            Ok(None) => None,
            // It ended, with nothing given.
            Err(e) => return tracing::debug!("the last pull of a reader: {e}"),
        };
        if let Some(reply) = given
            && let Err(e) = self.conn.nak(reply).await
        {
            tracing::warn!("a message not read may come again only after its ack wait: {e}");
        }
    }
}

impl Drop for Pulling {
    fn drop(&mut self) {
        let answers = self.answers.take();
        if self.gives_back && answers.is_some() {
            let rest = Self {
                conn: self.conn.clone(),
                answers,
                guard: self.guard,
                // Once only: a runtime that ends drops the task at once.
                gives_back: false,
                none: false,
            };
            returns::begin(rest.give_back());
        }
    }
}

// Leave at least half the window for the expiry to reach the reader.
fn pull_times(requested: Duration, window: Duration) -> (Duration, Duration) {
    let kept = requested.min(window / 2);
    (kept, window.min(kept + CONNECT_TIMEOUT))
}

impl Reader {
    /// Ask for one message.
    async fn ask(&mut self, window: Duration) -> Result<Pulling> {
        let kept = match &mut self.pull_for {
            Some(pull_for) => pull_for.now(),
            None => MAX_PULL,
        };
        // Leave time for the server to report an ordinary empty pull.
        let (kept, guard) = pull_times(kept, window);
        let conn = &self.conn;
        let inbox = async_nats::Subject::from(conn.client.new_inbox());
        let answers = conn.client.subscribe(inbox.clone()).await;
        let pulling = Pulling {
            conn: conn.clone(),
            answers: Some(answers.map_err(|e| conn.failed("pulling", e))?),
            guard,
            gives_back: self.pull_for.is_some(),
            none: false,
        };
        let one = pull::BatchConfig {
            batch: 1,
            expires: Some(kept),
            ..Default::default()
        };
        let asked = self.consumer.request_batch(one, inbox).await;
        asked.map_err(|e| conn.failed("pulling", e))?;
        Ok(pulling)
    }

    /// Check after opening, before installing the consumer.
    async fn check_bucket(&self) -> Result<()> {
        let Some((name, made, _)) = &self.watched else {
            return Ok(());
        };
        let info = self.conn.stream_info(&self.stream).await?;
        self.continuity()?;
        if goes_on(*made, self.last, info.created, info.state.last_sequence) {
            return Ok(());
        }
        Err(bucket_made_again(name))
    }
}

/// A stream made at `created` and now at `end` is the one made at `made` that has given
/// `last`. One put back from an older copy keeps its time and ends before it.
fn goes_on(
    made: time::OffsetDateTime,
    last: Option<u64>,
    created: time::OffsetDateTime,
    end: u64,
) -> bool {
    created == made && last.is_none_or(|last| last <= end)
}

#[async_trait]
impl Pull for Reader {
    type Item = jetstream::Message;

    async fn pull(&mut self, window: Duration) -> Result<Option<jetstream::Message>> {
        let name = &self.consumer.cached_info().name;
        let subject = format!("{API_PREFIX}.CONSUMER.MSG.NEXT.{}.{name}", self.stream);
        let conn = self.conn.clone();
        let began = Moment::now();
        let mut asked = None;
        let next = async { asked.insert(self.ask(window).await?).answer().await };
        let got = conn.guarded(&subject, next).await;
        if let (Err(HubError::Denied { .. }), Some(refused)) = (&got, &mut asked) {
            // The hub never had it, so there is no end to wait for.
            refused.answers = None;
        }
        let got = got?;
        let mut whole = asked.is_some_and(|a| a.none);
        if let Some(seq) = got.as_ref().and_then(|m| m.info().ok()) {
            self.last = Some(seq.stream_sequence);
            self.given.store(seq.consumer_sequence, Ordering::SeqCst);
            whole = seq.pending == 0;
        }
        // Not where this pull itself was left for too long: `continuity` then ends the watch.
        if whole && self.watched.is_some() {
            let mut caught_up = self.caught_up.lock().unwrap();
            if Moment::now().since(*caught_up) <= UNREAD {
                *caught_up = began;
            }
        }
        Ok(got)
    }

    fn continuity(&self) -> Result<()> {
        check_watch(&self.watched, connects(&self.conn), || {
            Moment::now().since(*self.caught_up.lock().unwrap())
        })
    }

    async fn reopen(&mut self) -> Result<()> {
        self.continuity()?;
        let mut config = self.config.clone();
        if self.stream == EVENTS && config.durable_name.is_some() {
            // The peer that covered the older events may have disappeared too.
            // Strict creation keeps any surviving or concurrently recreated reader.
            config.deliver_policy = DeliverPolicy::All;
        } else if config.durable_name.is_none()
            && let Some(seq) = self.last
        {
            let start_sequence = seq + 1;
            config.deliver_policy = DeliverPolicy::ByStartSequence { start_sequence };
        }
        let consumer = self.conn.open(&self.stream, config).await?;
        self.check_bucket().await?;
        self.consumer = consumer;
        Ok(())
    }

    fn url(&self) -> &str {
        &self.conn.url
    }
    fn recovery(&self) -> Recovery {
        self.conn.recovery
    }

    fn resume_after_loss(&self) -> bool {
        // Ephemeral consumers do not redeliver a lost response. Resume at
        // the last sequence actually seen, including after reconnect.
        self.config.durable_name.is_none()
    }
    fn operation(&self) -> String {
        format!(
            "pulling {}/{}",
            self.stream,
            self.consumer.cached_info().name
        )
    }
    fn connected(&self) -> bool {
        self.conn.connected()
    }
}

/// The messages of `p`, one pull at a time, so a message is given only to a reader that
/// waits for it. While the hub is away the pull is made again; a pull that fails while it
/// is there makes the consumer again, which the hub drops from an idle reader and loses
/// on a restart. A refusal, a consumer that cannot be made again, or one that still fails
/// [`REOPENS`] times over, ends the reader with its error.
fn pulled<P: Pull>(p: P) -> BoxStream<'static, Result<P::Item>> {
    futures::stream::unfold(Some((p, 0)), |state| async move {
        let (mut p, mut lost) = state?;
        let mut backoff = p.recovery().begin();
        let url = p.url().to_owned();
        loop {
            if let Err(e) = p.continuity() {
                return Some((Err(e), None));
            }
            let what = p.operation();
            let window = backoff.pull_window();
            let pulled = backoff.attempt(&url, &what, p.pull(window)).await;
            if let Err(e) = p.continuity() {
                return Some((Err(e), None));
            }
            let failure = match pulled {
                Ok(Some(m)) => {
                    backoff.answered(&p.operation());
                    return Some((Ok(m), Some((p, 0))));
                }
                Ok(None) => {
                    backoff.answered(&p.operation());
                    lost = 0;
                    continue;
                }
                Err(e @ HubError::Denied { .. }) => return Some((Err(e), None)),
                Err(e) => e,
            };
            if !p.connected() || matches!(failure, HubError::Unreachable { .. }) {
                if let Err(e) = backoff.wait(&p.operation(), failure).await {
                    return Some((Err(e), None));
                }
                if !p.resume_after_loss() {
                    continue;
                }
            } else {
                lost += 1;
                if lost > REOPENS {
                    return Some((Err(failure), None));
                }
                tracing::debug!("pulling: {failure}; making the consumer again");
            }
            loop {
                match backoff.attempt(&url, &what, p.reopen()).await {
                    Ok(()) => break,
                    Err(e @ HubError::Unreachable { .. }) => {
                        // Retry validation before any pull. Hub failures do
                        // not consume the budget for lost consumers.
                        if let Err(e) = backoff.wait(&what, e).await {
                            return Some((Err(e), None));
                        }
                    }
                    Err(e) => return Some((Err(e), None)),
                }
            }
        }
    })
    .boxed()
}

fn check_watch(
    watched: &Option<(String, time::OffsetDateTime, u64)>,
    current: u64,
    unread_for: impl FnOnce() -> Duration,
) -> Result<()> {
    if let Some((name, _, line)) = watched
        && *line != current
    {
        return Err(HubError::Invalid(format!(
            "the watch of {name} ended: the hub reconnected and its bucket may have changed"
        )));
    }
    if let Some((name, ..)) = watched
        && unread_for() > UNREAD
    {
        return Err(HubError::Invalid(format!(
            "the watch of {name} ended: it was not read to its end for {UNREAD:?}, and a deletion may be gone"
        )));
    }
    Ok(())
}

// The worker can finish a pull long before the caller resumes the watch.
// Validate on the caller's poll too, and end after the first error.
fn watch_on<T: Send + 'static>(
    messages: BoxStream<'static, Result<T>>,
    check: impl Fn() -> Result<()> + Send + 'static,
) -> BoxStream<'static, Result<T>> {
    checked(recovery::driven(messages), move |item| {
        check()?;
        Ok(item)
    })
}

/// The documents of `unit` that a watch reads in `bucket`, as they are written and deleted.
fn revisions(reader: Reader, unit: &str, bucket: &str) -> Revisions {
    let (of, stem) = (format!("doc.{unit}."), format!("$KV.{bucket}."));
    let conn = reader.conn.clone();
    let watched = reader.watched.clone();
    let caught_up = reader.caught_up.clone();
    watch_on(pulled(reader), move || {
        check_watch(&watched, connects(&conn), || {
            Moment::now().since(*caught_up.lock().unwrap())
        })
    })
    // doc_delete publishes PURGE. Keep skipping raw DEL and server
    // markers so a watch waiting for a lost row sees its restoration.
    .try_filter(|m| {
        let headers = m.headers.as_ref();
        std::future::ready(
            is_put(headers)
                || headers
                    .and_then(|h| h.get("KV-Operation"))
                    .is_some_and(|op| op.as_str() == "PURGE"),
        )
    })
    .map(move |m| {
        let m = m?;
        let info = m.info().map_err(|e| HubError::Invalid(e.to_string()))?;
        let key = m.subject.as_str().strip_prefix(&stem).unwrap_or_default();
        let name = format!("{of}{key}");
        if is_put(m.headers.as_ref()) {
            doc_of(&name, &m.payload, info.stream_sequence, info.published)
        } else {
            doc_of(&name, b"null", 0, info.published)
        }
    })
    .boxed()
}

fn stored_place(stream: &str, seq: u64, published: time::OffsetDateTime) -> Result<Place> {
    let accepted_at = hub_time(published)
        .ok_or_else(|| HubError::Invalid(format!("invalid publish time at {stream}/{seq}")))?;
    Ok(Place::new(stream, seq).with_accepted_at(accepted_at))
}

/// A time that the hub gave, with its nanoseconds. `None`: it cannot be held.
fn hub_time(t: time::OffsetDateTime) -> Option<Time> {
    Time::from_timestamp(t.unix_timestamp(), t.nanosecond())
}

/// Where and when the hub put `msg`, and how many times it is given: from its JetStream metadata,
/// without which it has no place, and is not read.
fn place_of(msg: &jetstream::Message) -> Result<(Place, u64)> {
    let i = msg.info().map_err(|e| {
        HubError::Invalid(format!("a message on {} with no place: {e}", msg.subject))
    })?;
    let delivered = u64::try_from(i.delivered).unwrap_or(1);
    let place = stored_place(i.stream, i.stream_sequence, i.published)?;
    Ok((place, delivered))
}

/// The first of `replies`, those on the reply subject of the request `kind` of `id`, that is
/// to its record `seq`. One to another record is passed over, as the last on the subject can
/// be an older record's, and so is one that cannot be read.
async fn first_reply(
    mut replies: impl Stream<Item = Result<(async_nats::Message, Place)>> + Unpin,
    kind: &str,
    id: &str,
    bound: &str,
    seq: u64,
) -> Result<Answer> {
    while let Some(next) = replies.next().await {
        let (m, place) = next?;
        let headers = m.headers.as_ref();
        let read = match request_seq(headers) {
            Ok(tag) if !is_reply_to(tag, seq) => continue,
            Ok(_) => Message::decode(&m.payload, place),
            Err(why) => Err(why),
        };
        match read {
            Ok(r) => return check_reply(r, headers, kind, id, bound),
            Err(why) => tracing::warn!("a reply to {kind} {id} that is not read: {why}"),
        }
    }
    Ok(Answer::NoAnswer { id: id.to_owned() })
}

/// The deadline covers publication (including retries) and the reply.
async fn request_before(
    clock: &dyn Clock,
    until: Time,
    id: &str,
    work: impl Future<Output = Result<Answer>>,
) -> Result<Answer> {
    tokio::select! {
        biased;
        () = clock.until(until) => Ok(Answer::NoAnswer { id: id.to_owned() }),
        answer = work => answer,
    }
}

/// `r`, the reply on the reply subject of the request `kind` of `id` whose binding is
/// `bound`: of the reply kind, naming the request, and bound to what it fixed. A reply
/// bound to other content is to another request under the id, which this one is not.
fn check_reply(
    r: Message,
    headers: Option<&async_nats::HeaderMap>,
    kind: &str,
    id: &str,
    bound: &str,
) -> Result<Answer> {
    let invalid = |why: String| Err(HubError::Invalid(why));
    if r.env.kind != reply_kind(kind) || r.body.get("id").and_then(Value::as_str) != Some(id) {
        return invalid(format!(
            "the reply on {id}'s subject is not one to {kind} {id}"
        ));
    }
    let of = headers
        .and_then(|h| h.get(REQUEST_HEADER))
        .map(|v| v.as_str());
    if of != Some(bound) {
        return Err(another_request(id, kind));
    }
    Ok(Answer::Reply(Box::new(r)))
}

fn delivery(
    msg: jetstream::Message,
    conn: Arc<Conn>,
    renewal: Option<Renewal>,
) -> Result<Delivery> {
    let subject = msg.subject.to_string();
    let (place, delivered) = place_of(&msg)?;
    let message = Message::decode_on(&subject, &msg.payload, place.clone())
        .and_then(|mut m| {
            if m.env.passed {
                m.env.origin = request_seq(msg.headers.as_ref())?;
                m.env.origin_accepted_at = request_accepted_at(msg.headers.as_ref())?;
            }
            Ok(m)
        })
        .map_err(|reason| Malformed {
            subject: subject.clone(),
            place,
            bytes: msg.payload.to_vec(),
            reason,
        });
    let reply: Option<async_nats::Subject> = msg.reply.as_ref().map(|r| r.to_string().into());
    let acker = NatsAck {
        renewal,
        // Copy just the reply subject. Even a slice of the wire buffer
        // could retain the whole payload while the bridge holds this note.
        reply,
        conn,
        settled: Once::default(),
    };
    Ok(Delivery::new(subject, message, delivered, Box::new(acker)))
}

// Park only a checked delivery whose drop can return it. A failed check
// ends the stream without ever creating an acker for a foreign subject.
fn checked_inbox<T: Send + 'static, U: Send + 'static>(
    messages: BoxStream<'static, Result<T>>,
    check: impl Fn(T) -> Result<U> + Send + 'static,
) -> BoxStream<'static, Result<U>> {
    recovery::driven(checked(messages, check))
}

fn checked<T: Send + 'static, U: Send + 'static>(
    messages: BoxStream<'static, Result<T>>,
    check: impl Fn(T) -> Result<U> + Send + 'static,
) -> BoxStream<'static, Result<U>> {
    futures::stream::try_unfold((messages, check), |(mut messages, check)| async move {
        let Some(msg) = messages.next().await.transpose()? else {
            return Ok(None);
        };
        Ok(Some((check(msg)?, (messages, check))))
    })
    .boxed()
}

#[derive(Debug, PartialEq, Eq)]
enum ReturnOutcome {
    Confirmed,
    Uncertain,
}

/// ACK and TERM can be retried. A return retires the delivery before sending.
#[derive(Default)]
struct Once {
    done: AtomicBool,
    returning: AtomicBool,
    /// One settlement at a time: a second waits for the first's answer.
    one: tokio::sync::Mutex<()>,
}

impl Once {
    async fn run(&self, settle: impl Future<Output = Result<()>>) -> Result<()> {
        let _one = self.one.lock().await;
        if self.done() {
            return Ok(());
        }
        if self.returning.load(Ordering::SeqCst) {
            return Err(HubError::Invalid(
                "prior return unconfirmed, cannot settle again".into(),
            ));
        }
        settle.await?;
        self.done.store(true, Ordering::SeqCst);
        Ok(())
    }

    async fn give_back<F: Future<Output = Result<()>>>(
        &self,
        policy: Recovery,
        url: &str,
        send: impl Future<Output = Result<()>>,
        mut probe: impl FnMut() -> F,
    ) -> Result<ReturnOutcome> {
        let _one = self.one.lock().await;
        if self.done() {
            return Ok(ReturnOutcome::Confirmed);
        }
        // Cancellation, a caller retry and Drop must never send a second
        // NAK to a delivery that can already have another holder.
        let mut backoff = policy.begin();
        let start = tokio::time::Instant::now();
        if !self.returning.swap(true, Ordering::SeqCst) {
            let wait = SIGNAL_WAIT.min(policy.limit / 3);
            let error = match tokio::time::timeout(wait, send).await {
                Ok(Ok(())) => {
                    self.done.store(true, Ordering::SeqCst);
                    return Ok(ReturnOutcome::Confirmed);
                }
                Ok(Err(e)) => e,
                Err(_) => HubError::Unreachable {
                    url: url.to_owned(),
                    reason: format!("no return confirmation in {wait:?}"),
                },
            };
            tracing::warn!(elapsed = ?start.elapsed(), "return unconfirmed, checking hub reachability");
            backoff.wait("returning a delivery", error).await?;
        }
        loop {
            match backoff.attempt(url, USER_INFO, probe()).await {
                Err(e @ HubError::Unreachable { .. }) => backoff.wait(USER_INFO, e).await?,
                Err(e) => return Err(e),
                Ok(()) => {
                    tracing::warn!(elapsed = ?start.elapsed(), "hub reachable, return still unconfirmed, leaving redelivery to the hub");
                    return Ok(ReturnOutcome::Uncertain);
                }
            }
        }
    }

    fn retired(&self) -> bool {
        self.done() || self.returning.load(Ordering::SeqCst)
    }

    fn done(&self) -> bool {
        self.done.load(Ordering::SeqCst)
    }

    /// Send what is no settlement, in its turn: a settlement waits for its end, and it is
    /// left out where one is made or on its way, as it may not come after that.
    async fn beside(&self, signal: impl Future<Output = Result<()>>) -> Result<()> {
        let Ok(_one) = self.one.try_lock() else {
            return Ok(());
        };
        if self.retired() {
            return Ok(());
        }
        signal.await
    }
}

/// One delivery's settlement on JetStream.
struct NatsAck {
    renewal: Option<Renewal>,
    reply: Option<async_nats::Subject>,
    conn: Arc<Conn>,
    settled: Once,
}

impl NatsAck {
    fn unsettled(&self, what: &str, e: impl std::fmt::Display) -> HubError {
        self.conn.away(format!("{what} a delivery: {e}"))
    }

    /// Settle with `kind`, once, and wait for the hub to confirm it (v2's `term`).
    async fn settle(&self, kind: AckKind, what: &str) -> Result<()> {
        self.settled
            .run(async {
                let reply = self.reply.clone();
                let reply = reply.ok_or_else(|| self.unsettled(what, "no ack subject"))?;
                let signal = || async {
                    let asked = self.conn.client.request(reply.clone(), kind.into());
                    match tokio::time::timeout(SIGNAL_WAIT, asked).await {
                        Ok(Ok(_)) => Ok(()),
                        Ok(Err(e)) => Err(self.unsettled(what, e)),
                        Err(_) => {
                            Err(self.unsettled(what, format!("no answer in {SIGNAL_WAIT:?}")))
                        }
                    }
                };
                let policy = self.conn.recovery;
                let result = policy.run(&self.conn.url, what, signal).await;
                if result.is_ok()
                    && let Some(renewal) = &self.renewal
                {
                    renewal.stop();
                }
                result
            })
            .await
    }
}

#[async_trait]
impl Acker for NatsAck {
    async fn ack(&self) -> Result<()> {
        self.settle(AckKind::Ack, "acknowledging").await
    }

    async fn nak(&self, delay: Duration) -> Result<()> {
        let delay = (!delay.is_zero()).then_some(delay);
        let conn = &self.conn;
        let send = async {
            if let Some(renewal) = &self.renewal {
                renewal.stop();
            }
            let reply = self
                .reply
                .clone()
                .ok_or_else(|| self.unsettled("returning", "no ack subject"))?;
            conn.client
                .request(reply, AckKind::Nak(delay).into())
                .await
                .map(drop)
                .map_err(|e| self.unsettled("returning", e))
        };
        self.settled
            .give_back(conn.recovery, &conn.url, send, || async {
                user_info(&conn.client, &conn.url).await.map(drop)
            })
            .await
            .map(drop)
    }

    async fn term(&self) -> Result<()> {
        self.settle(AckKind::Term, "terminating").await
    }

    /// Not a settlement: bounded, as a hub that does not answer must not hold the caller.
    async fn in_progress(&self) -> Result<()> {
        let what = "extending";
        // Each try in its turn beside a settlement, which waits for one try at most.
        let signal = || {
            self.settled.beside(async {
                let reply = self.reply.clone();
                let reply = reply.ok_or_else(|| self.unsettled(what, "no ack subject"))?;
                let sent = async {
                    let progress = AckKind::Progress.into();
                    let published = self.conn.client.publish(reply, progress).await;
                    published.map_err(|e| self.unsettled(what, e))?;
                    let flushed = self.conn.client.flush().await;
                    flushed.map_err(|e| self.unsettled(what, e))
                };
                match tokio::time::timeout(SIGNAL_WAIT, sent).await {
                    Ok(sent) => sent,
                    Err(_) => Err(self.unsettled(what, format!("no answer in {SIGNAL_WAIT:?}"))),
                }
            })
        };
        let policy = self.conn.recovery;
        policy.run(&self.conn.url, what, signal).await
    }

    fn superseded(mut self: Box<Self>) {
        self.reply = None;
    }
}

impl Drop for NatsAck {
    /// A delivery dropped unsettled, as by a reader that stopped, comes again at once.
    fn drop(&mut self) {
        drop(self.renewal.take());
        if let (Some(reply), false) = (self.reply.take(), self.settled.retired()) {
            let conn = self.conn.clone();
            returns::begin(async move {
                if let Err(e) = conn.nak(reply).await {
                    tracing::debug!("{e}");
                }
            });
        }
    }
}

/// A serial durable that a former process had a delivery or a pull of as this one opened it.
/// The hub hears a pull out also where its reader is gone, and gives it a message.
struct LeftOut {
    conn: Arc<Conn>,
    clock: Arc<dyn Clock>,
    stream: String,
    consumer: String,
    /// [`Reader::given`].
    ours: Arc<AtomicU64>,
    /// The delivery that a pull was seen to wait behind. The next pull may not be out yet.
    waited: AtomicU64,
    opened: Time,
}

impl LeftOut {
    fn by_a_former(reader: &Reader, clock: Arc<dyn Clock>) -> Option<Self> {
        let info = reader.consumer.cached_info();
        (info.num_ack_pending > 0 || info.num_waiting > 0).then(|| Self {
            conn: reader.conn.clone(),
            stream: reader.stream.clone(),
            consumer: info.name.clone(),
            ours: reader.given.clone(),
            waited: AtomicU64::new(0),
            opened: clock.now(),
            clock,
        })
    }
}

#[async_trait]
impl super::predecessor::Hold for LeftOut {
    /// A delivery out that this process was not given is a former one's only where a pull
    /// waits: one given back stays out for the hub until the next pull, which gets it, and
    /// one on its way here has ended ours.
    ///
    /// The hub does not say when a delivery was last extended. So past the wait that began
    /// as it was given, it is the wait from the open, and past that one from now.
    async fn now(&self) -> Result<super::predecessor::Held> {
        use super::predecessor::Held;
        let info = self
            .conn
            .consumer_info(&self.stream, &self.consumer)
            .await?;
        let now = self.clock.now();
        let theirs = info.filter(|i| {
            i.num_ack_pending > 0
                && i.delivered.consumer_sequence != self.ours.load(Ordering::SeqCst)
        });
        let Some(i) = theirs else {
            // No pull from before the open is left after this.
            return Ok(match now < self.opened + MAX_PULL {
                true => Held::NotNow,
                false => Held::Over,
            });
        };
        let number = i.delivered.consumer_sequence;
        if i.num_waiting > 0 {
            self.waited.store(number, Ordering::SeqCst);
        }
        if self.waited.load(Ordering::SeqCst) != number {
            return Ok(Held::NotNow);
        }
        let given = i.delivered.last_active.and_then(hub_time);
        let ends = [given, Some(self.opened)].into_iter().flatten();
        let mut ends = ends.map(|t| t + i.config.ack_wait);
        let until = ends.find(|t| *t > now).unwrap_or(now + i.config.ack_wait);
        Ok(Held::Until(until))
    }
}

/// The current rights of this connection's key, including its identity mark.
async fn user_info(client: &async_nats::Client, url: &str) -> Result<Value> {
    let away = |reason: String| HubError::Unreachable {
        url: url.to_owned(),
        reason,
    };
    let asked = tokio::time::timeout(CONNECT_TIMEOUT, client.request(USER_INFO, "".into()));
    let answer = asked
        .await
        .map_err(|_| away(format!("{USER_INFO}: no answer in {CONNECT_TIMEOUT:?}")))?
        .map_err(|e| away(format!("{USER_INFO}: {e}")))?;
    parse_user_info(&answer.payload)
}

fn parse_user_info(answer: &[u8]) -> Result<Value> {
    let invalid = |why: &str| HubError::Invalid(format!("the hub's answer on this key: {why}"));
    let v: Value = serde_json::from_slice(answer).map_err(|_| invalid("not JSON"))?;
    if let Some(e) = v.get("error") {
        return Err(invalid(&format!("an error, {e}")));
    }
    Ok(v)
}

/// Whether the hub's answer to [`USER_INFO`] lets the key publish on `subject`.
fn may_publish(info: &Value, subject: &str) -> bool {
    let any = |path| {
        info.pointer(path)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .any(|filter| matches(filter, subject))
    };
    any("/data/permissions/publish/allow") && !any("/data/permissions/publish/deny")
}

/// The filters of the key's [`READ_MARK`]s in the hub's answer to [`USER_INFO`], or `None`
/// where it has none.
fn read_marks(info: &Value) -> Option<Vec<String>> {
    let denied = info.pointer("/data/permissions/subscribe/deny");
    let reads: Vec<String> = denied
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter_map(|s| s.strip_prefix(READ_MARK)?.strip_prefix('.'))
        .map(str::to_owned)
        .collect();
    (!reads.is_empty()).then_some(reads)
}

/// The identity named by the mark in the hub's answer to [`USER_INFO`]: exactly one.
fn identity_of(v: &Value) -> Result<(String, Option<String>)> {
    let invalid = |why: &str| HubError::Invalid(format!("the hub's answer on this key: {why}"));
    let denied = v.pointer("/data/permissions/subscribe/deny");
    let denied = denied
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let prefix = format!("{IDENTITY_MARK}.");
    let mut marks = denied
        .iter()
        .filter_map(Value::as_str)
        .filter_map(|s| s.strip_prefix(&prefix));
    let id = match (marks.next(), marks.next()) {
        (Some(id), None) if is_sender(id) => id,
        _ => {
            return Err(invalid(
                "no one identity names it; the hub's layout is not the kit's",
            ));
        }
    };
    let prefix = format!("{HOST_MARK}.");
    let mut hosts = denied
        .iter()
        .filter_map(Value::as_str)
        .filter_map(|s| s.strip_prefix(&prefix));
    let host = match (hosts.next(), hosts.next()) {
        (None, None) => None,
        (Some(h), None) if is_host(h) && id.ends_with(&format!(".{h}")) => Some(h.to_owned()),
        _ => return Err(invalid("invalid host of this identity")),
    };
    Ok((id.to_owned(), host))
}

/// A stream or bucket that the hub does not have (JetStream 10059) says what makes it
/// (`missing`).
fn missing_hint(reason: String) -> String {
    match reason.contains("error code 10059") {
        true => format!("{reason}; the hub's layout is not applied"),
        false => reason,
    }
}

/// Whether a JetStream request failed because the hub timed out, had no responders or
/// could not do it now (exit 10), rather than a refusal (`is_unreachable_request`).
fn is_unreachable(err: &(dyn std::error::Error + 'static)) -> bool {
    use jetstream::context::{
        ConsumerInfoError, ConsumerInfoErrorKind, PublishError, PublishErrorKind, RequestError,
        RequestErrorKind,
    };
    // Each error of the chain that says the hub did not answer, whether it is the one
    // that async-nats made of a timeout, with no source, or wraps one: a kind that does
    // not say so goes on to its source, as `ConsumerErrorKind::Request` wraps a request
    // that had no responders.
    macro_rules! away {
        ($e:expr; $($error:ty => $kinds:pat),* $(,)?) => {
            $(if $e.downcast_ref::<$error>().is_some_and(|x| matches!(x.kind(), $kinds)) {
                return true;
            })*
        };
    }
    let mut cur: Option<&(dyn std::error::Error + 'static)> = Some(err);
    while let Some(e) = cur {
        away!(e;
            async_nats::RequestError => async_nats::RequestErrorKind::TimedOut | async_nats::RequestErrorKind::NoResponders,
            RequestError => RequestErrorKind::TimedOut | RequestErrorKind::NoResponders,
            // No stream took it: async-nats' name for a publish with no responders.
            PublishError => PublishErrorKind::TimedOut | PublishErrorKind::BrokenPipe | PublishErrorKind::StreamNotFound,
            ConsumerError => ConsumerErrorKind::TimedOut,
            // async-nats 0.42 drops the request source (including no
            // responders or a broken pipe) converting these two errors.
            jetstream::stream::ConsumerCreateStrictError => ConsumerCreateStrictErrorKind::TimedOut | ConsumerCreateStrictErrorKind::Request,
            jetstream::stream::ConsumerUpdateError => ConsumerUpdateErrorKind::TimedOut | ConsumerUpdateErrorKind::Request,
            ConsumerInfoError => ConsumerInfoErrorKind::TimedOut | ConsumerInfoErrorKind::NoResponders,
            jetstream::stream::DirectGetError => jetstream::stream::DirectGetErrorKind::TimedOut | jetstream::stream::DirectGetErrorKind::ErrorResponse(StatusCode::NO_RESPONDERS, _),
            kv::EntryError => kv::EntryErrorKind::TimedOut,
            kv::UpdateError => kv::UpdateErrorKind::TimedOut,
            kv::StatusError => kv::StatusErrorKind::TimedOut,
        );
        if e.is::<PublishError>()
            && let Some(refusal) = e.source().and_then(|s| s.downcast_ref())
            && is_the_hubs_state(refusal)
        {
            return true;
        }
        cur = e.source();
    }
    false
}

/// The hub took a publish and could not store it, as with its storage full (503): its own
/// state, which passes, and not what was sent (400).
fn is_the_hubs_state(refusal: &jetstream::Error) -> bool {
    refusal.code() >= 500
}

/// A read of one document is a request of the client, a write one of the context.
fn waiting(
    options: async_nats::ConnectOptions,
    wait: Option<Duration>,
) -> async_nats::ConnectOptions {
    match wait {
        Some(_) => options.request_timeout(wait),
        None => options,
    }
}

fn context(client: &async_nats::Client, wait: Option<Duration>) -> jetstream::Context {
    let mut js = jetstream::with_prefix(client.clone(), API_PREFIX);
    if let Some(wait) = wait {
        js.set_timeout(wait);
    }
    js
}

fn named_consumer(stream: &str, config: pull::Config) -> (pull::Config, String, String) {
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
    (config, name, subject)
}

fn create_setting(file: Option<PathBuf>) -> Every {
    // A request must be able to wait out one connect.
    Every::new(file, "create_for", 60, 600).at_least(CONNECT_TIMEOUT.as_secs() + 1)
}

fn create_wait(setting: &mut Every) -> Duration {
    if let Some(why) = setting.reread() {
        tracing::warn!(%why, "opening reader");
    }
    Duration::from_secs(setting.secs)
}

// Leave room for the first jittered pause and another request even when
// create_for and hub_away have their identical defaults.
fn create_attempt(setting: &mut Every, limit: Duration) -> Duration {
    let reserve = (limit / 2).min(CONNECT_TIMEOUT + Duration::from_secs(1));
    create_wait(setting).min(limit - reserve)
}

// One timeout count across strict creation, fallback and outer retries.
#[derive(Default)]
struct Opening {
    timeouts: usize,
}

impl Opening {
    const PAUSES: [u64; 3] = [500, 1000, 2000];

    fn exhausted(&self) -> bool {
        self.timeouts > Self::PAUSES.len()
    }
}

/// A lost reply can leave a live consumer. Replay the same named request
/// (JetStream CreateConsumer binds an identical configuration).
async fn retry_create<T, F>(
    opening: &mut Opening,
    subject: &str,
    limit: Duration,
    mut wait: impl FnMut() -> Duration,
    mut create: impl FnMut() -> F,
) -> std::result::Result<T, ConsumerError>
where
    F: Future<Output = std::result::Result<T, ConsumerError>>,
{
    let start = tokio::time::Instant::now();
    let mut limits = LIMIT_PAUSES_MS.into_iter();
    loop {
        let answer = tokio::time::timeout(wait(), create())
            .await
            .unwrap_or_else(|_| Err(ConsumerErrorKind::TimedOut.into()));
        let Err(e) = answer else { return answer };
        let base = if at_limit(&e) {
            limits.next()
        } else if e.kind() == ConsumerErrorKind::TimedOut {
            opening.timeouts += 1;
            Opening::PAUSES.get(opening.timeouts - 1).copied()
        } else {
            None
        };
        let Some(base) = base else { return Err(e) };
        let pause = base + uuid::Uuid::new_v4().as_u128() as u64 % base;
        let pause = Duration::from_millis(pause).min(limit / 4);
        tracing::warn!(subject, elapsed = ?start.elapsed(), ?pause, "opening reader, retrying: {e}");
        tokio::time::sleep(pause).await;
    }
}

fn at_limit(e: &ConsumerError) -> bool {
    matches!(
        e.kind(),
        ConsumerErrorKind::JetStream(api) if api.error_code() == ErrorCode::MAXIMUM_CONSUMERS_LIMIT
    )
}

fn msg_id(headers: &async_nats::HeaderMap) -> Option<&str> {
    let id = headers.get(async_nats::header::NATS_MESSAGE_ID)?;
    Some(id.as_str())
}

/// Give each message of the pull `batch` to `visit`, until it ends or `visit` says that it
/// is done. `late` is the error where the pull does not begin,
/// or its next message does not come, in [`CONNECT_TIMEOUT`].
async fn visit_batch<M, S: futures::Stream<Item = Result<M>>>(
    batch: impl Future<Output = Result<S>>,
    mut visit: impl FnMut(M) -> Result<bool>,
    late: impl Fn(tokio::time::error::Elapsed) -> HubError,
) -> Result<()> {
    use tokio::time::timeout;
    let batch = timeout(CONNECT_TIMEOUT, batch).await.map_err(&late)??;
    tokio::pin!(batch);
    while let Some(m) = timeout(CONNECT_TIMEOUT, batch.next())
        .await
        .map_err(&late)?
    {
        if visit(m?)? {
            return Ok(());
        }
    }
    Ok(())
}

fn batch_too_large(status: StatusCode, description: Option<&str>) -> bool {
    status.as_u16() == 413
        || (status.as_u16() == 409
            && description.is_some_and(|s| s.starts_with("Exceeded MaxRequestBatch of ")))
}

/// How far a read of a reader is. The hub ends a pull before it is full where a message
/// that it was to give is gone, as when a key is written again, or where the connection is
/// made again. So neither a short pull nor the count is the end: only a message that says
/// that none is left after it.
struct Batches {
    limit: usize,
    due: u64,
    seen: u64,
    /// How many the hub had left after the last message that came.
    left: u64,
    /// What had come before this pull.
    before: u64,
    /// The pulls in a row that gave none, and those after `due` had come.
    empty: u32,
    beyond: u32,
}
impl Batches {
    fn new(due: u64) -> Self {
        Self {
            limit: READ_BATCH,
            due,
            seen: 0,
            left: due,
            before: 0,
            empty: 0,
            beyond: 0,
        }
    }
    /// The size of the next pull, or none where the read is whole or given up.
    fn next(&self) -> Option<usize> {
        let goes_on = self.left > 0 && self.empty <= REOPENS && self.beyond <= REOPENS;
        goes_on.then(|| self.left.min(self.limit as u64) as usize)
    }
    /// The delivery numbered `sequence` came, with `left` after it. False where one before
    /// it did not come.
    fn given(&mut self, sequence: u64, left: u64) -> bool {
        self.seen += 1;
        self.left = left;
        self.seen == sequence
    }
    fn pulled(&mut self) {
        let gave = self.seen > self.before;
        self.empty = if gave { 0 } else { self.empty + 1 };
        self.beyond += u32::from(self.seen >= self.due);
        self.before = self.seen;
    }
    fn whole(&self) -> bool {
        self.left == 0
    }
}

/// A KV message that holds a value, not a delete or a purge (`kv_read::is_put`).
fn is_put(headers: Option<&async_nats::HeaderMap>) -> bool {
    let Some(headers) = headers else { return true };
    if let Some(op) = headers.get("KV-Operation") {
        return !matches!(op.as_str(), "DEL" | "PURGE");
    }
    // By its own name: one from the wire is not found under the same text.
    !headers
        .get(async_nats::header::NATS_MARKER_REASON)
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

/// [`doc_of`] for a listing, which goes on past a value that is not JSON.
fn row_of(name: &str, bytes: &[u8], revision: u64, created: time::OffsetDateTime) -> DocRow {
    match doc_of(name, bytes, revision, created) {
        Ok(doc) => DocRow::Doc(doc),
        Err(e) => DocRow::Unread(UnreadDoc {
            name: name.to_owned(),
            revision: Some(Revision(revision)),
            reason: e.to_string(),
        }),
    }
}

/// `doc.<unit>.<key>`: the unit a token, and the key a bucket key, `a/b=c` too.
pub(crate) fn check_doc(name: &str) -> Result<(&str, &str)> {
    let invalid = || HubError::Invalid(format!("{name:?} is not a doc.<unit>.<key>"));
    let rest = name.strip_prefix("doc.").ok_or_else(invalid)?;
    let (unit, key) = rest.split_once('.').ok_or_else(invalid)?;
    if !is_token(unit) {
        return Err(invalid());
    }
    check_kv_key(key)?;
    Ok((unit, key))
}

/// `doc.<unit>.<start of a key>`: the unit a token, as in [`check_doc`].
pub(super) fn check_prefix(prefix: &str) -> Result<(&str, &str)> {
    let invalid = || HubError::Invalid(format!("{prefix:?} is not under doc.<unit>."));
    let rest = prefix.strip_prefix("doc.").ok_or_else(invalid)?;
    let (unit, keys) = rest.split_once('.').ok_or_else(invalid)?;
    match is_token(unit) {
        true => Ok((unit, keys)),
        false => Err(invalid()),
    }
}

/// [`check_prefix`] of whole tokens: `doc.<unit>.` or `doc.<unit>.<key>.`.
pub(super) fn check_under(prefix: &str) -> Result<(&str, &str)> {
    if !prefix.ends_with('.') {
        let why = format!("{prefix:?} does not end after a whole token");
        return Err(HubError::Invalid(why));
    }
    check_doc(&format!("{prefix}x"))?;
    check_prefix(prefix)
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
    fn kit_timing(&self) -> settings::Timing {
        self.timing.clone()
    }

    fn identity(&self) -> &str {
        &self.conn.identity
    }

    fn host(&self) -> Option<&str> {
        self.host.as_deref()
    }

    fn clock(&self) -> Arc<dyn Clock> {
        self.clock.clone()
    }

    async fn publish(&self, event: Draft) -> Result<SendReceipt> {
        event.check_event()?;
        self.put_event(event).await
    }

    async fn send_note(&self, seat: &str, note: Draft) -> Result<SendReceipt> {
        self.note(NoteTarget::Legacy(seat), note).await
    }

    async fn send_note_to(&self, seat: &Seat, note: Draft) -> Result<SendReceipt> {
        self.note(NoteTarget::Seat(seat), note).await
    }

    async fn request(&self, request: Draft, until: Time) -> Result<Answer> {
        check_name("req", &request.kind)?;
        let subject = request.kind.clone();
        let mut msg = self.message(request);
        let id = msg.env.id.clone();
        let (until, reply) = stamp_request(&mut msg, &self.nkey, until);
        let bound = binding(&msg);
        let destination = msg.env.request_subject();
        let key = format!("{subject}:{id}");
        let publish = self.put_once(&destination, &key, &msg);
        if self.clock.now() >= until {
            publish.await?;
            return Ok(Answer::NoAnswer { id });
        }
        // The reply, there already for an ask again, or to come; the reader is made
        // within the wait, so its making does not outlast `until`.
        let wait = async {
            let sent = publish.await?;
            let config = pull::Config {
                deliver_policy: DeliverPolicy::LastPerSubject,
                filter_subject: reply.clone(),
                ..Default::default()
            };
            let replies = pulled(self.reader(REPLIES, config).await?).map(|m| {
                let m = m?;
                let place = place_of(&m)?.0;
                Ok((m.message, place))
            });
            let seq = sent.place.seq;
            first_reply(std::pin::pin!(replies), &subject, &id, &bound, seq).await
        };
        request_before(self.clock.as_ref(), until, &id, Box::pin(wait)).await
    }

    async fn requests(&self, unit: &str) -> Result<Deliveries> {
        let shared = request_config(unit, request_consumer(unit), format!("req.{unit}.>"))?;
        let shared = self.deliveries(self.reader(REQUESTS, shared).await?);
        let (name, filter) = host_consumer(unit, self.host());
        let addressed = request_config(unit, name, filter)?;
        let addressed = self.deliveries(self.reader(REQUESTS, addressed).await?);
        Ok(futures::stream::select(shared, addressed).boxed())
    }

    async fn addressed_requests(&self, unit: &str) -> Result<Deliveries> {
        let host = needs_host(self.host())?;
        let (name, filter) = host_consumer(unit, Some(host));
        let addressed = request_config(unit, name, filter)?;
        Ok(self.deliveries(self.reader(REQUESTS, addressed).await?))
    }

    async fn pass(&self, request: &Message, host: &str) -> Result<SendReceipt> {
        let msg = request.to_host(host)?;
        let key = request.pass_id();
        let mut headers = async_nats::HeaderMap::new();
        headers.insert(REQUEST_SEQ, request.place.seq.to_string().as_str());
        if let Some(at) = request.accepted_at() {
            headers.insert(REQUEST_ACCEPTED_AT, at.to_rfc3339().as_str());
        }
        self.put_with(&msg.env.request_subject(), &key, &msg, Some(headers))
            .await
    }

    async fn answer(&self, request: &Message, body: Value) -> Result<()> {
        self.answer_to(request, body, ReplyWrite::Replace).await
    }

    async fn answer_once(&self, request: &Message, body: Value) -> Result<()> {
        self.answer_to(request, body, ReplyWrite::Once).await
    }

    async fn answer_if_empty(&self, request: &Message, body: Value) -> Result<()> {
        self.answer_to(request, body, ReplyWrite::IfEmpty).await
    }

    async fn replace_reply(&self, target: &ReplyTarget, body: Value) -> Result<()> {
        self.answer_target(target, body, ReplyWrite::Replace).await
    }

    async fn consume(&self, durable: &str, filters: &[String]) -> Result<Deliveries> {
        self.consume_with_start(durable, filters, None).await
    }

    async fn consume_with_start(
        &self,
        durable: &str,
        filters: &[String],
        start: Option<&crate::StartBack>,
    ) -> Result<Deliveries> {
        check_durable(durable)?;
        if let Some(f) = filters.iter().find(|f| stream_of_filter(f).is_none()) {
            let why = format!("{f:?} is not a filter of evt. or note.");
            return Err(HubError::Invalid(why));
        }
        for f in filters {
            self.conn.check_read(f)?;
        }
        let mut all = Vec::new();
        for stream in [EVENTS, NOTES] {
            let of = |f: &&String| stream_of_filter(f) == Some(stream);
            let filter_subjects: Vec<String> = filters.iter().filter(of).cloned().collect();
            if filter_subjects.is_empty() {
                continue;
            }
            let mut config = self.durable(durable, filter_subjects);
            if stream == EVENTS
                && let Some(start) = start
                && let Some(since) = start.cutoff(self, durable).await
                && let Some(ns) = since.timestamp_nanos_opt()
                && let Ok(start_time) = time::OffsetDateTime::from_unix_timestamp_nanos(ns.into())
            {
                config.deliver_policy = DeliverPolicy::ByStartTime { start_time };
            }
            let reader = self.reader(stream, config).await?;
            if let Some(held) = LeftOut::by_a_former(&reader, self.clock.clone()) {
                super::predecessor::found(held);
            }
            all.push(self.deliveries(reader));
        }
        // No filter: nothing comes, and the consumer stays open, as on the hub in memory.
        if all.is_empty() {
            return Ok(futures::stream::pending().boxed());
        }
        Ok(futures::stream::select_all(all).boxed())
    }

    async fn note_inbox(&self, durable: &str, seat: &Seat) -> Result<NoteInbox> {
        let filters = seat.note_filters().map_err(HubError::Invalid)?;
        self.inbox(durable, filters, Duration::ZERO).await
    }

    async fn control_inbox(&self, durable: &str, name: &str) -> Result<NoteInbox> {
        self.inbox(durable, control_inbox_filters(name)?, Duration::ZERO)
            .await
    }

    async fn expiring_note_inbox(
        &self,
        durable: &str,
        seat: &Seat,
        idle: Duration,
    ) -> Result<NoteInbox> {
        self.inbox(durable, expiring_note_filters(seat, idle)?, idle)
            .await
    }

    async fn expiring_control_inbox(
        &self,
        durable: &str,
        name: &str,
        idle: Duration,
    ) -> Result<NoteInbox> {
        self.inbox(durable, expiring_control_filters(name, idle)?, idle)
            .await
    }

    async fn note_readers(&self) -> Result<Vec<(String, Vec<String>)>> {
        let conn = &self.conn;
        let own = consumer_name(&conn.identity, "");
        let api = format!("CONSUMER.LIST.{NOTES}");
        let subject = format!("{API_PREFIX}.{api}");
        let listed = conn.consumer_pages(&subject, |offset| {
            let api = api.clone();
            async move {
                use jetstream::response::Response;
                let what = "listing the note readers";
                let response: Response<ConsumerPage<jetstream::consumer::Info>> = conn
                    .js
                    .request(api, &serde_json::json!({ "offset": offset }))
                    .await
                    .map_err(|e| conn.failed(what, e))?;
                match response {
                    Response::Ok(page) => Ok(page),
                    Response::Err { error } => Err(conn.failed(what, error)),
                }
            }
        });
        let mut readers: Vec<_> = (listed.await?.into_iter())
            .filter_map(|info| {
                let durable = info.config.durable_name?.strip_prefix(&own)?.to_owned();
                let mut filters = info.config.filter_subjects;
                if !info.config.filter_subject.is_empty() {
                    filters.push(info.config.filter_subject);
                }
                Some((durable, filters))
            })
            .collect();
        readers.sort();
        // A page that shifts while it is listed can give one twice.
        readers.dedup();
        Ok(readers)
    }

    async fn retire_note_reader(
        &self,
        durable: &str,
        after: Duration,
        empty_only: bool,
    ) -> Result<bool> {
        check_durable(durable)?;
        check_limit("the time to its end", after)?;
        let conn = &self.conn;
        let name = consumer_name(&conn.identity, durable);
        let Some(info) = conn.consumer_info(NOTES, &name).await? else {
            return Ok(false);
        };
        let created = info.created;
        let mut first = Some(info);
        let subject = format!("{API_PREFIX}.CONSUMER.CREATE.{NOTES}.{name}");
        Box::pin(conn.retry_operation(&subject, || {
            let initial = first.take();
            let name = &name;
            async move {
                // Recheck generation and pending work before repeating
                // an unconfirmed update. Never replay a stale configuration.
                let info = match initial {
                    Some(info) => info,
                    None => {
                        let Some(live) = conn.consumer_info(NOTES, name).await? else {
                            return Ok(false);
                        };
                        if live.created != created {
                            return Err(HubError::Invalid(format!(
                                "{name}: replaced during retirement"
                            )));
                        }
                        if live.config.inactive_threshold == after {
                            return Ok(true);
                        }
                        live
                    }
                };
                if empty_only && (info.num_pending != 0 || info.num_ack_pending != 0) {
                    return Ok(false);
                }
                conn.retire(info, after).await
            }
        }))
        .await
    }

    /// An identity that reads no note is not told of one. Where it writes notes, the id may
    /// be of one that it sent, so it is refused and not told that there is none. With the
    /// read of the notes, by a row of its `hub.toml` too, each id has its answer.
    async fn fetch(&self, id: &str) -> Result<Option<Message>> {
        for stream in [EVENTS, NOTES] {
            if stream == NOTES && !self.conn.reads_notes() {
                return match self.conn.writes_notes {
                    true => Err(self.conn.denial("note.>")),
                    false => Ok(None),
                };
            }
            if let Some(m) = self.find(stream, id).await? {
                return Ok(Some(m));
            }
        }
        Ok(None)
    }

    async fn read_at(&self, place: &Place) -> Result<Option<Message>> {
        check_message_stream(place)?;
        let (stream, seq) = (place.stream.as_str(), place.seq);
        // JetStream numbers from one, and refuses a read of zero as a bad request.
        if seq == 0 {
            return Ok(None);
        }
        let Some(raw) = self.raw(stream, seq).await? else {
            return Ok(None);
        };
        self.conn.check_read(raw.subject.as_str())?;
        // The caller's place names the record. Its time is the stored one.
        let place = stored_place(stream, seq, raw.time)?;
        Ok(Message::decode_on(raw.subject.as_str(), &raw.payload, place).ok())
    }

    async fn events_tail(&self) -> Result<Place> {
        let last = self.conn.stream_info(EVENTS).await?.state.last_sequence;
        Ok(Place::new(EVENTS, last))
    }

    async fn events_fence(&self, marker: Draft) -> Result<EventsFence> {
        let marker = marker.into_marker()?;
        let kind = marker.kind.clone();
        let before = self.stream_state(&kind).await?.created;
        let sent = self.put_event(marker).await?;
        let after = self.stream_state(&kind).await?.created;
        EventsFence::at(kind, sent, before, after)
    }

    async fn stream_state(&self, of: &str) -> Result<StreamState> {
        let (stream, subject) = stream_and_subject(of)?;
        if self.conn.check_read(&format!("info.{stream}")).is_err() {
            self.conn.check_read(of)?;
        }
        let info = self.conn.stream_info(&stream).await?;
        let created = hub_time(info.created).ok_or_else(|| {
            HubError::Invalid(format!(
                "invalid creation time of {stream}: {}",
                info.created
            ))
        })?;
        Ok(StreamState {
            stream,
            subject,
            created,
            last: info.state.last_sequence,
            keys: info.state.subjects_count,
            messages: info.state.messages,
            bytes: info.state.bytes,
        })
    }

    async fn event_next(
        &self,
        filters: &[String],
        after: &Place,
        through: &Place,
    ) -> Result<EventStep> {
        check_event_filters(filters)?;
        for f in filters {
            self.conn.check_read(f)?;
        }
        let Some(first) = first_after(after, through)? else {
            return Ok(EventStep::End);
        };
        let found = self.next_subject("evt.>", first).await?;
        if let Some(gap) = gap_before(first, found.as_ref().map(|raw| raw.sequence), through) {
            return Ok(gap);
        }
        let raw = found.expect("no gap: an event at the first place");
        let place = stored_place(EVENTS, raw.sequence, raw.time)?;
        let subject = raw.subject.as_str();
        if !filters.iter().any(|f| crate::hub::matches(f, subject)) {
            return Ok(EventStep::Passed(place));
        }
        Ok(event_step(subject, &raw.payload, place))
    }

    async fn event_batch(
        &self,
        filters: &[String],
        after: &Place,
        through: &Place,
        limit: std::num::NonZeroUsize,
    ) -> Result<Vec<EventStep>> {
        check_event_filters(filters)?;
        for f in filters {
            self.conn.check_read(f)?;
        }
        let Some(first) = first_after(after, through)? else {
            return Ok(Vec::new());
        };
        let line = connects(&self.conn);
        let before = self.conn.stream_info(EVENTS).await?;
        let dense = |s: &jetstream::stream::State| {
            s.messages > 0 && s.last_sequence.checked_sub(s.first_sequence) == Some(s.messages - 1)
        };
        let end = through
            .seq
            .min(first.saturating_add(limit.get() as u64 - 1));
        if end > before.state.last_sequence
            || !dense(&before.state)
            || filters.is_empty()
            || first < before.state.first_sequence
        {
            // A filtered GET cannot locate interior deletions or prove
            // coverage beyond the tail observed before the first GET.
            let steps = super::individual_steps(self, filters, after, through, limit).await?;
            let now = self.conn.stream_info(EVENTS).await?;
            if line != connects(&self.conn) || before.created != now.created {
                return Err(self.conn.away("EVT changed during batch".into()));
            }
            return Ok(steps);
        }
        // Merge the next match of each filter. Overlapping filters advance
        // together, and a quiet filter is queried only once.
        let mut next = Vec::new();
        for f in filters {
            next.push(self.next_subject(f, first).await?);
        }
        let mut steps = Vec::new();
        for seq in first..=end {
            let mut matched = None;
            for (f, head) in filters.iter().zip(&mut next) {
                if head.as_ref().is_some_and(|m| m.sequence == seq) {
                    matched = head.take();
                    if seq < end {
                        *head = self.next_subject(f, seq + 1).await?;
                    }
                }
            }
            steps.push(if let Some(raw) = matched {
                self.conn.check_read(raw.subject.as_str())?;
                let place = stored_place(EVENTS, seq, raw.time)?;
                event_step(raw.subject.as_str(), &raw.payload, place)
            } else {
                EventStep::Passed(Place::new(EVENTS, seq))
            });
        }
        // A deletion during the merge could otherwise look like a passed event.
        let now = self.conn.stream_info(EVENTS).await?;
        if line != connects(&self.conn)
            || before.created != now.created
            || !dense(&now.state)
            || now.state.first_sequence > first
            || now.state.last_sequence < end
        {
            return Err(self.conn.away("EVT changed during batch".into()));
        }
        Ok(steps)
    }

    async fn reader_state(
        &self,
        identity: &str,
        durable: &str,
        stream: &str,
    ) -> Result<Option<crate::ReaderState>> {
        super::check_reader(identity, durable, stream)?;
        let name = consumer_name(identity, durable);
        let Some(info) = self.conn.consumer_info(stream, &name).await? else {
            return Ok(None);
        };
        let created = hub_time(info.created).ok_or_else(|| {
            HubError::Invalid(format!("invalid creation time of {stream}/{name}"))
        })?;
        Ok(Some(crate::ReaderState {
            created,
            settled: info.ack_floor.stream_sequence,
            waiting: info.num_pending + info.num_ack_pending as u64,
        }))
    }

    /// Settled only at or below the consumer's acknowledgement floor: JetStream says no
    /// more of one message, so one settled above it reads as not settled yet.
    async fn settled(&self, identity: &str, durable: &str, place: &Place) -> Result<bool> {
        let stream = place.stream.as_str();
        if !is_sender(identity) || !is_token(durable) || !is_token(stream) {
            let why = format!("{identity:?}, {durable:?} on {stream:?} is not a consumer");
            return Err(HubError::Invalid(why));
        }
        let name = consumer_name(identity, durable);
        let info = self.conn.consumer_info(stream, &name).await?;
        Ok(info.is_some_and(|i| i.ack_floor.stream_sequence >= place.seq))
    }

    async fn doc_get(&self, name: &str) -> Result<Option<Doc>> {
        let (unit, key) = check_doc(name)?;
        match self.entry(&bucket(unit), key, name).await? {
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
        // A deletion notification has no value or stream sequence to fetch.
        if revision == Revision(0) {
            return Ok(None);
        }
        let (conn, stream) = (&self.conn, format!("KV_{bucket}"));
        let what = format!("reading {name} at {revision}");
        // A canary grants STREAM.MSG.GET, not a consumer or DIRECT.GET by
        // sequence. The sequence belongs to the bucket, so check the key too.
        let canary = conn
            .reads
            .as_ref()
            .is_some_and(|r| r.contains(&format!("canary.{bucket}")));
        // A get by sequence is of any key. An identity that reads some keys only has a
        // reader of this one, from that sequence, in its place.
        if !canary && conn.check_read(&format!("doc.{unit}.>")).is_err() {
            let config = pull::Config {
                deliver_policy: DeliverPolicy::ByStartSequence {
                    start_sequence: revision.0,
                },
                filter_subject: format!("$KV.{bucket}.{key}"),
                ..Default::default()
            };
            let at_revision = |m: &jetstream::Message| {
                let i = m.info().ok().filter(|i| i.stream_sequence == revision.0)?;
                is_put(m.headers.as_ref())
                    .then(|| doc_of(name, &m.payload, revision.0, i.published))
            };
            if conn.doc_wait.is_some() {
                let first = self.filtered_once(&store, config, &what).await?;
                return first.as_ref().and_then(at_revision).transpose();
            }
            let mut backoff = conn.recovery.begin();
            let mut incomplete = 0;
            while incomplete <= REOPENS {
                let reader = backoff
                    .attempt(&conn.url, &what, conn.open(&stream, config.clone()))
                    .await?;
                let mut found = None;
                // The first that comes is the revision, or a later one where it is gone.
                let whole = self.read_to_end(&reader, &stream, &what, &mut backoff, |m| {
                    found = at_revision(m);
                    Ok(true)
                });
                match whole.await {
                    Ok(true) => return found.transpose(),
                    Ok(false) => incomplete += 1,
                    Err(e) => backoff.wait(&what, e).await?,
                }
            }
            return Err(conn.away(format!("{what}: no read of it was whole")));
        }
        // Not the store's own get by revision, which prints where the subject differs.
        let subject = format!("{API_PREFIX}.DIRECT.GET.{stream}");
        let got = conn.document(&subject, || async {
            match store.stream.direct_get(revision.0).await {
                Ok(m) => Ok(Some(m)),
                Err(e) if e.kind() == jetstream::stream::DirectGetErrorKind::NotFound => Ok(None),
                Err(e) => Err(conn.failed(&what, e)),
            }
        });
        let message = if canary {
            #[cfg(feature = "integration")]
            self.body_reads.fetch_add(1, Ordering::Relaxed);
            let subject = format!("{API_PREFIX}.STREAM.MSG.GET.{stream}");
            conn.document(&subject, || {
                self.raw_once(&store.stream, &stream, revision.0)
            })
            .await?
        } else {
            got.await?
        };
        match message {
            Some(m)
                if m.subject.as_str() == format!("$KV.{bucket}.{key}")
                    && is_put(Some(&m.headers)) =>
            {
                doc_of(name, &m.payload, m.sequence, m.time).map(Some)
            }
            _ => Ok(None),
        }
    }

    async fn doc_create(&self, name: &str, value: Value) -> Result<Revision> {
        self.write(name, DocWrite::Create(value)).await
    }

    async fn doc_create_new(&self, name: &str, value: Value) -> Result<Revision> {
        self.write(name, DocWrite::New(value)).await
    }

    async fn doc_update(&self, name: &str, value: Value, revision: Revision) -> Result<Revision> {
        self.write(name, DocWrite::Update(value, revision)).await
    }

    async fn doc_delete(&self, name: &str, revision: Revision) -> Result<()> {
        self.write(name, DocWrite::Delete(revision)).await.map(drop)
    }

    // STREAM.PURGE accepts a sequence and filter but no stream generation.
    // A replacement can reuse the sequence after any prior STREAM.INFO check.
    // Never send an unguarded purge to a live bucket (hgl-ai#7594).
    async fn doc_purge_before(&self, name: &str, _: Revision, _: crate::Time) -> Result<()> {
        check_doc(name)?;
        Err(HubError::Invalid(
            "JetStream cannot bind a purge to the bucket generation".into(),
        ))
    }

    async fn doc_watch(&self, name: &str) -> Result<Revisions> {
        self.watch_since(name, Moment::now()).await
    }

    async fn doc_watch_all(&self, prefix: &str) -> Result<Revisions> {
        self.watch_all_since(prefix, Moment::now()).await
    }

    async fn doc_hold(&self, prefix: &str) -> Result<Held> {
        let (unit, under) = check_under(prefix)?;
        Ok(Held::new(held::source(
            self.conn.clone(),
            unit,
            under,
            false,
        )))
    }

    async fn doc_hold_keys(&self, prefix: &str) -> Result<crate::HeldKeys> {
        let (unit, under) = check_under(prefix)?;
        Ok(crate::HeldKeys::new(held::source(
            self.conn.clone(),
            unit,
            under,
            true,
        )))
    }

    async fn doc_keys(&self, prefix: &str) -> Result<Vec<String>> {
        let query = direct::Prefix::new(prefix)?;
        // A batch brings each value too. A reader brings none, but the hub looks through
        // the bucket to make it, so a small place is asked for in one batch (hgl-ai#8090).
        let bytes = direct::names_bytes(&mut self.names_bytes.lock().unwrap());
        // Of this filter alone: the hub may refuse one reader of a bucket and not another.
        let (stream, filter) = (&query.stream, &query.filter);
        let readers = format!("{API_PREFIX}.CONSUMER.CREATE.{stream}.*.{filter}");
        let refused = self.fallback.lock().unwrap().contains(&readers);
        let beyond = match refused {
            true => direct::Beyond::Split,
            false => direct::Beyond::Leave(bytes),
        };
        let budget = self.key_listing_bytes;
        match self.direct_names(&query, beyond, budget).await {
            Ok(Some(keys)) => return Ok(keys),
            Ok(None) => {}
            Err(e) if refused || e == KeyListing::over() => return Err(e),
            // The batch only saves a reader: one that fails is no failed listing.
            Err(e) => tracing::warn!(%prefix, "listing documents from a reader: {e}"),
        }
        let denied = match self.consumer_keys(prefix, &query).await {
            Err(e @ HubError::Denied { .. }) => e,
            keys => return keys,
        };
        // An identity may have the direct reads of a bucket and no reader of it.
        let split = self
            .direct_names(&query, direct::Beyond::Split, budget)
            .await?;
        let keys = split.ok_or(denied)?;
        if self.fallback.lock().unwrap().insert(readers.clone()) {
            tracing::warn!(subject = %readers, "listing documents with their values: no reader");
        }
        Ok(keys)
    }

    async fn doc_keys_from(&self, prefix: &str, from: Option<&str>) -> Result<crate::KeyPart> {
        let query = direct::Prefix::new(prefix)?;
        let listing = || KeyListing::part(self.key_listing_bytes, from);
        self.consumer_listing(prefix, &query, listing).await
    }

    async fn doc_list(&self, prefix: &str, reads: usize) -> Result<Vec<Doc>> {
        let query = direct::Prefix::new(prefix)?;
        let decode = |name: &str, reply| {
            let m = StreamMessage::try_from(reply)
                .map_err(|e| self.conn.failed("reading a document", e))?;
            doc_of(name, &m.payload, m.sequence, m.time)
        };
        match self.direct(&query, decode).await? {
            Some(docs) => Ok(docs),
            None => super::read_list(self, self.consumer_keys(prefix, &query).await?, reads).await,
        }
    }

    async fn doc_rows<'a>(&'a self, prefix: &str, reads: usize) -> Result<DocRows<'a>> {
        let query = direct::Prefix::new(prefix)?;
        if let Some(rows) = self.direct_rows(prefix, &query, reads).await? {
            return Ok(rows);
        }
        let names = self.consumer_keys(prefix, &query).await?;
        Ok(super::read_rows(names, reads, move |name| async move {
            let (unit, key) = check_doc(&name)?;
            match self.entry(&bucket(unit), key, &name).await? {
                Some(e) if e.operation == kv::Operation::Put => {
                    Ok(row_of(&name, &e.value, e.revision, e.created))
                }
                _ => Err(super::moved(&name)),
            }
        }))
    }
}

impl NatsHub {
    /// On a reader from the current revision: a watch's push consumer cannot deliver to
    /// another account.
    ///
    /// `began` is from before the hub is first asked. A deletion since then can be one that the
    /// watch is to give, however long its making takes.
    async fn watch_since(&self, name: &str, began: Moment) -> Result<Revisions> {
        let (unit, key) = check_doc(name)?;
        let bucket = bucket(unit);
        // From a sequence, not the last revision: a reader made again before its first pull
        // starts where this one did, so no revision written meanwhile is passed over.
        // The bucket is asked first, and not its kept handle, which says what it was once.
        let stream = format!("KV_{bucket}");
        let line = connects(&self.conn);
        let info = self.conn.stream_info(&stream).await?;
        let current = self.entry(&bucket, key, name).await?;
        let absent = current
            .as_ref()
            .is_none_or(|entry| entry.operation != kv::Operation::Put);
        let start_sequence = match current {
            Some(e) if e.operation == kv::Operation::Put => e.revision,
            Some(e) => e.revision + 1,
            None => info.state.last_sequence + 1,
        };
        let config = pull::Config {
            deliver_policy: DeliverPolicy::ByStartSequence { start_sequence },
            filter_subject: format!("$KV.{bucket}.{key}"),
            ..Default::default()
        };
        let mut reader = self.reader(&stream, config).await?;
        reader.watched = Some((name.to_owned(), info.created, line));
        *reader.caught_up.lock().unwrap() = began;
        reader.last = Some(start_sequence - 1);
        reader.check_bucket().await?;
        Ok(super::watch_initial_absence(
            name,
            self.clock.now(),
            absent,
            revisions(reader, unit, &bucket),
        ))
    }

    /// As [`Self::watch_since`].
    async fn watch_all_since(&self, prefix: &str, began: Moment) -> Result<Revisions> {
        let (unit, under) = check_under(prefix)?;
        let bucket = bucket(unit);
        let stream = format!("KV_{bucket}");
        let line = connects(&self.conn);
        let info = self.conn.stream_info(&stream).await?;
        let config = pull::Config {
            deliver_policy: DeliverPolicy::LastPerSubject,
            filter_subject: format!("$KV.{bucket}.{under}>"),
            ..Default::default()
        };
        // The hub gives the last of each key in the order of the bucket, so a reader made
        // again goes on after the last that it gave, as with one document. Before the first,
        // that is where the hub put the new consumer: before the first value that it is to
        // give, or at the end of the bucket. The last of each key asked for once more would
        // pass over a revision written since (hgl-ai#4669).
        let mut reader = self.reader(&stream, config).await?;
        reader.watched = Some((prefix.to_owned(), info.created, line));
        *reader.caught_up.lock().unwrap() = began;
        reader.last = Some(reader.consumer.cached_info().delivered.stream_sequence);
        reader.check_bucket().await?;
        Ok(revisions(reader, unit, &bucket))
    }

    async fn consumer_keys(&self, prefix: &str, query: &direct::Prefix<'_>) -> Result<Vec<String>> {
        let listing = || KeyListing::new(self.key_listing_bytes);
        let all = self.consumer_listing(prefix, query, listing).await?;
        Ok(all.names)
    }

    async fn consumer_listing(
        &self,
        prefix: &str,
        query: &direct::Prefix<'_>,
        listing: impl Fn() -> KeyListing,
    ) -> Result<crate::KeyPart> {
        let (unit, keys) = (query.unit, query.keys);
        let config = pull::Config {
            deliver_policy: DeliverPolicy::LastPerSubject,
            filter_subject: query.filter.clone(),
            headers_only: true,
            ..Default::default()
        };
        let stream = query.stream.as_str();
        let stem = query.stem.as_str();
        let what = format!("listing {prefix}");
        let mut backoff = self.conn.recovery.begin();
        let mut incomplete = 0;
        while incomplete <= REOPENS {
            // Opening retries internally. Its failures and pauses count
            // against the missing batch, even if the open succeeds.
            let reader = backoff
                .scan_attempt(
                    &self.conn.url,
                    &what,
                    None,
                    self.conn.open(stream, config.clone()),
                )
                .await?;
            // A key can come again, as what was done to it since.
            let mut out = listing();
            let whole = self.read_to_end(&reader, stream, &what, &mut backoff, |m| {
                #[cfg(feature = "integration")]
                self.key_reads[0].fetch_add(1, Ordering::Relaxed);
                if !m.payload.is_empty() {
                    #[cfg(feature = "integration")]
                    self.key_reads[1].fetch_add(1, Ordering::Relaxed);
                    return Err(HubError::Invalid(format!("{what}: expected headers only")));
                }
                let key = m.subject.as_str().strip_prefix(stem).unwrap_or_default();
                if key.starts_with(keys) {
                    let name = format!("doc.{unit}.{key}");
                    out.update(name, is_put(m.headers.as_ref()))?;
                }
                Ok(false)
            });
            match whole.await {
                Ok(true) => return out.finish(),
                Ok(false) => incomplete += 1,
                Err(e) => backoff.wait(&what, e).await?,
            }
        }
        Err(self.conn.away(format!("{what}: no read of it was whole")))
    }
}

struct KeyListing {
    names: BTreeSet<String>,
    remaining: usize,
    /// Keep the first names that there is room for, and do not fail on more.
    in_parts: bool,
    from: Option<String>,
    /// The first name known to have no room, or right after it where it was deleted. None at
    /// or after this is retained.
    next: Option<String>,
    /// `next` is there and alone is over the budget, with nothing retained before it.
    too_large: bool,
}

impl KeyListing {
    fn new(bytes: usize) -> Self {
        Self {
            names: BTreeSet::new(),
            remaining: bytes,
            in_parts: false,
            from: None,
            next: None,
            too_large: false,
        }
    }

    fn part(bytes: usize, from: Option<&str>) -> Self {
        Self {
            in_parts: true,
            from: from.map(str::to_owned),
            ..Self::new(bytes)
        }
    }

    // Allow for the tree's nodes and spare slots as well as the output
    // vector while moving the names out of the tree.
    fn charge(capacity: usize) -> usize {
        capacity + 4 * size_of::<String>()
    }

    /// What is left of `bytes` once `name` is kept too.
    fn spend(bytes: usize, name: &String) -> Result<usize> {
        bytes
            .checked_sub(Self::charge(name.capacity()))
            .ok_or_else(Self::over)
    }

    fn over() -> HubError {
        HubError::Invalid("document key listing exceeds memory limit".into())
    }

    fn update(&mut self, name: String, put: bool) -> Result<()> {
        if !put {
            if let Some(old) = self.names.take(&name) {
                self.remaining += Self::charge(old.capacity());
            } else if self.next.as_ref() == Some(&name) {
                // The next part begins after it, so that it is not asked for again. Written
                // once more, it is in range and is judged anew.
                self.next = Some(name + "\0");
                self.too_large = false;
            }
        } else if self.in_range(&name) && !self.names.contains(&name) {
            let charge = Self::charge(name.capacity());
            while self.remaining < charge {
                if !self.in_parts {
                    return Err(Self::over());
                }
                // The last name makes room, whatever the order in which the hub gives them.
                if self.names.last().is_none_or(|last| *last < name) {
                    self.too_large = self.names.is_empty();
                    self.next = Some(name);
                    return Ok(());
                }
                let last = self.names.pop_last().expect("there is a last name");
                self.remaining += Self::charge(last.capacity());
                self.next = Some(last);
                self.too_large = false;
            }
            self.remaining -= charge;
            self.names.insert(name);
        }
        Ok(())
    }

    /// Fails where the first name in range alone is over the budget: no part can have it.
    fn finish(self) -> Result<crate::KeyPart> {
        if self.names.is_empty() && self.too_large {
            return Err(Self::over());
        }
        Ok(crate::KeyPart {
            names: self.names.into_iter().collect(),
            next: self.next,
        })
    }

    fn in_range(&self, name: &str) -> bool {
        self.from.as_deref().is_none_or(|from| name >= from)
            && self.next.as_deref().is_none_or(|next| name < next)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::FutureExt;

    #[test]
    fn key_budget_tracks_only_retained_names() {
        let name = String::from("doc.state.event.1");
        let mut keys = KeyListing::new(KeyListing::charge(name.capacity()));
        keys.update(name.clone(), true).unwrap();
        keys.update(name.clone(), true).unwrap();
        assert!(keys.update("doc.state.event.2".into(), true).is_err());
        keys.update(name.clone(), false).unwrap();
        keys.update(name, true).unwrap();
        assert_eq!(keys.remaining, 0);
    }

    #[test]
    fn a_listing_over_its_budget_gives_each_key_once_in_parts() {
        let name = |i: usize| format!("doc.state.event.{i}");
        let budget = 2 * KeyListing::charge(name(0).capacity());
        // In whatever order the hub gives them.
        for order in [[0, 1, 2, 3, 4], [4, 3, 2, 1, 0], [2, 4, 0, 3, 1]] {
            let (mut parts, mut from) = (Vec::new(), None::<String>);
            loop {
                let mut part = KeyListing::part(budget, from.as_deref());
                for i in order {
                    part.update(name(i), true).unwrap();
                }
                parts.push(part.names.into_iter().collect::<Vec<_>>());
                from = part.next;
                if from.is_none() {
                    break;
                }
            }
            let all = [
                vec![name(0), name(1)],
                vec![name(2), name(3)],
                vec![name(4)],
            ];
            assert_eq!(parts, all, "{order:?}");
        }
    }

    #[test]
    fn a_part_whose_keys_were_deleted_still_says_where_the_next_begins() {
        let (a, b) = (String::from("doc.state.a"), String::from("doc.state.b"));
        let budget = KeyListing::charge(a.capacity());
        let mut part = KeyListing::part(budget, None);
        part.update(a.clone(), true).unwrap();
        part.update(b.clone(), true).unwrap();
        part.update(a.clone(), false).unwrap();
        let part = part.finish().unwrap();
        assert!(part.names.is_empty());
        assert_eq!(part.next, Some(b));
    }

    #[test]
    fn a_name_over_the_budget_fails_only_the_part_that_it_begins() {
        let [a, b, z] = ["doc.state.a", "doc.state.b", "doc.state.zzzzzz"].map(String::from);
        let budget = 2 * KeyListing::charge(a.capacity());
        let large = "z".repeat(budget);
        let z = z + &large;
        for order in [[&a, &b, &z], [&z, &b, &a], [&b, &z, &a], [&z, &a, &b]] {
            let read = |from: Option<&str>| {
                let mut part = KeyListing::part(budget, from);
                for name in order {
                    part.update(name.clone(), true).unwrap();
                }
                part
            };
            let first = read(None).finish().unwrap();
            assert_eq!(first.names, [a.clone(), b.clone()]);
            assert_eq!(first.next.as_ref(), Some(&z));
            assert!(matches!(read(Some(&z)).finish(), Err(HubError::Invalid(_))));
            // It went before the end of the read: the next part begins after it.
            let mut gone = read(Some(&z));
            gone.update(z.clone(), false).unwrap();
            let gone = gone.finish().unwrap();
            assert!(gone.names.is_empty());
            assert!(gone.next.unwrap() > z);
            // It went and came back.
            let mut back = read(Some(&z));
            for put in [false, true, false, true] {
                back.update(z.clone(), put).unwrap();
            }
            assert!(matches!(back.finish(), Err(HubError::Invalid(_))));
            let mut back = read(None);
            back.update(z.clone(), false).unwrap();
            back.update(z.clone(), true).unwrap();
            let back = back.finish().unwrap();
            assert_eq!((back.names, back.next), (first.names, first.next));
        }
    }

    #[test]
    fn names_of_unequal_size_make_the_same_part_in_any_order() {
        let [a, b, c] = ["doc.state.a", "doc.state.bbbbbbbb", "doc.state.c"].map(String::from);
        // Room for the first and the last, and not for the first two.
        let budget = 2 * KeyListing::charge(a.capacity());
        for order in [
            [&a, &b, &c],
            [&a, &c, &b],
            [&b, &a, &c],
            [&b, &c, &a],
            [&c, &a, &b],
            [&c, &b, &a],
        ] {
            let mut part = KeyListing::part(budget, None);
            for name in order {
                part.update(name.clone(), true).unwrap();
            }
            let part = part.finish().unwrap();
            assert_eq!((part.names, part.next), (vec![a.clone()], Some(b.clone())));
        }
    }

    #[cfg(feature = "integration")]
    #[tokio::test]
    async fn a_rejected_page_is_read_in_smaller_pulls_on_the_same_consumer() {
        use crate::testing::layout::{LaidOut, Layout};
        let layout = Layout::read(&crate::testing::data::contracts()).unwrap();
        let server = LaidOut::start(&layout, &["state"]).await;
        let hub = server
            .connect("state", Arc::new(crate::ScriptedClock::at_epoch()))
            .await
            .unwrap();
        let query = direct::Prefix::new("doc.state.rows.").unwrap();
        for i in 0..7 {
            hub.doc_create(&format!("doc.state.rows.{i}"), serde_json::json!(i))
                .await
                .unwrap();
        }
        let config = pull::Config {
            deliver_policy: DeliverPolicy::LastPerSubject,
            filter_subject: query.filter,
            headers_only: true,
            max_batch: 2,
            ..Default::default()
        };
        let reader = hub.conn.open(&query.stream, config).await.unwrap();
        let mut count = 0;
        let mut backoff = hub.conn.recovery.begin();
        let whole = hub
            .read_to_end(&reader, &query.stream, "listing rows", &mut backoff, |m| {
                assert!(m.payload.is_empty());
                count += 1;
                Ok(false)
            })
            .await
            .unwrap();
        assert!(whole);
        assert_eq!(count, 7);
    }

    /// Read `due` where the hub gives in turn `pulls`, each so many messages and how many
    /// are left then, and nothing after them: what came, whether it is whole, and in how
    /// many pulls.
    fn read(due: u64, pulls: &[(u64, u64)]) -> (u64, bool, usize) {
        let (mut read, mut hub, mut asked) = (Batches::new(due), pulls.iter(), 0);
        while let Some(count) = read.next() {
            asked += 1;
            let (gives, left) = hub.next().copied().unwrap_or((0, 0));
            assert!(gives <= count as u64);
            for n in (0..gives).rev() {
                assert!(read.given(read.seen + 1, left + n));
            }
            read.pulled();
        }
        (read.seen, read.whole(), asked)
    }

    #[test]
    fn a_pull_that_ends_early_is_not_the_end_of_the_read() {
        assert_eq!(read(0, &[]), (0, true, 0));
        assert_eq!(read(600, &[(256, 344), (256, 88), (88, 0)]), (600, true, 3));
        assert_eq!(
            read(600, &[(256, 344), (3, 341), (256, 85), (85, 0)]),
            (600, true, 4)
        );
        // Two keys were written again before the one that stays.
        assert_eq!(read(3, &[(0, 0), (0, 0), (1, 0)]), (1, true, 3));
    }

    #[test]
    fn a_read_goes_on_past_what_was_due_until_none_is_left() {
        // The first came twice, and the second is still to come.
        assert_eq!(read(2, &[(2, 1), (1, 0)]), (3, true, 2));
        // It is written as fast as it is read.
        let (_, whole, asked) = read(2, &[(2, 2); 9]);
        assert_eq!((whole, asked), (false, 4));
    }

    #[test]
    fn a_read_whose_last_message_did_not_come_is_not_whole() {
        assert_eq!(read(2, &[(1, 1)]), (1, false, 5));
        assert_eq!(read(600, &[]), (0, false, 4));
    }

    #[test]
    fn a_message_that_did_not_come_shows_in_the_next_number() {
        let mut read = Batches::new(3);
        assert!(read.given(1, 2));
        assert!(!read.given(3, 0));
    }

    #[test]
    fn expiring_one_header_does_not_visit_the_whole_index() {
        let mut ids = Ids::default();
        for (seq, id) in [(1, "a"), (2, "b"), (3, "a"), (4, "c"), (5, "d")] {
            ids.add(Some(id), seq);
        }
        ids.drop_below(2);
        assert_eq!(ids.first("a"), Some(3));
        // The expired entry and at most the first survivor.
        assert!(ids.expiry_visits <= 2, "visited {}", ids.expiry_visits);
    }

    #[test]
    fn an_id_is_kept_while_the_stream_may_have_a_message_of_it() {
        let mut ids = Ids::default();
        for (seq, id) in [(1, "a"), (2, "b"), (3, "a"), (4, "c")] {
            ids.add(Some(id), seq);
        }
        ids.add(None, 5);
        assert_eq!((ids.first("a"), ids.through), (Some(1), 5));
        ids.drop_below(3);
        assert_eq!(ids.first("b"), None);
        assert_eq!((ids.first("a"), ids.first("c")), (Some(3), Some(4)));
        assert!(ids.next.is_empty());
        ids.drop_below(6);
        assert!(ids.places.is_empty());
        assert_eq!(ids.through, 5);
    }

    #[test]
    fn a_copy_expires_before_its_header_on_a_cold_or_resumed_read() {
        for resumed in [false, true] {
            let mut ids = Ids::default();
            if resumed {
                ids.add(Some("base"), 1);
                let bytes = serde_json::to_vec(&ids).unwrap();
                ids = serde_json::from_slice(&bytes).unwrap();
            }
            ids.drop_below(1);
            // INFO includes the first copy, still outside the index.
            let last = ids.through + 1;
            let lookup = Lookup::new("copy", last, &ids);
            assert_eq!(ids.first("copy"), None);

            // Append its duplicate and expire the original before opening
            // the reader. Its first header is already beyond the bound.
            let tail = last + 1;
            assert!(ids.header(last, tail, 10, Some("copy")));
            assert_eq!(ids.through, last);
            assert_eq!(ids.first("copy"), None);
            assert!(!lookup.retry_miss(&ids, last));
            assert!(lookup.retry_miss(&ids, tail));

            if !resumed {
                ids.drop_below(tail);
            }
            let ordinary = Lookup::new("missing", tail, &ids);
            assert!(ids.header(tail, tail, 10, Some("copy")));
            assert_eq!(ids.first("copy"), Some(tail));
            assert!(!ordinary.retry_miss(&ids, tail + 1));
        }
    }

    #[tokio::test]
    async fn a_copy_appended_before_expiry_is_in_the_next_bounded_read() {
        let mut ids = Ids::default();
        ids.add(Some("copy"), 1);
        let mut stream = vec![Some("copy")];
        let mut lookup = Lookup::new("copy", ids.through, &ids);
        let read = |seq| {
            assert_eq!(seq, 1);
            stream.push(Some("copy"));
            stream[0] = None;
            std::future::ready(Ok(stream[0]))
        };
        assert_eq!(lookup.retained(&mut ids, read).await.unwrap(), None);
        let tail = stream.len() as u64;
        assert!(lookup.retry_miss(&ids, tail));
        assert!(!Lookup::new("missing", 1, &ids).retry_miss(&ids, tail));
        ids.drop_below(2);
        ids.add(stream[1], tail);
        let read = |seq| std::future::ready(Ok(stream[seq as usize - 1]));
        let mut next = Lookup::new("copy", tail, &ids);
        assert_eq!(next.retained(&mut ids, read).await.unwrap(), Some("copy"));
    }

    #[tokio::test]
    async fn deleted_interior_copies_do_not_exhaust_reopens() {
        let mut ids = Ids::default();
        ids.add(Some("other"), 1);
        for seq in 2..=6 {
            ids.add(Some("copy"), seq);
        }
        let bytes = serde_json::to_vec(&ids).unwrap();
        let mut saved: Ids = serde_json::from_slice(&bytes).unwrap();
        let read = |seq: u64| std::future::ready(Ok((seq == 6).then_some(seq)));
        assert_eq!(
            Lookup::new("copy", 6, &saved)
                .retained(&mut saved, read)
                .await
                .unwrap(),
            Some(6)
        );
        assert_eq!(saved.first("copy"), Some(6));
        assert_eq!(saved.first("other"), Some(1));
    }

    #[test]
    fn a_deleted_copy_exposes_the_next_even_after_more_headers_arrive() {
        let mut ids = Ids::default();
        ids.add(Some("other"), 1);
        ids.add(Some("a"), 2);
        assert_eq!(ids.first("a"), Some(2));
        ids.add(Some("a"), 3);
        ids.add(Some("a"), 4);
        let bytes = serde_json::to_vec(&ids).unwrap();
        let mut ids: Ids = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(ids.first("a"), Some(2));
        ids.lost_first("a", 2);
        assert_eq!(ids.first("a"), Some(3));
        assert_eq!(ids.first("other"), Some(1));
        ids.drop_below(4);
        assert_eq!(ids.first("a"), Some(4));
        ids.lost_first("a", 4);
        assert_eq!(ids.first("a"), None);
        assert_eq!(ids.through, 4);
    }

    #[cfg(feature = "integration")]
    #[tokio::test]
    async fn a_watch_skips_a_raw_kv_delete_but_reports_a_document_purge() {
        use crate::testing::layout::{LaidOut, Layout};
        let layout = Layout::read(&crate::testing::data::contracts()).unwrap();
        let server = LaidOut::start(&layout, &["state"]).await;
        let hub = server
            .connect("state", Arc::new(crate::ScriptedClock::at_epoch()))
            .await
            .unwrap();
        let store = server.admin().get_key_value(bucket("state")).await.unwrap();
        let name = "doc.state.row";
        let first = hub.doc_create(name, Value::from(1)).await.unwrap();
        let mut watch = hub.doc_watch(name).await.unwrap();
        assert_eq!(watch.next().await.unwrap().unwrap().revision, first);
        store.delete("row").await.unwrap();
        let restored = hub.doc_create(name, Value::from(1)).await.unwrap();
        assert_eq!(watch.next().await.unwrap().unwrap().revision, restored);
        hub.doc_delete(name, restored).await.unwrap();
        assert!(watch.next().await.unwrap().unwrap().is_deleted());
    }

    /// What an administrator does to a bucket by hand is seen too: a raw delete, a document
    /// that is not JSON, which is an error until it is mended, and a message taken out.
    #[cfg(feature = "integration")]
    #[tokio::test]
    async fn a_held_set_follows_what_is_done_by_hand() {
        use crate::testing::layout::{LaidOut, Layout};
        let layout = Layout::read(&crate::testing::data::contracts()).unwrap();
        let mut server = LaidOut::start(&layout, &["state"]).await;
        let hub = server
            .connect("state", Arc::new(crate::ScriptedClock::at_epoch()))
            .await
            .unwrap();
        let store = server.admin().get_key_value(bucket("state")).await.unwrap();
        let held = hub.doc_hold("doc.state.by.").await.unwrap();
        let names = async || {
            let docs = held.newest().await?;
            Ok::<_, HubError>(docs.keys().cloned().collect::<Vec<_>>())
        };
        for name in ["doc.state.by.a", "doc.state.by.b"] {
            hub.doc_create(name, Value::from(1)).await.unwrap();
        }
        assert_eq!(names().await.unwrap(), ["doc.state.by.a", "doc.state.by.b"]);
        store.delete("by.a").await.unwrap();
        assert_eq!(names().await.unwrap(), ["doc.state.by.b"]);

        store.put("by.a", "{".into()).await.unwrap();
        for _ in 0..2 {
            assert!(matches!(names().await, Err(HubError::Invalid(_))));
        }
        store.put("by.a", "1".into()).await.unwrap();
        assert_eq!(names().await.unwrap(), ["doc.state.by.a", "doc.state.by.b"]);

        // With no marker: the last one written, or an earlier one, with nothing written
        // since or with something.
        let stream = server.admin().get_stream("KV_doc_state").await.unwrap();
        let purge = async |key: &str| {
            let filter = format!("$KV.doc_state.by.{key}");
            stream.purge().filter(filter).await.unwrap();
        };
        purge("a").await;
        assert_eq!(names().await.unwrap(), ["doc.state.by.b"]);
        for key in ["c", "d", "e"] {
            store.put(format!("by.{key}"), "1".into()).await.unwrap();
        }
        assert_eq!(names().await.unwrap().len(), 4);
        purge("b").await;
        let left = ["doc.state.by.c", "doc.state.by.d", "doc.state.by.e"];
        assert_eq!(names().await.unwrap(), left);
        purge("c").await;
        store.put("by.e", "2".into()).await.unwrap();
        assert_eq!(names().await.unwrap(), left[1..]);
        store.put("by.d", "{".into()).await.unwrap();
        store.put("by.e", "3".into()).await.unwrap();
        assert!(matches!(names().await, Err(HubError::Invalid(_))));
        purge("d").await;
        store.put("other", "1".into()).await.unwrap();
        assert_eq!(names().await.unwrap(), left[2..]);

        // The same anchor after a restart lets the copy go on.
        let was = held.newest().await.unwrap();
        assert!(Arc::ptr_eq(&was, &held.newest().await.unwrap()));
        server.while_stopped(|_| ()).await;
        let is = held.newest().await.unwrap();
        assert_eq!(was, is);
        assert!(Arc::ptr_eq(&was[left[2]], &is[left[2]]));
    }

    #[cfg(feature = "integration")]
    #[tokio::test]
    async fn repeated_named_create_binds_the_same_ephemeral_reader() {
        use crate::testing::layout::{LaidOut, Layout};
        let layout = Layout::read(&crate::testing::data::contracts()).unwrap();
        let server = LaidOut::start(&layout, &["state"]).await;
        let hub = server
            .connect("state", Arc::new(crate::ScriptedClock::at_epoch()))
            .await
            .unwrap();
        let stream = "KV_doc_state";
        let name = crate::hub::new_id();
        let config = pull::Config {
            name: Some(name.clone()),
            filter_subject: "$KV.doc_state.by.>".into(),
            deliver_policy: DeliverPolicy::LastPerSubject,
            ack_policy: AckPolicy::None,
            inactive_threshold: READER_IDLE,
            memory_storage: true,
            ..Default::default()
        };
        let subject = format!(
            "{API_PREFIX}.CONSUMER.CREATE.{stream}.{name}.{}",
            config.filter_subject
        );
        let create = || async {
            hub.conn
                .create(&mut Opening::default(), stream, &subject, &config, "")
                .await
        };
        let first = create().await.unwrap();
        let second = create().await.unwrap();
        assert_eq!(second.cached_info().name, name);
        assert_eq!(first.cached_info().created, second.cached_info().created);
        let admin = server.admin().get_stream(stream).await.unwrap();
        assert_eq!(admin.cached_info().state.consumer_count, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_connection_waits_for_an_answer_as_long_as_it_was_told() {
        for (wait, write, read) in [(None, 5, 10), (Some(Duration::from_secs(60)), 60, 60)] {
            // Nothing listens there, so nothing answers.
            let options = async_nats::ConnectOptions::new().retry_on_initial_connect();
            let client = waiting(options, wait).connect("127.0.0.1:1").await.unwrap();
            let started = tokio::time::Instant::now();
            let sent = context(&client, wait)
                .publish("a", "1".into())
                .await
                .unwrap();
            assert!(is_unreachable(&sent.await.unwrap_err()));
            assert_eq!(started.elapsed().as_secs(), write);
            let started = tokio::time::Instant::now();
            client.request("a", "1".into()).await.unwrap_err();
            assert_eq!(started.elapsed().as_secs(), read);
        }
    }

    async fn silent_conn(wait: Option<Duration>) -> Conn {
        let client = waiting(
            async_nats::ConnectOptions::new().retry_on_initial_connect(),
            wait,
        )
        .connect("127.0.0.1:1")
        .await
        .unwrap();
        let setting = Every::new(None, "create_for", 6, 600);
        Conn {
            recovery: Recovery::read(None),
            doc_wait: wait,
            js: context(&client, None),
            client,
            create_for: Mutex::new(setting),
            identity: "reader".into(),
            url: "hub".into(),
            denials: Arc::default(),
            reads: None,
            writes_notes: false,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn each_consumer_page_gets_its_own_reply_timeout() {
        let conn = silent_conn(Some(Duration::from_secs(60))).await;
        for lose_second in [false, true] {
            let mut offsets = Vec::new();
            let start = tokio::time::Instant::now();
            let listed = conn
                .consumer_pages("list", |offset| {
                    offsets.push(offset);
                    let lose = lose_second && offsets.len() == 2;
                    async move {
                        if lose {
                            std::future::pending::<()>().await;
                        }
                        tokio::time::advance(Duration::from_secs(4)).await;
                        Ok(ConsumerPage {
                            total: 3,
                            consumers: Some(vec![offset]),
                        })
                    }
                })
                .await
                .unwrap();
            assert_eq!(listed, [0, 1, 2]);
            if lose_second {
                assert_eq!(offsets, [0, 1, 1, 2]);
                assert_eq!(start.elapsed(), Duration::from_secs(23));
            } else {
                assert_eq!(offsets, [0, 1, 2]);
                assert_eq!(start.elapsed(), Duration::from_secs(12));
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_custom_document_wait_leaves_replay_to_the_caller() {
        for wait in [Some(Duration::from_secs(60)), None] {
            let conn = silent_conn(wait).await;
            let mut calls = 0;
            let result = conn
                .document("doc", || {
                    calls += 1;
                    std::future::ready(if calls == 1 { Err(away()) } else { Ok(()) })
                })
                .await;
            if wait.is_some() {
                assert_eq!(result, Err(away()));
                assert_eq!(calls, 1);
            } else {
                assert_eq!(result, Ok(()));
                assert_eq!(calls, 2);
            }
        }
    }

    #[test]
    fn a_lost_write_landed_only_where_the_document_has_it() {
        let (r7, r8) = (Revision(7), Revision(8));
        let conflict = || HubError::Conflict {
            key: "doc.u.k".into(),
            expected: 7,
        };
        for (live, want) in [
            (Some((r8, Some("ours"))), Some(r8)),
            (Some((r8, Some("theirs"))), None),
            (Some((r8, None)), None),
            (Some((r7, Some("ours"))), None),
            (None, None),
        ] {
            assert_eq!(landed(live, r7, "ours"), want, "{live:?}");
            let resolved = resolve_readback("doc.u.k", 1, 1, live, r7, "ours", conflict());
            assert_eq!(resolved, want.ok_or_else(conflict), "{live:?}");
            // A reconnect during readback must be Invalid even for a nonmatching entry.
            let reconnected = resolve_readback("doc.u.k", 1, 2, live, r7, "ours", conflict());
            assert!(
                matches!(reconnected, Err(HubError::Invalid(_))),
                "{live:?}: {reconnected:?}"
            );
        }
    }

    #[test]
    fn doc_put_header_bytes_matches_wire_headers() {
        let id = crate::hub::new_id();
        for rev in [0, 1, 9, 10, 999, u64::MAX] {
            let cas = format!("NATS/1.0\r\nNats-Expected-Last-Subject-Sequence: {rev}\r\n\r\n");
            let both = format!(
                "NATS/1.0\r\nNats-Expected-Last-Subject-Sequence: {rev}\r\nNats-Msg-Id: {id}\r\n\r\n"
            );
            assert_eq!(doc_put_header_bytes(rev, None), cas.len(), "{rev}");
            assert_eq!(doc_put_header_bytes(rev, Some(&id)), both.len(), "{rev}");
            assert_eq!(both.len() - cas.len(), 47, "{rev}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_document_wait_can_exceed_the_outage_limit() {
        let wait = Duration::from_secs(90);
        let conn = silent_conn(Some(wait)).await;
        let start = tokio::time::Instant::now();
        let result = conn
            .document("doc", std::future::pending::<Result<()>>)
            .await;
        assert!(matches!(result, Err(HubError::Unreachable { .. })));
        assert_eq!(start.elapsed(), wait);
    }

    #[tokio::test(start_paused = true)]
    async fn strict_and_ordinary_open_stop_after_three_timeout_retries() {
        let conn = silent_conn(None).await;
        for stream in [EVENTS, NOTES] {
            let config = pull::Config {
                durable_name: Some("reader".into()),
                max_ack_pending: 1,
                ..Default::default()
            };
            let mut opening = Opening::default();
            let result = conn.open_with(&mut opening, stream, config).await;
            assert!(matches!(result, Err(HubError::Unreachable { .. })));
            assert_eq!(opening.timeouts, 4);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn creation_has_a_live_deadline_and_bounded_jittered_retries() {
        let dir = crate::testing::hub_process::OwnedDir::new("kit-create").unwrap();
        let file = dir.path().join("host.toml");
        let mut setting = create_setting(Some(file.clone()));
        assert_eq!(create_wait(&mut setting), Duration::from_secs(60));
        for (text, secs) in [("12s", 12), ("5s", 12), ("601s", 12)] {
            std::fs::write(&file, format!("[kit]\ncreate_for = \"{text}\"\n")).unwrap();
            assert_eq!(create_wait(&mut setting), Duration::from_secs(secs));
        }
        let mut starts = Vec::new();
        let result = retry_create(
            &mut Opening::default(),
            "reader",
            Duration::from_secs(60),
            || create_attempt(&mut setting, Duration::from_secs(60)),
            || {
                starts.push(tokio::time::Instant::now());
                std::future::pending::<std::result::Result<(), ConsumerError>>()
            },
        )
        .await;
        assert_eq!(result.unwrap_err().kind(), ConsumerErrorKind::TimedOut);
        assert_eq!(starts.len(), 4);
        for (pair, base) in starts.windows(2).zip([500, 1000, 2000]) {
            let elapsed = (pair[1] - pair[0]).as_millis();
            assert!((12000 + base..12000 + 2 * base).contains(&elapsed));
        }
        assert_eq!(starts[3].elapsed(), Duration::from_secs(12));
    }

    /// A pull that gives on may take longer than the wait for one message (hgl-ai#8090).
    #[tokio::test(start_paused = true)]
    async fn a_slow_pull_is_read_on_and_a_stalled_one_is_late() {
        let error = || HubError::Invalid("late".into());
        let late = |_| error();
        let pause = CONNECT_TIMEOUT - Duration::from_secs(1);
        let slow = || {
            futures::stream::iter(0..4).then(move |n| async move {
                tokio::time::advance(pause).await;
                Ok(n)
            })
        };
        let started = tokio::time::Instant::now();
        let mut seen = Vec::new();
        let mut visit = |n| {
            seen.push(n);
            Ok(n == 9)
        };
        let whole = visit_batch(async { Ok(slow()) }, &mut visit, late).await;
        assert_eq!(whole, Ok(()));
        assert_eq!(started.elapsed(), pause * 4);

        let started = tokio::time::Instant::now();
        let stalled = slow().chain(futures::stream::pending());
        let result = visit_batch(async { Ok(stalled) }, &mut visit, late).await;
        assert_eq!(result, Err(error()));
        assert_eq!(started.elapsed(), pause * 4 + CONNECT_TIMEOUT);
        assert_eq!(seen, [0, 1, 2, 3, 0, 1, 2, 3]);

        // Nor does a pull that never begins hold the read.
        let started = tokio::time::Instant::now();
        let never = std::future::pending::<Result<BoxStream<Result<u32>>>>();
        assert_eq!(visit_batch(never, |_| Ok(false), late).await, Err(error()));
        assert_eq!(started.elapsed(), CONNECT_TIMEOUT);
    }

    #[test]
    fn a_bad_bound_of_a_listing_keeps_the_last_good_one() {
        let dir = crate::testing::hub_process::OwnedDir::new("kit-names").unwrap();
        let file = dir.path().join("host.toml");
        let mut setting = direct::names_setting(Some(file.clone()));
        assert_eq!(direct::names_bytes(&mut setting), 4 * 1024 * 1024);
        for (text, bytes) in [("2000", 2000), ("0", 2000), ("4194305", 2000), ("1", 1)] {
            std::fs::write(&file, format!("[kit]\nnames_bytes = {text}\n")).unwrap();
            assert_eq!(direct::names_bytes(&mut setting), bytes, "{text}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn opening_can_retry_one_lost_create_within_the_outage_budget() {
        for secs in [1, 7, 60] {
            let mut setting = create_setting(None);
            let mut policy = Recovery::read(None);
            policy.limit = Duration::from_secs(secs);
            let mut calls = 0;
            let mut opening = Opening::default();
            let create = retry_create(
                &mut opening,
                "reader",
                policy.limit,
                || create_attempt(&mut setting, policy.limit),
                || {
                    calls += 1;
                    let lost = calls == 1;
                    async move {
                        if lost {
                            std::future::pending::<()>().await;
                        }
                        Ok(())
                    }
                },
            );
            policy
                .begin()
                .attempt("fake", "opening reader", async {
                    create.await.unwrap();
                    Ok(())
                })
                .await
                .unwrap();
            assert_eq!(calls, 2);
        }
    }

    #[test]
    fn pull_for_is_read_again_and_a_bad_value_keeps_the_last_good_one() {
        let dir = crate::testing::hub_process::OwnedDir::new("kit-pull").unwrap();
        let file = dir.path().join("host.toml");
        let mut pull_for = PullFor::new(Some(file.clone()), settings::Timing::default());
        assert_eq!(pull_for.now(), Duration::from_secs(PULL_FOR));
        for (text, secs) in [("1s", 1), ("0s", 1), ("31s", 1), ("30s", 30)] {
            std::fs::write(&file, format!("[kit]\npull_for = \"{text}\"\n")).unwrap();
            assert_eq!(pull_for.now(), Duration::from_secs(secs), "{text}");
        }
    }

    /// What the hub gives a reader as it stops is there for the next one once the return is
    /// done: the hub answers a pull that does not wait. One case for each way that it was
    /// lost until [`ACK_WAIT`] was over (hgl-ai#4165).
    #[cfg(feature = "integration")]
    #[tokio::test]
    async fn a_reader_that_stops_gives_back_what_it_did_not_read() {
        use crate::testing::layout::{LaidOut, Layout};
        #[derive(Debug, Clone, Copy, PartialEq)]
        enum Case {
            /// Published to a reader that waits, which then stops.
            Given,
            /// Published once the reader has stopped, straight after it asked.
            Asked,
            /// Read by the reader, and dropped unsettled.
            Read,
        }
        let layout = Layout::read(&crate::testing::data::contracts()).unwrap();
        let server = LaidOut::start(&layout, &["state"]).await;
        let clock = Arc::new(crate::ScriptedClock::at_epoch());
        let hub = server.connect("state", clock).await.unwrap();
        let events = server.admin().get_stream(EVENTS).await.unwrap();
        let one = async |case: Case, n: usize| {
            let durable = format!("{case:?}-{n}").to_lowercase();
            let subject = format!("evt.state.{durable}");
            let publish = async || {
                let draft = Draft::new(subject.clone(), serde_json::json!({}));
                hub.publish(draft).await.unwrap().place
            };
            let mut reader = hub
                .consume(&durable, std::slice::from_ref(&subject))
                .await
                .unwrap();
            let returns = returns::Returns::new();
            // Asks, and has no answer yet.
            let ask = async |reader: &mut Deliveries| {
                assert!(futures::poll!(reader.next()).is_pending());
            };
            let place = match case {
                Case::Given => {
                    ask(&mut reader).await;
                    let place = publish().await;
                    returns.of(async { drop(reader) }).await;
                    place
                }
                Case::Asked => {
                    ask(&mut reader).await;
                    returns.of(async { drop(reader) }).await;
                    publish().await
                }
                Case::Read => {
                    let place = publish().await;
                    let read = reader.next().await.unwrap().unwrap();
                    assert_eq!(read.place(), &place);
                    returns.of(async { drop((read, reader)) }).await;
                    place
                }
            };
            returns.done().await;
            let name = consumer_name("state", &durable);
            let next: PullConsumer = events.get_consumer(&name).await.unwrap();
            let mut now = next.fetch().max_messages(1).messages().await.unwrap();
            let got = now.next().await;
            let got = got.unwrap_or_else(|| panic!("{case:?} {n}: held back"));
            assert_eq!(place_of(&got.unwrap()).unwrap().0, place, "{case:?} {n}");
        };
        let all = [Case::Given, Case::Asked, Case::Read]
            .into_iter()
            .flat_map(|case| (0..8).map(move |n| (case, n)));
        futures::future::join_all(all.map(|(case, n)| one(case, n))).await;
    }

    #[cfg(feature = "integration")]
    #[tokio::test]
    async fn a_matching_event_filter_still_requires_payloads_and_serial_acknowledgements() {
        use crate::testing::layout::{LaidOut, Layout};
        let layout = Layout::read(&crate::testing::data::contracts()).unwrap();
        let server = LaidOut::start(&layout, &["state"]).await;
        let hub = server
            .connect("state", Arc::new(crate::ScriptedClock::at_epoch()))
            .await
            .unwrap();
        let stream = server.admin().get_stream(EVENTS).await.unwrap();
        let filters = vec!["evt.state.a".into()];
        let mut headers = hub.durable("headers", filters.clone());
        headers.headers_only = true;
        stream.create_consumer(headers).await.unwrap();
        assert!(matches!(
            hub.consume("headers", &filters).await,
            Err(HubError::Invalid(_))
        ));

        let mut cumulative = hub.durable("cumulative", filters.clone());
        cumulative.ack_policy = AckPolicy::All;
        stream.create_consumer(cumulative).await.unwrap();
        assert!(matches!(
            hub.consume("cumulative", &filters).await,
            Err(HubError::Invalid(_))
        ));

        let mut parallel = hub.durable("parallel", filters.clone());
        parallel.max_ack_pending = 2;
        let before = stream.create_consumer(parallel).await.unwrap();
        drop(hub.consume("parallel", &filters).await.unwrap());
        let after = stream
            .consumer_info(&consumer_name("state", "parallel"))
            .await
            .unwrap();
        assert_eq!(after.created, before.cached_info().created);
        assert_eq!(after.config.max_ack_pending, 1);
    }

    #[cfg(feature = "integration")]
    async fn short_event_reader() -> (crate::testing::layout::LaidOut, NatsHub) {
        use crate::testing::layout::{LaidOut, Layout};
        let layout = Layout::read(&crate::testing::data::contracts()).unwrap();
        let server = LaidOut::start(&layout, &["state"]).await;
        let mut hub = server
            .connect("state", Arc::new(crate::ScriptedClock::at_epoch()))
            .await
            .unwrap();
        Arc::get_mut(&mut hub.conn).unwrap().recovery.serial_wait = Duration::from_secs(15);
        (server, hub)
    }

    #[cfg(feature = "integration")]
    #[tokio::test]
    async fn losing_a_timed_reader_during_binding_replays_retained_events() {
        let (server, hub) = short_event_reader().await;
        let subject = "evt.state.retained";
        let sent = hub
            .publish(Draft::new(subject, serde_json::json!({})))
            .await
            .unwrap();
        let admin = server.admin().get_stream(EVENTS).await.unwrap();
        let stream = hub.conn.stream(EVENTS).await.unwrap();
        let all = hub.durable("lost", vec![subject.into()]);
        let mut timed = all.clone();
        timed.deliver_policy = DeliverPolicy::ByStartTime {
            start_time: admin.cached_info().state.last_timestamp + time::Duration::seconds(1),
        };
        let mut reader = hub.reader(EVENTS, timed).await.unwrap();
        let name = all.durable_name.as_deref().unwrap();
        let inspected = admin.consumer_info(name).await.unwrap();
        assert_eq!(inspected.num_pending, 0);
        assert_eq!(inspected.config.ack_wait, hub.conn.recovery.serial_wait);
        admin.delete_consumer(name).await.unwrap();
        assert!(
            hub.conn
                .bind_event(&stream, inspected, &all)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            hub.conn
                .consumer_info(EVENTS, name)
                .await
                .unwrap()
                .is_none()
        );

        reader.reopen().await.unwrap();
        assert_eq!(
            reader.consumer.cached_info().config.deliver_policy,
            DeliverPolicy::All
        );
        let mut batch = reader
            .consumer
            .fetch()
            .max_messages(1)
            .messages()
            .await
            .unwrap();
        let replayed = batch.next().await.unwrap().unwrap();
        assert_eq!(place_of(&replayed).unwrap().0, sent.place);
        replayed.ack().await.unwrap();
    }

    #[cfg(feature = "integration")]
    #[tokio::test]
    async fn competing_event_openers_bind_the_same_start() {
        let (_server, hub) = short_event_reader().await;
        let wait = hub.conn.recovery.serial_wait;
        let all = hub.durable("race", vec!["evt.state.a".into()]);
        let mut timed = all.clone();
        timed.deliver_policy = DeliverPolicy::ByStartTime {
            start_time: time::OffsetDateTime::UNIX_EPOCH,
        };
        let (a, b) = tokio::join!(
            hub.conn.open(EVENTS, all.clone()),
            hub.conn.open(EVENTS, timed)
        );
        let a = a.unwrap();
        let b = b.unwrap();
        let winner = a.cached_info();
        assert_eq!(winner.config.ack_wait, wait);
        assert_eq!(b.cached_info().config.ack_wait, wait);
        assert_eq!(winner.created, b.cached_info().created);
        assert_eq!(
            winner.config.deliver_policy,
            b.cached_info().config.deliver_policy
        );
        let mut changed = all;
        changed.filter_subjects.push("evt.state.b".into());
        let later = hub.conn.open(EVENTS, changed.clone()).await.unwrap();
        let info = later.cached_info();
        assert_eq!(winner.created, info.created);
        assert_eq!(winner.config.deliver_policy, info.config.deliver_policy);
        assert_eq!(info.config.filter_subjects, changed.filter_subjects);
    }

    /// What a former process left of a serial durable, and what the service that opens it
    /// then says that it waits for (hgl-ai#4869).
    #[cfg(feature = "integration")]
    #[tokio::test]
    async fn a_former_hold_is_one_that_a_pull_waits_behind() {
        use crate::hub::predecessor::Former;
        use crate::testing::layout::{LaidOut, Layout};
        let layout = Layout::read(&crate::testing::data::contracts()).unwrap();
        let server = LaidOut::start(&layout, &["state"]).await;
        let clock = Arc::new(crate::clock::UtcClock);
        let hub = server.connect("state", clock).await.unwrap();
        let events = server.admin().get_stream(EVENTS).await.unwrap();
        let publish = async |subject: &str| {
            let draft = Draft::new(subject, serde_json::json!({}));
            hub.publish(draft).await.unwrap().place
        };
        let filters = |of: &str| vec![format!("evt.state.{of}")];
        let open = async |of: &str, former: &Former| {
            let filters = filters(of);
            former.of(hub.consume(of, &filters)).await.unwrap()
        };
        // A pull whose reader is not the kit's: what it is given stays out.
        let pull = async |of: &str, more: pull::BatchConfig| {
            let config = hub.durable(of, filters(of));
            let consumer = hub.conn.open(EVENTS, config).await.unwrap();
            let inbox = async_nats::Subject::from(hub.conn.client.new_inbox());
            let answers = hub.conn.client.subscribe(inbox.clone()).await.unwrap();
            let one = pull::BatchConfig { batch: 1, ..more };
            consumer.request_batch(one, inbox).await.unwrap();
            answers
        };
        let long = || pull::BatchConfig {
            expires: Some(MAX_PULL),
            ..Default::default()
        };
        // The hub takes the pulls of a consumer in turn: once it has answered this one, it
        // has each before it.
        let taken = async |of: &str| {
            let now = pull::BatchConfig {
                no_wait: true,
                ..Default::default()
            };
            let answer = pull(of, now).await.next().await.unwrap();
            assert_ne!(answer.status.unwrap_or(StatusCode::OK), StatusCode::OK);
        };
        let info = async |of: &str| {
            let name = consumer_name("state", of);
            events.consumer_info(&name).await.unwrap()
        };

        // Given back, and out for the hub until the next pull: nobody holds it.
        let of = "returned";
        let mut reader = open(of, &Former::default()).await;
        publish("evt.state.returned").await;
        let read = reader.next().await.unwrap().unwrap();
        read.nak(Duration::ZERO).await.unwrap();
        drop(reader);
        let former = Former::default();
        let next = open(of, &former).await;
        let now = info(of).await;
        assert_eq!((now.num_ack_pending, now.num_waiting), (1, 0));
        assert_eq!(former.until().await.unwrap(), None);
        drop(next);

        // Nothing out at the open, and a pull of the former process, which gets what comes.
        let of = "pulled";
        let mut gone = pull(of, long()).await;
        taken(of).await;
        let former = Former::default();
        let mut next = open(of, &former).await;
        assert!(futures::poll!(next.next()).is_pending());
        taken(of).await;
        assert_eq!(former.until().await.unwrap(), None);
        publish("evt.state.pulled").await;
        let given = gone.next().await.unwrap();
        assert!(given.reply.is_some(), "{given:?}");
        let last = info(of).await.delivered.last_active.unwrap();
        let wait = info(of).await.config.ack_wait;
        assert_eq!(wait, hub.conn.recovery.serial_wait);
        let until = hub_time(last + wait);
        assert_eq!(former.until().await.unwrap(), until);
        // Given back, it comes here, and what this process has out is its own.
        hub.conn.nak(given.reply.unwrap()).await.unwrap();
        let mine = next.next().await.unwrap().unwrap();
        assert_eq!(info(of).await.num_ack_pending, 1);
        assert_eq!(former.until().await.unwrap(), None);
        mine.ack().await.unwrap();
    }

    #[cfg(feature = "integration")]
    #[tokio::test]
    async fn reopening_a_legacy_reader_never_shortens_its_wait() {
        use crate::testing::layout::{LaidOut, Layout};
        let layout = Layout::read(&crate::testing::data::contracts()).unwrap();
        let server = LaidOut::start(&layout, &["state"]).await;
        let hub = server
            .connect("state", Arc::new(crate::ScriptedClock::at_epoch()))
            .await
            .unwrap();
        let events = server.admin().get_stream(EVENTS).await.unwrap();
        let filters = vec!["evt.state.legacy".to_owned()];
        let config = hub.durable("legacy", filters.clone());
        let old = events.create_consumer(config).await.unwrap();
        let name = &old.cached_info().name;
        // Even an idle legacy reader could pull at any moment.
        let _new = hub.consume("legacy", &filters).await.unwrap();
        assert_eq!(
            events.consumer_info(name).await.unwrap().config.ack_wait,
            ACK_WAIT
        );
        // The old handle pulls by name, including after replacement.
        events.delete_consumer(name).await.unwrap();
        let _replacement = hub.consume("legacy", &filters).await.unwrap();
        assert_eq!(
            events.consumer_info(name).await.unwrap().config.ack_wait,
            ACK_WAIT
        );
        hub.publish(Draft::new("evt.state.legacy", serde_json::json!({})))
            .await
            .unwrap();
        let mut batch = old.fetch().max_messages(1).messages().await.unwrap();
        let message = batch.next().await.unwrap().unwrap();
        let _again = hub.consume("legacy", &filters).await.unwrap();
        let after = events.consumer_info(name).await.unwrap();
        assert_eq!(
            (after.config.ack_wait, after.num_ack_pending),
            (ACK_WAIT, 1)
        );
        message.ack().await.unwrap();
    }

    #[cfg(feature = "integration")]
    #[tokio::test]
    async fn restored_note_readers_can_be_retired_and_bound_in_place() {
        use crate::testing::layout::{LaidOut, Layout};
        let layout = Layout::read(&crate::testing::data::contracts()).unwrap();
        let id = "bridge.host-a";
        let mut server = LaidOut::start(&layout, &[id]).await;
        let seat = Seat::from_key("worker.impl.x.1").unwrap();
        let long = Duration::from_secs(14 * 86_400);
        let short = Duration::from_secs(3600);
        let hub = server.connect(id, Arc::new(crate::UtcClock)).await.unwrap();
        let stream = server.admin().get_stream(NOTES).await.unwrap();
        let info = async |key| stream.consumer_info(&consumer_name(id, key)).await.unwrap();
        for key in ["retire", "bind"] {
            drop(hub.expiring_note_inbox(key, &seat, long).await.unwrap());
        }
        let retired = info("retire").await.created;
        let bound = info("bind").await.created;
        drop(hub);
        server.while_stopped(|_| {}).await;

        let hub = server.connect(id, Arc::new(crate::UtcClock)).await.unwrap();
        assert!(hub.retire_note_reader("retire", short, true).await.unwrap());
        let after = info("retire").await;
        assert_eq!(after.created, retired);
        assert_eq!(after.config.inactive_threshold, short);

        let mut wanted = hub.durable("bind", seat.note_filters().unwrap());
        wanted.max_ack_pending = UNCAPPED;
        let reader = hub.conn.open(NOTES, wanted).await.unwrap();
        let after = info("bind").await;
        assert_eq!(after.created, bound);
        assert_eq!(after.config.inactive_threshold, Duration::ZERO);
        assert_eq!(reader.cached_info().created, after.created);
        assert_eq!(reader.cached_info().config, after.config);
    }

    /// With the rights that the tree's own layout gives a bridge.
    #[cfg(feature = "integration")]
    #[tokio::test]
    async fn each_open_sets_the_limit_of_a_note_reader_in_place() {
        use crate::testing::layout::{LaidOut, Layout};
        let layout = Layout::read(&crate::testing::data::contracts()).unwrap();
        let server = LaidOut::start(&layout, &["bridge.host-a", "bridge.host-b"]).await;
        let connect = async |id| {
            let hub = server.connect(id, Arc::new(crate::UtcClock)).await;
            hub.unwrap()
        };
        let (hub, other) = (
            connect("bridge.host-a").await,
            connect("bridge.host-b").await,
        );
        let seat = Seat::from_key("worker.impl.x.1").unwrap();
        let stream = server.admin().get_stream(NOTES).await.unwrap();
        let limit = async |hub: &NatsHub| {
            let name = consumer_name(hub.identity(), "seat");
            let info = stream.consumer_info(&name).await.unwrap();
            (info.created, info.config.inactive_threshold)
        };
        let (long, short) = (Duration::from_secs(14 * 86_400), Duration::from_secs(3600));
        drop(
            other
                .expiring_note_inbox("seat", &seat, long)
                .await
                .unwrap(),
        );
        let theirs = limit(&other).await;
        drop(hub.note_inbox("seat", &seat).await.unwrap());
        let (made, none) = limit(&hub).await;
        assert_eq!(none, Duration::ZERO);
        for idle in [long, long * 2, long] {
            drop(hub.expiring_note_inbox("seat", &seat, idle).await.unwrap());
            assert_eq!(limit(&hub).await, (made, idle));
        }
        assert!(hub.retire_note_reader("seat", short, true).await.unwrap());
        assert_eq!(limit(&hub).await, (made, short));
        drop(hub.expiring_note_inbox("seat", &seat, long).await.unwrap());
        assert_eq!(limit(&hub).await, (made, long));
        assert!(hub.retire_note_reader("seat", short, false).await.unwrap());
        drop(hub.note_inbox("seat", &seat).await.unwrap());
        assert_eq!(limit(&hub).await, (made, Duration::ZERO));
        assert_eq!(limit(&other).await, theirs);
        let own = [("seat".to_owned(), seat.note_filters().unwrap())];
        assert_eq!(hub.note_readers().await.unwrap(), own);

        // One made without the seat's lock since it was looked at, for other subjects: the
        // caller is told, and it has got what the one before had, by one write.
        let name = consumer_name(hub.identity(), "seat");
        let stale = stream.consumer_info(&name).await.unwrap();
        stream.delete_consumer(&name).await.unwrap();
        assert!(!hub.conn.retire(stale.clone(), short).await.unwrap());
        let next = Seat::from_key("worker.impl.x.2").unwrap();
        drop(hub.expiring_note_inbox("seat", &next, long).await.unwrap());
        let (replacement, _) = limit(&hub).await;
        let refused = hub.conn.retire(stale, short).await;
        assert!(
            matches!(refused, Err(HubError::Invalid(e)) if e.contains("replaced during update"))
        );
        assert_eq!(limit(&hub).await, (replacement, short));
        assert_eq!(hub.note_readers().await.unwrap(), own);
    }

    #[cfg(feature = "integration")]
    #[tokio::test]
    async fn inbox_handles_disappearance_and_replacement_after_inspection() {
        use crate::testing::layout::{LaidOut, Layout};
        let layout = Layout::read(&crate::testing::data::contracts()).unwrap();
        let server = LaidOut::start(&layout, &["bridge.host-a"]).await;
        let hub = server
            .connect("bridge.host-a", Arc::new(crate::ScriptedClock::at_epoch()))
            .await
            .unwrap();
        let admin = server.admin().get_stream(NOTES).await.unwrap();
        let stream = hub.conn.stream(NOTES).await.unwrap();
        let seat = Seat::from_key("control.desk").unwrap();
        let mut config = hub.durable("seat", seat.note_filters().unwrap());
        config.max_ack_pending = UNCAPPED;
        let name = config.durable_name.as_deref().unwrap();
        let mut reversed = config.filter_subjects.clone();
        reversed.reverse();
        drop(hub.consume("seat", &reversed).await.unwrap());
        let capped = admin.consumer_info(name).await.unwrap();
        admin.delete_consumer(name).await.unwrap();
        // Losing a capped consumer after INFO asks the opener to retry.
        assert!(
            hub.conn
                .bind_inbox(&stream, capped.clone(), &config)
                .await
                .unwrap()
                .is_none()
        );

        // Same-seat creation during another open is harmless.
        let (first, second) =
            tokio::join!(hub.note_inbox("seat", &seat), hub.note_inbox("seat", &seat));
        drop((first.unwrap(), second.unwrap()));
        let unlimited = admin.consumer_info(name).await.unwrap();
        assert_eq!(unlimited.config.max_ack_pending, UNCAPPED);
        assert_eq!(unlimited.config.ack_wait, ACK_WAIT);
        admin.delete_consumer(name).await.unwrap();
        let other = Seat::from_key("worker.impl.x.2")
            .unwrap()
            .note_filters()
            .unwrap();
        drop(hub.consume("seat", &other).await.unwrap());
        // A stale snapshot of an unlimited consumer must cause no write
        // to the new occupant of that name.
        drop(
            hub.conn
                .bind_inbox(&stream, unlimited, &config)
                .await
                .unwrap(),
        );
        let after = admin.consumer_info(name).await.unwrap();
        assert_eq!(after.config.filter_subjects, other);
        assert_eq!(after.config.max_ack_pending, 1);

        // A stale capped snapshot does require a write. Even an identical
        // configuration after the update cannot prove it is the same reader.
        let result = hub.conn.bind_inbox(&stream, capped, &config).await;
        assert!(
            matches!(result, Err(HubError::Invalid(e)) if e.contains("replaced during update"))
        );
        let updated = admin.consumer_info(name).await.unwrap();
        assert_eq!(updated.created, after.created);
        assert_eq!(updated.config.max_ack_pending, UNCAPPED);
    }

    #[cfg(feature = "integration")]
    #[tokio::test]
    async fn inbox_reopen_rechecks_the_current_durable() {
        use crate::testing::layout::{LaidOut, Layout};
        let layout = Layout::read(&crate::testing::data::contracts()).unwrap();
        let server = LaidOut::start(&layout, &["bridge.host-a"]).await;
        let hub = server
            .connect("bridge.host-a", Arc::new(crate::ScriptedClock::at_epoch()))
            .await
            .unwrap();
        let seat = Seat::from_key("worker.impl.x.1").unwrap();
        let mut config = hub.durable("seat", seat.note_filters().unwrap());
        config.max_ack_pending = UNCAPPED;
        let mut reader = hub.reader(NOTES, config).await.unwrap();
        let name = consumer_name(hub.identity(), "seat");
        let stream = server.admin().get_stream(NOTES).await.unwrap();
        stream.delete_consumer(&name).await.unwrap();
        reader.reopen().await.unwrap();
        assert_eq!(
            reader.consumer.cached_info().config.max_ack_pending,
            UNCAPPED
        );
        stream.delete_consumer(&name).await.unwrap();
        let other = Seat::from_key("worker.impl.x.2")
            .unwrap()
            .note_filters()
            .unwrap();
        drop(hub.consume("seat", &other).await.unwrap());
        assert!(matches!(reader.reopen().await, Err(HubError::Invalid(_))));
        let after = stream.consumer_info(&name).await.unwrap();
        assert_eq!(after.config.filter_subjects, other);
        assert_eq!(after.config.max_ack_pending, 1);
    }

    #[test]
    fn a_reader_goes_on_only_in_the_stream_it_began_in() {
        let made = time::OffsetDateTime::UNIX_EPOCH;
        let later = made + Duration::from_nanos(1);
        for (last, created, end, on) in [
            (None, made, 0, true),
            (Some(20), made, 20, true),
            (Some(20), made, 19, false),
            (Some(20), later, 30, false),
            (None, later, 0, false),
        ] {
            assert_eq!(goes_on(made, last, created, end), on, "{last:?} {end}");
        }
    }

    fn refusal(code: u64) -> ConsumerError {
        let api = serde_json::from_value(serde_json::json!({
            "code": 400, "err_code": code, "description": "refused"
        }))
        .unwrap();
        ConsumerErrorKind::JetStream(api).into()
    }

    /// Run `retry_create` against a hub that refuses `refusals` times with `code`.
    async fn run(code: u64, refusals: usize) -> (bool, usize, Duration) {
        let started = tokio::time::Instant::now();
        let mut calls = 0;
        let answer = retry_create(
            &mut Opening::default(),
            "reader",
            Duration::from_secs(60),
            || Duration::from_secs(60),
            || {
                calls += 1;
                let refused = calls <= refusals;
                async move { if refused { Err(refusal(code)) } else { Ok(()) } }
            },
        )
        .await;
        (answer.is_ok(), calls, started.elapsed())
    }

    #[tokio::test(start_paused = true)]
    async fn a_reader_refused_at_the_limit_is_retried_until_a_slot_is_free() {
        let (ok, calls, waited) = run(10026, 3).await;
        assert_eq!((ok, calls), (true, 4));
        assert!((700..1400).contains(&waited.as_millis()));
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
        m.insert(async_nats::header::NATS_MARKER_REASON, "MaxAge");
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

    #[test]
    fn prefixes() {
        assert_eq!(check_prefix("doc.u.a/").unwrap(), ("u", "a/"));
        assert_eq!(check_prefix("doc.u.").unwrap(), ("u", ""));
        for bad in [
            "doc..a",
            "doc.*.a",
            "doc.a b.c",
            "doc.>.",
            "doc.u",
            "evt.u.",
        ] {
            assert!(check_prefix(bad).is_err(), "{bad}");
        }
    }

    /// A consumer scripted pull by pull: what each pull gives, what each reopen answers
    /// (`Ok` once the script ends), and how many looks find the client away.
    #[derive(Default)]
    struct Scripted {
        pulls: std::collections::VecDeque<Result<Option<u32>>>,
        idle_limit: Option<Duration>,
        reopens: std::collections::VecDeque<Result<()>>,
        /// How many of the next looks find the client away.
        away: std::sync::atomic::AtomicUsize,
        reopened: Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait]
    impl Pull for Scripted {
        type Item = u32;
        async fn pull(&mut self, window: Duration) -> Result<Option<u32>> {
            if self.idle_limit.is_some() {
                let (kept, guard) = pull_times(Duration::from_secs(PULL_FOR), window);
                match self.pulls.front().unwrap() {
                    Err(_) => tokio::time::advance(guard).await,
                    Ok(None) => tokio::time::advance(kept).await,
                    Ok(Some(_)) => {}
                }
            }
            self.pulls.pop_front().unwrap_or(Ok(None))
        }
        async fn reopen(&mut self) -> Result<()> {
            self.reopened.fetch_add(1, Ordering::SeqCst);
            self.reopens.pop_front().unwrap_or(Ok(()))
        }
        fn url(&self) -> &str {
            "hub"
        }
        fn recovery(&self) -> Recovery {
            let mut policy = Recovery::read(None);
            if let Some(limit) = self.idle_limit {
                policy.limit = limit;
            }
            policy
        }
        fn operation(&self) -> String {
            "test pull".into()
        }
        fn connected(&self) -> bool {
            let away = self.away.load(Ordering::SeqCst);
            self.away.store(away.saturating_sub(1), Ordering::SeqCst);
            away == 0
        }
    }

    impl Scripted {
        fn new(pulls: Vec<Result<Option<u32>>>) -> Self {
            Self {
                pulls: pulls.into(),
                ..Self::default()
            }
        }
    }

    fn lost() -> HubError {
        HubError::Invalid("pulling: consumer deleted".into())
    }

    fn denied() -> HubError {
        HubError::Denied {
            subject: "JS.HUB.API.CONSUMER.MSG.NEXT.EVT.x".into(),
            who: "u".into(),
        }
    }

    fn away() -> HubError {
        HubError::Unreachable {
            url: "nats://hub".into(),
            reason: "timed out".into(),
        }
    }

    /// The next item of `s`, or `None` where it has ended; one still waiting fails.
    async fn next(s: &mut BoxStream<'static, Result<u32>>) -> Option<Result<u32>> {
        s.next().await
    }

    #[tokio::test(start_paused = true)]
    async fn a_watch_discards_a_parked_reply_after_reconnect_or_expiry() {
        for (reconnect, age) in [(true, Duration::ZERO), (false, UNREAD), (false, UNREAD * 2)] {
            let caught_up = tokio::time::Instant::now();
            let line = Arc::new(AtomicU64::new(1));
            let current = line.clone();
            let watched = Some(("doc.watch.back".into(), time::OffsetDateTime::UNIX_EPOCH, 1));
            let (send, receive) = tokio::sync::oneshot::channel();
            let (arrived, parked) = tokio::sync::oneshot::channel();
            let messages = futures::stream::once(async {
                let revision = receive.await.unwrap();
                arrived.send(()).unwrap();
                Ok(revision)
            })
            .boxed();
            let mut watch = watch_on(messages, move || {
                check_watch(&watched, current.load(Ordering::SeqCst), || {
                    caught_up.elapsed()
                })
            });
            assert!(futures::poll!(watch.next()).is_pending());
            send.send(Revision(7)).unwrap();
            parked.await.unwrap();
            if reconnect {
                line.store(2, Ordering::SeqCst);
            } else {
                tokio::time::advance(age).await;
            }
            if age == UNREAD {
                assert_eq!(watch.next().await, Some(Ok(Revision(7))));
            } else {
                assert!(matches!(
                    watch.next().await,
                    Some(Err(HubError::Invalid(_)))
                ));
            }
            assert_eq!(watch.next().await, None);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_reopen_must_be_validated_before_another_pull() {
        let mut p = Scripted::new(vec![Err(lost()), Ok(Some(7))]);
        let replaced = bucket_made_again("doc.watch.back");
        p.reopens = [Err(away()), Err(replaced.clone())].into();
        let mut s = pulled(p);
        assert_eq!(next(&mut s).await, Some(Err(replaced)));
        assert_eq!(next(&mut s).await, None);
    }

    #[tokio::test(start_paused = true)]
    async fn a_consumer_the_hub_lost_is_made_again() {
        let p = Scripted::new(vec![Err(lost()), Ok(None), Err(lost()), Ok(Some(7))]);
        let reopened = p.reopened.clone();
        let mut s = pulled(p);
        assert_eq!(next(&mut s).await, Some(Ok(7)));
        assert_eq!(reopened.load(Ordering::SeqCst), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn a_refused_pull_ends_the_reader_with_the_refusal() {
        let p = Scripted::new(vec![Err(denied()), Ok(Some(1))]);
        let reopened = p.reopened.clone();
        let mut s = pulled(p);
        assert_eq!(next(&mut s).await, Some(Err(denied())));
        assert_eq!(next(&mut s).await, None);
        assert_eq!(reopened.load(Ordering::SeqCst), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_consumer_that_cannot_be_made_again_ends_the_reader() {
        let refused = HubError::Invalid("opening EVT/x: not granted".into());
        let mut p = Scripted::new(vec![Err(lost()), Ok(Some(1))]);
        p.reopens.push_back(Err(refused.clone()));
        let mut s = pulled(p);
        assert_eq!(next(&mut s).await, Some(Err(refused)));
        assert_eq!(next(&mut s).await, None);
    }

    #[tokio::test(start_paused = true)]
    async fn a_consumer_still_lost_after_each_reopen_ends_the_reader() {
        let n = REOPENS as usize + 1;
        let p = Scripted::new((0..n).map(|_| Err(lost())).chain([Ok(Some(1))]).collect());
        let reopened = p.reopened.clone();
        let mut s = pulled(p);
        assert_eq!(next(&mut s).await, Some(Err(lost())));
        assert_eq!(next(&mut s).await, None);
        assert_eq!(reopened.load(Ordering::SeqCst), REOPENS as usize);
    }

    #[tokio::test(start_paused = true)]
    async fn a_lost_idle_expiry_leaves_time_for_the_next_empty_pull() {
        for (secs, elapsed_ms) in [(7, 5500), (9, 7000)] {
            let limit = Duration::from_secs(secs);
            let mut p = Scripted::new(vec![Err(away()), Ok(None), Ok(Some(8))]);
            p.idle_limit = Some(limit);
            let start = tokio::time::Instant::now();
            assert_eq!(next(&mut pulled(p)).await, Some(Ok(8)));
            assert_eq!(start.elapsed(), Duration::from_millis(elapsed_ms));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_unanswered_pull_on_a_live_connection_keeps_its_consumer() {
        let p = Scripted::new(vec![Err(away()), Ok(Some(8))]);
        let reopened = p.reopened.clone();
        assert_eq!(next(&mut pulled(p)).await, Some(Ok(8)));
        assert_eq!(reopened.load(Ordering::SeqCst), 0);
    }

    /// Away, the pull is made again after a pause, the consumer not; a reopen that the
    /// hub does not answer is the hub's failure, not counted against the consumer.
    #[tokio::test(start_paused = true)]
    async fn while_the_hub_is_away_the_reader_waits_for_it() {
        let started = tokio::time::Instant::now();
        let mut p = Scripted::new(vec![Err(away()), Ok(Some(3))]);
        p.away = 1.into();
        let reopened = p.reopened.clone();
        let mut s = pulled(p);
        assert_eq!(next(&mut s).await, Some(Ok(3)));
        assert_eq!(reopened.load(Ordering::SeqCst), 0);
        assert_eq!(started.elapsed(), Duration::from_secs(1));

        let n = REOPENS as usize + 2;
        let mut p = Scripted::new(vec![Err(lost()), Ok(Some(4))]);
        p.reopens = (0..n).map(|_| Err(away())).collect();
        let reopened = p.reopened.clone();
        let mut s = pulled(p);
        assert_eq!(next(&mut s).await, Some(Ok(4)));
        assert_eq!(reopened.load(Ordering::SeqCst), n + 1);
    }

    #[tokio::test(start_paused = true)]
    async fn the_request_deadline_cancels_a_publish_retry() {
        let clock = crate::ScriptedClock::at_epoch();
        let until = clock.now() + chrono::Duration::seconds(1);
        let calls = AtomicU64::new(0);
        let publish = Recovery::read(None).run("hub", "publishing request", || {
            calls.fetch_add(1, Ordering::SeqCst);
            std::future::ready(Err(away()))
        });
        let ask = request_before(&clock, until, "id", publish);
        tokio::pin!(ask);
        assert!(futures::poll!(&mut ask).is_pending());
        clock.set(until);
        tokio::time::advance(Duration::from_secs(1)).await;
        assert_eq!(ask.await.unwrap(), Answer::NoAnswer { id: "id".into() });
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_lost_return_confirmation_does_not_end_a_healthy_service() {
        let once = Once::default();
        let outcome = once
            .give_back(
                Recovery::read(None),
                "hub",
                std::future::pending(),
                || async { Ok(()) },
            )
            .await;
        assert_eq!(outcome, Ok(ReturnOutcome::Uncertain));
        assert!(once.retired());
        assert!(!once.done());
    }

    #[tokio::test(start_paused = true)]
    async fn a_lost_or_cancelled_return_is_neither_confirmed_nor_replayed() {
        let policy = Recovery::read(None);
        for cancelled in [true, false] {
            let once = Once::default();
            if cancelled {
                let send =
                    once.give_back(policy, "hub", std::future::pending(), || async { Ok(()) });
                assert!(futures::poll!(Box::pin(send)).is_pending());
            } else {
                let result = once
                    .give_back(policy, "hub", async { Err(away()) }, || async {
                        Err(away())
                    })
                    .await;
                assert_eq!(result, Err(away()));
            }
            assert!(once.retired());
            let retry = once
                .give_back(policy, "hub", async { panic!("replayed") }, || async {
                    Ok(())
                })
                .await;
            assert_eq!(retry, Ok(ReturnOutcome::Uncertain));
            assert!(!once.done());
            assert!(once.run(async { panic!("replayed") }).await.is_err());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn dropping_an_inbox_returns_a_note_received_while_the_caller_was_busy() {
        struct Note(Option<tokio::sync::oneshot::Sender<()>>);
        impl Drop for Note {
            fn drop(&mut self) {
                self.0.take().unwrap().send(()).unwrap();
            }
        }
        let (send, receive) = tokio::sync::oneshot::channel();
        let (give_back, returned) = tokio::sync::oneshot::channel();
        let checked = Arc::new(tokio::sync::Notify::new());
        let signal = checked.clone();
        let messages = futures::stream::once(async { Ok(receive.await.unwrap()) }).boxed();
        let mut inbox = checked_inbox(messages, move |reply| {
            signal.notify_one();
            Ok(Note(Some(reply)))
        });
        assert!(futures::poll!(inbox.next()).is_pending());
        send.send(give_back).unwrap();
        checked.notified().await;
        drop(inbox);
        returned.await.unwrap();
    }

    /// A settlement counts once it has succeeded: one that failed is made again, and
    /// one that succeeded is not.
    #[tokio::test]
    async fn a_settlement_counts_only_once_the_hub_has_it() {
        let once = Once::default();
        let runs = std::sync::atomic::AtomicUsize::new(0);
        let settle = |ok: bool| {
            let runs = &runs;
            async move {
                runs.fetch_add(1, Ordering::SeqCst);
                match ok {
                    true => Ok(()),
                    false => Err(away()),
                }
            }
        };
        assert_eq!(once.run(settle(false)).await, Err(away()));
        assert!(!once.done(), "a failed settlement is not one");
        assert_eq!(once.run(settle(true)).await, Ok(()));
        assert!(once.done());
        assert_eq!(once.run(settle(false)).await, Ok(()));
        assert_eq!(runs.load(Ordering::SeqCst), 2);
    }

    /// The requests of a service have its wait, and those opened without one the default.
    #[tokio::test]
    async fn a_service_sets_the_wait_of_its_requests() {
        let wait = || {
            let config = request_config("state", "req_state".into(), "req.state.>".into());
            config.unwrap().ack_wait
        };
        let of_service = Duration::from_secs(90);
        assert_eq!(ack_wait::of(of_service, async { wait() }).await, of_service);
        assert_eq!(wait(), ACK_WAIT);
    }

    /// Neither overtakes the other, also where one is held between its check and its send.
    #[tokio::test]
    async fn an_extension_and_a_settlement_go_one_after_the_other() {
        let sent = Mutex::new(Vec::new());
        let send = |what: &'static str, go: tokio::sync::oneshot::Receiver<()>| {
            let sent = &sent;
            async move {
                go.await.unwrap();
                sent.lock().unwrap().push(what);
                Ok(())
            }
        };
        let (extend, extending) = tokio::sync::oneshot::channel();
        let (settle, settling) = tokio::sync::oneshot::channel();
        let once = Once::default();
        let mut first = Box::pin(once.beside(send("extension", extending)));
        assert!(futures::poll!(&mut first).is_pending());
        settle.send(()).unwrap();
        let mut second = Box::pin(once.run(send("settlement", settling)));
        assert!(futures::poll!(&mut second).is_pending());
        assert!(sent.lock().unwrap().is_empty());
        extend.send(()).unwrap();
        first.await.unwrap();
        second.await.unwrap();
        assert_eq!(*sent.lock().unwrap(), ["extension", "settlement"]);
        // Beside a settlement, and after it, none is sent.
        let unsent = || async { panic!("an extension after the settlement") };
        once.beside(unsent()).await.unwrap();
        let once = Once::default();
        let (_settle, settling) = tokio::sync::oneshot::channel();
        let mut settlement = Box::pin(once.run(send("settlement", settling)));
        assert!(futures::poll!(&mut settlement).is_pending());
        once.beside(unsent()).await.unwrap();
        // Nor after a return that the hub did not confirm.
        let once = Once::default();
        once.returning.store(true, Ordering::SeqCst);
        once.beside(unsent()).await.unwrap();
    }

    /// A violation ends the wait for its own subject, whether it came before the wait or
    /// during it; one for another subject does not.
    #[tokio::test]
    async fn a_violation_ends_the_wait_for_its_subject() {
        let d = Denials::default();
        d.record("Permissions Violation for Publish to \"a.b\"");
        assert!(d.refused("a.b").now_or_never().is_some());
        let mut waiting = Box::pin(d.refused("a.c"));
        assert!(futures::poll!(waiting.as_mut()).is_pending());
        d.record("Permissions Violation for Publish to \"a.d\"");
        assert!(futures::poll!(waiting.as_mut()).is_pending());
        d.record("Permissions Violation for Publish to \"a.c\"");
        waiting.await;
        assert!(!d.take("a.c"), "taken by the wait");
        assert!(d.take("a.d"));
    }

    /// The identity is the hub's mark on the key, exactly one, and nothing else.
    #[test]
    fn the_hub_names_the_identity_of_a_key() {
        let answer = |deny: Value| {
            let v = serde_json::json!({ "data": { "account": "lander", "permissions": {
                "subscribe": { "allow": ["_INBOX.U.>"], "deny": deny } } } });
            identity_of(&v)
        };
        assert_eq!(
            answer(serde_json::json!(["_identity.bridge.h"])).unwrap(),
            ("bridge.h".into(), None)
        );
        for bad in [
            serde_json::json!([]),
            serde_json::json!(["_identity.a", "_identity.b"]),
            serde_json::json!(["_identity.A B"]),
        ] {
            assert!(matches!(answer(bad), Err(HubError::Invalid(_))));
        }
        let marked = serde_json::json!({ "data": { "permissions": {
            "publish": { "allow": ["note.>"] },
            "subscribe": { "deny": ["_identity.a", "_read.evt.*.up", "_read.doc.b.c.>"] }
        } } });
        assert_eq!(
            read_marks(&marked).unwrap(),
            ["evt.*.up".to_owned(), "doc.b.c.>".to_owned()]
        );
        assert!(may_publish(&marked, "note.x") && !may_publish(&marked, "evt.a.x"));
        let open = serde_json::json!({ "data": { "permissions": {
            "subscribe": { "deny": ["_identity.a"] }
        } } });
        assert_eq!(read_marks(&open), None);
        let refused = br#"{"error":{"code":403,"description":"not allowed"}}"#;
        assert!(parse_user_info(refused).is_err());
    }

    /// A reply counts only where it is of the reply kind, names the request and is bound
    /// to what the request fixed (r18 P1-2, P2-3).
    #[test]
    fn a_reply_is_bound_to_its_request() {
        let clock = crate::ScriptedClock::at_epoch();
        let ask = |n: u64| {
            let d = Draft::new("req.a.x", serde_json::json!({ "n": n })).id("r1");
            let (env, body) = d.stamp("op", &clock);
            Message {
                env,
                body,
                place: Place::new("", 0),
            }
        };
        let (first, changed) = (ask(1), ask(2));
        assert_eq!(binding(&first), binding(&ask(1)));
        assert_ne!(binding(&first), binding(&changed));
        let mut later = ask(1);
        later.env.until = Some(clock.now());
        later.env.reply = Some("_reply.a.U.x".into());
        assert_eq!(
            binding(&first),
            binding(&later),
            "the wait and the inbox are not fixed"
        );
        let reply = |kind: &str, id: &str| {
            let d = Draft::new(kind, serde_json::json!({ "id": id, "state": "done" }));
            let (env, body) = d.stamp("a", &clock);
            Message {
                env,
                body,
                place: Place::new(REPLIES, 1),
            }
        };
        let mut h = async_nats::HeaderMap::new();
        h.insert(REQUEST_HEADER, binding(&first).as_str());
        let check = |r, h: Option<&async_nats::HeaderMap>, bound: &str| {
            check_reply(r, h, "req.a.x", "r1", bound)
        };
        assert!(check(reply("reply.a.x", "r1"), Some(&h), &binding(&first)).is_ok());
        let refused = [
            check(reply("reply.a.x", "r1"), Some(&h), &binding(&changed)),
            check(reply("reply.a.x", "r1"), None, &binding(&first)),
            check(reply("reply.a.y", "r1"), Some(&h), &binding(&first)),
            check(reply("reply.a.x", "r2"), Some(&h), &binding(&first)),
        ];
        for r in refused {
            assert!(matches!(r, Err(HubError::Invalid(_))), "{r:?}");
        }
    }

    #[test]
    fn only_a_missing_request_sequence_is_an_older_programs() {
        assert_eq!(request_seq(None), Ok(None));
        let mut h = async_nats::HeaderMap::new();
        assert_eq!(request_seq(Some(&h)), Ok(None));
        h.insert(REQUEST_SEQ, "7");
        assert_eq!(request_seq(Some(&h)), Ok(Some(7)));
        for bad in ["", "x", "-1", "18446744073709551616"] {
            h.insert(REQUEST_SEQ, bad);
            assert!(request_seq(Some(&h)).is_err(), "{bad:?}");
        }
        assert_eq!(request_accepted_at(None), Ok(None));
        let mut h = async_nats::HeaderMap::new();
        assert_eq!(request_accepted_at(Some(&h)), Ok(None));
        let at = Time::from_timestamp(1_700_000_000, 123_456_789).unwrap();
        h.insert(REQUEST_ACCEPTED_AT, at.to_rfc3339().as_str());
        assert_eq!(request_accepted_at(Some(&h)), Ok(Some(at)));
        for bad in ["", "not-a-time", "1700000000"] {
            h.insert(REQUEST_ACCEPTED_AT, bad);
            assert!(request_accepted_at(Some(&h)).is_err(), "{bad:?}");
        }
    }

    /// Each has the binding of the ask, so only its sequence tells it from the answer.
    #[tokio::test]
    async fn an_asker_passes_over_replies_with_another_or_an_unreadable_sequence() {
        let clock = crate::clock::ScriptedClock::at_epoch();
        let reply = |seq: Option<&str>, value: &str| {
            let body = crate::Reply::value(value.into()).body("r1");
            let (env, body) = Draft::new("reply.a.x", body).stamp("a", &clock);
            let place = Place::new(REPLIES, 1);
            let payload = Message { env, body, place }.encode();
            let mut h = async_nats::HeaderMap::new();
            h.insert(REQUEST_HEADER, "bound");
            if let Some(seq) = seq {
                h.insert(REQUEST_SEQ, seq);
            }
            let m = async_nats::Message {
                subject: "_reply.a.op.r1".into(),
                reply: None,
                length: payload.len(),
                payload: payload.into(),
                headers: Some(h),
                status: None,
                description: None,
            };
            Ok((m, Place::new(REPLIES, 1)))
        };
        let spoilt = ["x", "18446744073709551616", "6", "8"];
        for good in [Some("7"), None] {
            let stale = spoilt.map(|seq| reply(Some(seq), "stale"));
            let all = stale.into_iter().chain([reply(good, "good")]);
            let replies = futures::stream::iter(all);
            let answer = first_reply(replies, "req.a.x", "r1", "bound", 7).await;
            let Ok(Answer::Reply(r)) = answer else {
                panic!("{good:?}: {answer:?}")
            };
            assert_eq!(r.body["value"], "good", "{good:?}");
        }
        let stale = futures::stream::iter(spoilt.map(|seq| reply(Some(seq), "stale")));
        let none = first_reply(stale, "req.a.x", "r1", "bound", 7).await;
        assert!(matches!(none, Ok(Answer::NoAnswer { .. })), "{none:?}");
    }

    #[test]
    fn inbox_request_failures_survive_loss_of_the_source() {
        use async_nats::client::{PublishError, PublishErrorKind};
        use jetstream::stream::{ConsumerCreateStrictError, ConsumerUpdateError};
        let no_responders =
            || async_nats::RequestError::from(async_nats::RequestErrorKind::NoResponders);
        let send_failed =
            || async_nats::RequestError::from(PublishError::from(PublishErrorKind::Send));
        for cause in [no_responders as fn() -> _, send_failed] {
            let request = || ConsumerError::from(jetstream::context::RequestError::from(cause()));
            assert!(is_unreachable(&ConsumerCreateStrictError::from(request())));
            assert!(is_unreachable(&ConsumerUpdateError::from(request())));
        }
        let exists = ConsumerCreateStrictError::from(refusal(10148));
        let gone = ConsumerUpdateError::from(refusal(10149));
        assert_eq!(exists.kind(), ConsumerCreateStrictErrorKind::AlreadyExists);
        assert_eq!(gone.kind(), ConsumerUpdateErrorKind::DoesNotExist);
        assert!(!is_unreachable(&exists));
        assert!(!is_unreachable(&gone));
    }

    /// A timeout that async-nats makes into a call's own error, with no source, is the
    /// hub not answering, not a refusal (r18 P2-9).
    #[test]
    fn a_timed_out_call_is_the_hub_away() {
        let boxed = |e: async_nats::Error| is_unreachable(&*e);
        assert!(boxed(
            ConsumerError::from(ConsumerErrorKind::TimedOut).into()
        ));
        assert!(boxed(
            kv::UpdateError::from(kv::UpdateErrorKind::TimedOut).into()
        ));
        let direct = jetstream::stream::DirectGetErrorKind::TimedOut;
        assert!(boxed(
            jetstream::stream::DirectGetError::from(direct).into()
        ));
        let absent = async_nats::RequestError::from(async_nats::RequestErrorKind::NoResponders);
        assert!(boxed(
            jetstream::stream::DirectGetError::from(absent).into()
        ));
        assert!(!boxed(refusal(10059).into()));
        // A kind that wraps one: a consumer made while JetStream had no responders (the
        // reader waits for the hub rather than ending), and a settlement's read of it.
        let none = jetstream::context::RequestError::from(
            jetstream::context::RequestErrorKind::NoResponders,
        );
        assert!(boxed(ConsumerError::from(none).into()));
        let info = jetstream::context::ConsumerInfoErrorKind::NoResponders;
        assert!(boxed(
            jetstream::context::ConsumerInfoError::from(info).into()
        ));
        let other =
            jetstream::context::RequestError::from(jetstream::context::RequestErrorKind::Other);
        assert!(!boxed(ConsumerError::from(other).into()));
    }

    /// A publish that the hub could not store now is the hub away; one that it refuses for
    /// what was sent is not (hgl-ai#3037).
    #[test]
    fn a_publish_the_hub_cannot_store_now_is_the_hub_away() {
        use jetstream::context::{PublishError, PublishErrorKind};
        let refused = |code: u64, err_code: u64| -> jetstream::Error {
            serde_json::from_value(serde_json::json!({
                "code": code, "err_code": err_code, "description": "refused"
            }))
            .unwrap()
        };
        // Insufficient resources, and a stream's store that failed.
        assert!(is_the_hubs_state(&refused(503, 10023)));
        assert!(is_the_hubs_state(&refused(503, 10077)));
        // Larger than the stream takes.
        assert!(!is_the_hubs_state(&refused(400, 10054)));
        let publish = |kind: PublishErrorKind| PublishError::from(kind);
        assert!(is_unreachable(&publish(PublishErrorKind::StreamNotFound)));
        // As a document's write wraps it.
        let write = kv::UpdateError::from(publish(PublishErrorKind::StreamNotFound));
        assert!(is_unreachable(&write));
        assert!(!is_unreachable(&publish(PublishErrorKind::Other)));
    }

    /// The binding is the same on both sides of the hub: the asker's of what it sends, the
    /// unit's of what it reads, a float that the default reader rounds too (r18).
    #[test]
    fn a_binding_survives_the_wire() {
        let clock = crate::ScriptedClock::at_epoch();
        let body = serde_json::json!({ "x": 51.248178375505404_f64, "n": 1 });
        let (env, body) = Draft::new("req.a.x", body).id("r1").stamp("op", &clock);
        let sent = Message {
            env,
            body,
            place: Place::new("", 0),
        };
        let read = Message::decode(&sent.encode(), Place::new(REQUESTS, 1)).unwrap();
        assert_eq!(read.body, sent.body);
        assert_eq!(binding(&read), binding(&sent));
    }
}
