//! NATS JetStream access (docs/protocol.md §3, §8, §9).
//!
//! The public API below is the contract other crates build against:
//!
//! - [`Bus::connect`] / [`Bus::connect_url`] open the hub connection. Every
//!   connection failure, a refused token included, is [`BusError::Unreachable`]
//!   (the command line maps it to exit status 10).
//! - [`Bus::provision`] creates or updates the stream and buckets of §3.
//! - [`Bus::send`] validates and publishes a [`Note`] with its `Nats-Msg-Id`.
//! - [`Bus::inbox`] opens a seat's durable consumer; [`Inbox::fetch`] returns
//!   [`Delivery`] values that the receiver must [`ack`](Delivery::ack),
//!   [`nak`](Delivery::nak) or keep alive with
//!   [`in_progress`](Delivery::in_progress) (PROTO-8).
//! - `state_*`, `host*` and `tree*` read and write the `HGL_STATE`, `HGL_HOSTS`
//!   and `HGL_TREES` buckets. Writers of shared keys (`prs`, `main`,
//!   `landed.log`) use the compare-and-set calls [`Bus::state_create`],
//!   [`Bus::state_update`] and [`Bus::append_line`]; [`Bus::state_put`] is the
//!   explicit blind write.
//! - [`Bus::lock_acquire`] takes a lease in `HGL_LOCKS` (create-if-absent, so
//!   one holder on any host); the holder keeps it with [`Lease::refresh`] and
//!   gives it up with [`Lease::release`]. A lease not refreshed within the
//!   bucket's `max_age` expires, so a dead holder does not keep it.
//!   [`Bus::lock_get`] names the present holder; [`Bus::lock_take_over`] takes
//!   a lease from a holder known to be dead.
//! - [`Bus::ended_put`] records in `HGL_ENDED` that a task ended for a seat, at
//!   the stream sequence of the ending note; [`Bus::ended_get`] reads it back,
//!   on any host (PROTO-14).
//! - Every read is bounded: a note payload over [`MAX_NOTE_BYTES`] is refused
//!   on send and terminated on receipt; buckets refuse values over
//!   [`MAX_VALUE_BYTES`].
//!
//! - [`Bus::publish_event`], [`Bus::owner_feed`], [`Bus::history`] and the `thread_*` and
//!   `metrics*` calls carry the owner channel (docs/owner.md §4); [`cred`] reads a hub
//!   credential: the legacy shared token or a hub user's NKey seed (OWN-5).
//! - [`Bus::usage_put`] keeps the newest usage record per login in `HGL_USAGE`
//!   (compare-and-set on `observed_at`) and publishes it to `HGL_USAGE_LOG`;
//!   [`Bus::usage`] lists them with their labels (PROTO-23, PROTO-24).
//! - A publish the connection's hub user may not make fails with [`BusError::Denied`].
//!
//! Nothing here starts a hub; the operations other than `connect*` and
//! `provision` fail with a hint to run `hgl-ai init` when the stream or a
//! bucket is missing.

mod caps;
pub mod cred;
mod decision;
mod feed;
mod fence;
pub mod holder;
mod inbox_release;
mod inbox_wait;
mod kv_read;
mod landing;
pub mod privilege;
mod reader;
pub mod scheduler;
mod screen;
mod startup;
pub mod tick;
pub mod timers;
mod turns;
pub mod upgrade;
mod usage;

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub use caps::{CapsEntry, CapsMessage, CapsWrite};
pub use cred::{Credential, parse_credential, read_credential};
pub use decision::{DECISION_LINE_MAX, DECISIONS_KEEP, DECISIONS_MAX_BYTES};
pub use feed::{Feed, StreamMsg, event_publish_failed, event_publish_failure_count};
pub use fence::{FENCE_MIN_SERVER, FenceEpoch, fence_supported, server_version};
pub use inbox_release::{
    InboxRelease, NoticeReason, PendingNotice, PendingNoticeMeta, RELEASE_ADMIT_LIMIT,
    RELEASE_FENCE_LIMIT, RELEASE_VALUE_LIMIT, ReleaseDecision, ReleaseEntry, ReleaseFence,
    SlotAllocator, encoded_inbox_release_size, generate_release_seed, inbox_release_key,
    inbox_release_notice_slot_key, release_pin_path,
};
pub use inbox_wait::{CHECK_BUDGET, Deadline, InboxHeld, MAX_LISTED, WallDeadline, inbox_held_key};
pub use screen::{ScreenAnswer, ScreenRuleEntry};
pub use tick::{
    BusTickSource, ScriptedClock, TickClock, TickDelivery, TickMessage, TickMode, TickSource,
    TickSubscriber, UtcClock,
};
pub use usage::{UsageProfile, UsagePut};

use async_nats::jetstream::consumer::{AckPolicy, DeliverPolicy, pull};
use async_nats::jetstream::{self, AckKind, context::Publish, kv, stream};
use futures::StreamExt;
use hgl_ai_config::Config;
use hgl_ai_proto::{
    BROADCAST, CONSOLE_PREFIX, EndedRecord, HUB_API_PREFIX, HostRecord, KV_CANARY, KV_CAPS,
    KV_CONSOLE, KV_ENDED, KV_HOSTS, KV_LOCKS, KV_METRICS, KV_PRECHECK, KV_PRECHECK_REQUESTS,
    KV_PRECHECK_RUNS, KV_SCREEN, KV_SLACK, KV_STATE, KV_THREADS, KV_TREES, KV_USAGE, LockRecord,
    Note, OWNER_PREFIX, STREAM_NOTES, STREAM_OWNER, STREAM_TURNS, STREAM_USAGE, SUBJECT_PREFIX,
    Seat, TaskKey, TreeRecord, USAGE_PREFIX, ended_key, utc_now_stamp,
};
use serde::Serialize;
use serde::de::DeserializeOwned;
use time::OffsetDateTime;
use tokio::sync::OnceCell;

use kv_read::keys;
use reader::READER_IDLE;

mod build;
#[cfg(test)]
#[path = "../../proto/tests/support/build.rs"]
mod build_fixture;
pub use build::{
    ActiveRun, BUILD_HISTORY, BuildActivity, BuildDelivery, BuildEntry, current_legacy_receipt,
    validate_build_recovery_completion_ref, validate_build_recovery_expired,
    validate_legacy_ordinary_receipt, validate_protected_builder_receipt_delivery,
};
mod builder;
mod builder_role;
pub use builder::{
    BuilderBucket, BuilderDecision, BuilderEntry, BuilderEpoch, BuilderOwner, BuilderPrev,
    BuilderSnapshot, BuilderStore,
};
mod release_fence;
use hgl_ai_proto::build::KV_VERDICTS;
pub use release_fence::{
    LandingBuildFence, ReleaseBackEpoch, ReleaseBackFence, release_back_claim_key,
    release_back_epoch_key, release_back_lease_key, validate_fork_binding,
};

#[derive(Debug, thiserror::Error)]
pub enum BusError {
    #[error("hub unreachable at {url}: {reason}")]
    Unreachable { url: String, reason: String },
    #[error("reading the hub token {path}: {source}")]
    Token {
        path: String,
        source: std::io::Error,
    },
    #[error(transparent)]
    Proto(#[from] hgl_ai_proto::ProtoError),
    #[error(transparent)]
    Config(#[from] hgl_ai_config::ConfigError),
    /// A compare-and-set lost: the key is not at the expected revision
    /// (`expected == 0`: the key already exists).
    #[error("{}", conflict_text(key, *expected))]
    Conflict { key: String, expected: u64 },
    /// [`Bus::lock_acquire`]: someone else holds the lease.
    #[error("{name} is held by {holder} since {since}")]
    Held {
        name: String,
        holder: String,
        since: String,
    },
    /// [`Lease::refresh`]: the lease expired or another holder took it.
    #[error("the lease {name} is no longer ours (it expired or was taken)")]
    LeaseLost { name: String },
    /// The requested durable inbox does not exist.
    #[error("inbox consumer {0} does not exist")]
    ConsumerNotFound(String),
    /// The hub refused a publish this connection's hub user may not make (OWN-5).
    #[error("the hub refused {subject}: this hub user ({who}) may not publish there")]
    Denied { subject: String, who: String },
    #[error("no responder for {0}")]
    NoRoute(String),
    /// [`Bus::fenced_write`]: another writer moved the fence (a later holder's epoch, or any
    /// write under it) since the token was taken; nothing was written (error 10071).
    #[error("{key} is fenced: a write under {filter} since sequence {token}; not written")]
    Fenced {
        key: String,
        filter: String,
        token: u64,
    },
    /// The hub cannot fence (nats-server below 2.11.7, a stale fenced write it did not
    /// refuse, or a server the check has not passed on): nothing fenced is written.
    #[error("the hub cannot fence the record: {0}")]
    FenceUnsupported(String),
    /// A value read whole from the store that is not UTF-8: the read succeeded, the bytes
    /// are what is wrong (unlike a store failure).
    #[error("state {key} is not UTF-8")]
    Undecodable { key: String },
    #[error("invalid build movement for {id}: {reason}")]
    InvalidBuildMovement { id: String, reason: &'static str },
    #[error("{0}")]
    Nats(String),
}

fn conflict_text(key: &str, expected: u64) -> String {
    if expected == 0 {
        format!("state {key} already exists")
    } else {
        format!("state {key} is no longer at revision {expected}")
    }
}

pub type Result<T> = std::result::Result<T, BusError>;

/// `HGL_NOTES` keeps notes 14 days (PROTO-2).
pub const NOTES_MAX_AGE: Duration = Duration::from_secs(14 * 86_400);
/// `Nats-Msg-Id` deduplication window (PROTO-9).
pub const NOTES_DUPLICATE_WINDOW: Duration = Duration::from_secs(86_400);
/// Revisions kept per `HGL_STATE` key.
pub const STATE_HISTORY: i64 = 5;
/// A host record expires this long after its last write (§9).
pub const HOSTS_TTL: Duration = Duration::from_secs(120);
/// Revisions kept per `HGL_TREES` key.
pub const TREES_HISTORY: i64 = 1;
/// Revisions kept per `HGL_THREADS` record.
pub const THREADS_HISTORY: i64 = 5;
/// `HGL_OWNER` drops a resent event within this window.
pub const OWNER_DUPLICATE_WINDOW: Duration = Duration::from_secs(86_400);
/// A lease in `HGL_LOCKS` expires this long after its last write (§3).
pub const LOCKS_MAX_AGE: Duration = Duration::from_secs(5 * 60);
/// An `HGL_ENDED` record outlives every note sent before it: the stream's `max_age` and a day.
pub const ENDED_MAX_AGE: Duration = Duration::from_secs(NOTES_MAX_AGE.as_secs() + 86_400);
/// Inbox `ack_wait` (§3); the bridge extends it with `in_progress` (PROTO-8).
pub const INBOX_ACK_WAIT: Duration = Duration::from_secs(300);
/// Inbox `max_deliver` (§3): unlimited. JetStream never drops a note on its own; the bridge
/// counts a note's real failures and dead-letters it to the controller (PROTO-8).
pub const INBOX_MAX_DELIVER: i64 = -1;
/// Largest note payload (the encoded JSON) that is sent or accepted.
pub const MAX_NOTE_BYTES: usize = 1 << 20;
/// Largest value a bucket holds.
pub const MAX_VALUE_BYTES: usize = 1 << 20;
/// `HGL_USAGE_LOG` keeps usage records 35 days, the burn-down history (PROTO-23).
pub const USAGE_MAX_AGE: Duration = Duration::from_secs(35 * 86_400);
/// Attempts [`Bus::append_line`] makes before giving up with [`BusError::Conflict`].
const APPEND_ATTEMPTS: u32 = 200;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_API_PREFIX: &str = "$JS.API";
/// Longest single pull request; longer waits are split so a reconnect is noticed.
const MAX_PULL: Duration = Duration::from_secs(30);
/// Shortest pull expiry worth sending to the server.
const MIN_PULL: Duration = Duration::from_millis(10);
const SHADOW_START: &str = "hgl-shadow-after";
/// JetStream API error code for a missing stream.
const STREAM_NOT_FOUND: &str = "error code 10059";

/// Longest wait for the hub to confirm an ack, nak, term or in-progress.
const SIGNAL_WAIT: Duration = Duration::from_secs(10);
/// Largest batch one stream read asks for.
const READ_BATCH: usize = 256;

/// A read-only snapshot of a durable inbox consumer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InboxInfo {
    pub consumer: String,
    pub filter_subjects: Vec<String>,
    pub ack_floor: u64,
    pub max_ack_pending: i64,
    pub shadow_start: Option<u64>,
}

/// A note read from the stream without an inbox delivery ([`Bus::read_notes`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamNote {
    pub seq: u64,
    /// Broker publication time, in Unix seconds. Synthetic notes have no
    /// broker timestamp. The sender's creation time cannot establish order.
    pub published_at: Option<i64>,
    /// The actual JetStream subject the hub stored this note under.
    pub subject: String,
    /// The `Nats-Msg-Id` header stored with the note, if any.
    pub msg_id: Option<String>,
    pub note: Note,
    signed_sender: bool,
}

impl StreamNote {
    /// Whether intake verified the signature against the configured sender
    /// key, directly or through the coordinator's signed forwarding record.
    pub fn signed_sender(&self) -> bool {
        self.signed_sender
    }

    pub fn new(seq: u64, note: Note) -> Self {
        let subject = note.subject();
        Self {
            seq,
            subject,
            msg_id: None,
            note,
            published_at: None,
            signed_sender: false,
        }
    }

    pub fn with_meta(seq: u64, subject: String, msg_id: Option<String>, note: Note) -> Self {
        Self {
            seq,
            subject,
            msg_id,
            note,
            published_at: None,
            signed_sender: false,
        }
    }
}

/// An unread note's stream sequence and the hub's publish time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize, Serialize)]
pub struct InboxNote {
    pub seq: u64,
    pub published_at: chrono::DateTime<chrono::Utc>,
    /// Whether this note is known to be unread, as of `published_at`. Otherwise it only
    /// bounds the wait: some unread note has waited at least since `published_at`.
    #[serde(default = "known", skip_serializing_if = "is_known")]
    pub known: bool,
}

fn known() -> bool {
    true
}

fn is_known(known: &bool) -> bool {
    *known
}

/// Latest observation recorded by the coordinator's controller inbox watchdog.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize, Serialize)]
pub struct InboxCheck {
    pub checked_at: chrono::DateTime<chrono::Utc>,
    pub result: InboxCheckResult,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum InboxCheckResult {
    Clear,
    Overdue(InboxNote),
    Unavailable,
}

pub fn inbox_check_key(seat: &Seat) -> String {
    format!("coord.inbox.{seat}")
}

/// A caller retaining an input for delivery may discard it only on rejection.
#[derive(Debug, thiserror::Error)]
pub enum NoteSendError {
    #[error(transparent)]
    Rejected(#[from] BusError),
    #[error(transparent)]
    Unconfirmed(BusError),
}

impl NoteSendError {
    fn into_error(self) -> BusError {
        match self {
            Self::Rejected(e) | Self::Unconfirmed(e) => e,
        }
    }
}

/// What a send returned: the stream sequence (the bus receipt id) and whether
/// JetStream dropped it as a duplicate (PROTO-9).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SendReceipt {
    pub seq: u64,
    pub duplicate: bool,
}

/// One `HGL_STATE` value with its revision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StateEntry {
    pub value: String,
    pub revision: u64,
    /// Unix seconds of the write, by the hub's clock.
    pub created: i64,
    /// Unix nanoseconds of the write, by the hub's clock.
    pub created_nanos: i128,
}

/// Inbox consumer settings. [`Default`] is the protocol's (§3); other values
/// are for tests that need a short `ack_wait`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InboxOptions {
    pub ack_wait: Duration,
    pub max_deliver: i64,
    /// The most deliveries handed out and not acknowledged (hgl-ai#1530: a builder bounds
    /// what its queue keeps outstanding). `None` keeps what the durable has, or none for
    /// a new one, so opening an inbox with defaults never lifts a builder's cap.
    pub max_ack_pending: Option<i64>,
}

impl Default for InboxOptions {
    fn default() -> Self {
        InboxOptions {
            ack_wait: INBOX_ACK_WAIT,
            max_deliver: INBOX_MAX_DELIVER,
            max_ack_pending: None,
        }
    }
}

/// Provisioning settings. [`Default`] is the protocol's (§3); a short
/// `locks_max_age` is for tests of lease expiry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProvisionOptions {
    pub locks_max_age: Duration,
}

impl Default for ProvisionOptions {
    fn default() -> Self {
        ProvisionOptions {
            locks_max_age: LOCKS_MAX_AGE,
        }
    }
}

/// Read a hub token file: the contents with surrounding whitespace trimmed,
/// or `None` when the file is empty.
pub fn read_token(path: &Path) -> Result<Option<String>> {
    let text = std::fs::read_to_string(path).map_err(|source| BusError::Token {
        path: path.display().to_string(),
        source,
    })?;
    let token = text.trim();
    Ok((!token.is_empty()).then(|| token.to_string()))
}

/// A connection to the hub.
pub struct Bus {
    #[cfg(feature = "integration-tests")]
    pause: Mutex<Option<state::WritePause>>,
    client: async_nats::Client,
    js: jetstream::Context,
    api_prefix: &'static str,
    uses_nkey: bool,
    cred_role: Option<String>,
    note_sender: Option<Seat>,
    note_signer: Option<Box<nkeys::KeyPair>>,
    bridge_signer: Option<Box<nkeys::KeyPair>>,
    /// Dedicated `controller-bridge` hub connection for durable release decisions (hgl-ai#764).
    release_authority: Option<Arc<Bus>>,
    /// Isolated Ed25519 signer for durable release decisions on legacy shared-token hubs (hgl-ai#764).
    release_signer: Option<Arc<nkeys::KeyPair>>,
    /// Public verification key for records persisted before a release-key rotation.
    previous_release: Option<(u64, Box<nkeys::KeyPair>)>,
    intake: Arc<Intake>,
    url: String,
    who: String,
    /// The hub's permissions violations on this connection, newest last (a few kept).
    denied: Arc<Mutex<Vec<String>>>,
    /// Woken on each violation, so a refused publish fails at once.
    denied_tick: Arc<tokio::sync::Notify>,
    #[cfg(feature = "integration-tests")]
    connected: tokio::sync::watch::Sender<u64>,
    scoped_api: OnceCell<&'static str>,
    // Allocate each store on first use. Futures that own a Bus carry all twelve cells.
    state: OnceCell<Box<kv::Store>>,
    verdicts: OnceCell<Box<kv::Store>>,
    hosts: OnceCell<Box<kv::Store>>,
    trees: OnceCell<Box<kv::Store>>,
    locks: OnceCell<Box<kv::Store>>,
    ended: OnceCell<Box<kv::Store>>,
    threads: OnceCell<Box<kv::Store>>,
    metrics: OnceCell<Box<kv::Store>>,
    console: OnceCell<Box<kv::Store>>,
    slack: OnceCell<Box<kv::Store>>,
    usage: OnceCell<Box<kv::Store>>,
    build: OnceCell<Box<kv::Store>>,
    timers: OnceCell<Box<kv::Store>>,
    /// The id of the server [`Bus::fence_check`] last passed on; a subject-fenced write is
    /// made only while the connection is on it (a reconnect may land on another server).
    fence_checked: Mutex<Option<String>>,
    /// The id of the server a stream-level fence check (`Nats-Expected-Last-Sequence`) last
    /// passed on; checked again after reconnecting to another server.
    stream_fence_checked: Mutex<Option<String>>,
}

mod connect;
mod hosts;
pub use hosts::{DeployCheck, Registry, TreeEntry};
mod leases;
pub use leases::{LeaseTiming, LockSnapshot, QueueWrite};
pub use state::StateWatch;
pub mod main_node;
mod note_auth;
mod notes;
use notes::NoteFence;
pub use notes::{NotePosition, NotesRetention};
pub mod relabel;
use note_auth::Intake;
pub mod power;
mod precheck;
pub use precheck::QueuedRun;
mod provision;
mod state;
mod verdicts;

// These native subjects are tried before the imported account routes. Keep the
// violations for guarded() even when their warning is suppressed.
fn expected_precheck_probe_denial(message: &str) -> bool {
    [
        format!("\"$JS.API.DIRECT.GET.KV_{KV_PRECHECK}.$KV.{KV_PRECHECK}.rules\""),
        format!("\"$KV.{KV_PRECHECK}.rules\""),
    ]
    .iter()
    .any(|subject| message.contains(subject))
}

impl Bus {
    /// Observe connections across a live test server restart.
    #[cfg(feature = "integration-tests")]
    pub fn connections(&self) -> tokio::sync::watch::Receiver<u64> {
        self.connected.subscribe()
    }

    async fn open(url: &str, cred: Option<Credential>, name: String) -> Result<Bus> {
        let denied: Arc<Mutex<Vec<String>>> = Arc::default();
        let denied_tick = Arc::new(tokio::sync::Notify::new());
        let seen = denied.clone();
        let tick = denied_tick.clone();
        let probe = format!("{HUB_API_PREFIX}.INFO");
        let quoted_probe = format!("\"{probe}\"");
        #[cfg(feature = "integration-tests")]
        let connected = tokio::sync::watch::channel(0_u64).0;
        #[cfg(feature = "integration-tests")]
        let connections = connected.clone();
        let mut opts = async_nats::ConnectOptions::new()
            .name(name)
            .connection_timeout(CONNECT_TIMEOUT)
            .event_callback(move |ev| {
                #[cfg(feature = "integration-tests")]
                if matches!(ev, async_nats::Event::Connected) {
                    connections.send_modify(|n| *n += 1);
                }
                let seen = seen.clone();
                let tick = tick.clone();
                let quoted_probe = quoted_probe.clone();
                async move {
                    if let async_nats::Event::ServerError(async_nats::ServerError::Other(m)) = &ev
                        && m.to_ascii_lowercase().contains("permissions violation")
                    {
                        if !m.contains(&quoted_probe)
                            && !m.contains(
                                "JS.HUB.API.DIRECT.GET.KV_HGL_PRECHECK_REQUESTS.$KV.HGL_PRECHECK_REQUESTS.precheck.request.0000000000000000000000000000000000000000.probe",
                            )
                            && !expected_precheck_probe_denial(m)
                            && !m.contains(
                                "JS.HUB.API.DIRECT.GET.KV_HGL_SCREEN.$KV.HGL_SCREEN.rule._ids",
                            )
                            && !m.contains(
                                "JS.HUB.API.DIRECT.GET.KV_HGL_CAPS.$KV.HGL_CAPS.cap.probe",
                            )
                            && !m.contains(
                                "JS.HUB.API.DIRECT.GET.KV_HGL_STATE.$KV.HGL_STATE.decisions.log",
                            )
                            && !m.contains(
                                "JS.HUB.API.DIRECT.GET.KV_HGL_STATE.$KV.HGL_STATE.inbox.release.",
                            )
                        {
                            tracing::warn!("hub: {m}");
                        }
                        if let Ok(mut d) = seen.lock() {
                            d.push(m.clone());
                            let n = d.len();
                            if n > 16 {
                                d.drain(..n - 16);
                            }
                        }
                        tick.notify_waiters();
                    }
                }
            });
        let who = cred
            .as_ref()
            .map_or_else(|| "no credential".to_string(), Credential::describe);
        // A hub user may subscribe to its own inbox prefix only (hgl-ai#111).
        if let Some(p) = cred.as_ref().and_then(Credential::inbox_prefix) {
            opts = opts.custom_inbox_prefix(p);
        }
        let uses_nkey = matches!(cred, Some(Credential::Nkey { .. }));
        let note_sender = match &cred {
            Some(Credential::Nkey {
                user: Some(user), ..
            }) => Seat::new(user.clone()).ok(),
            _ => None,
        };
        let cred_role = cred.as_ref().and_then(Credential::role).map(str::to_string);
        let note_signer = match &cred {
            Some(Credential::Nkey { seed, .. }) => Some(
                nkeys::KeyPair::from_seed(seed)
                    .map(Box::new)
                    .map_err(|_| BusError::Nats("invalid hub user NKey".into()))?,
            ),
            _ => None,
        };
        match cred {
            Some(Credential::Token(t)) => opts = opts.token(t),
            Some(Credential::Nkey { seed, .. }) => opts = opts.nkey(seed),
            None => {}
        }
        let client = opts.connect(url).await.map_err(|e| BusError::Unreachable {
            url: url.to_string(),
            reason: e.to_string(),
        })?;
        let mut bus = Bus {
            #[cfg(feature = "integration-tests")]
            pause: Mutex::new(None),
            js: jetstream::new(client.clone()),
            client,
            api_prefix: DEFAULT_API_PREFIX,
            uses_nkey,
            cred_role,
            note_sender,
            note_signer,
            bridge_signer: None,
            release_authority: None,
            release_signer: None,
            previous_release: None,
            intake: Arc::default(),
            url: url.to_string(),
            who,
            denied,
            denied_tick,
            #[cfg(feature = "integration-tests")]
            connected,
            scoped_api: OnceCell::new(),
            state: OnceCell::new(),
            fence_checked: Mutex::new(None),
            stream_fence_checked: Mutex::new(None),
            verdicts: OnceCell::new(),
            hosts: OnceCell::new(),
            trees: OnceCell::new(),
            locks: OnceCell::new(),
            ended: OnceCell::new(),
            threads: OnceCell::new(),
            metrics: OnceCell::new(),
            console: OnceCell::new(),
            slack: OnceCell::new(),
            usage: OnceCell::new(),
            build: OnceCell::new(),
            timers: OnceCell::new(),
        };
        // A legacy user may be refused the probe, and an admin in HUB has no import.
        let imported = jetstream::with_prefix(bus.client.clone(), HUB_API_PREFIX);
        let answered = bus
            .guarded(&probe, async {
                tokio::time::timeout(CONNECT_TIMEOUT, imported.query_account())
                    .await
                    .map_err(|e| nats("probing the hub API", e))?
                    .map_err(|e| nats("probing the hub API", e))
            })
            .await;
        if answered.is_ok() {
            bus.js = imported;
            bus.api_prefix = HUB_API_PREFIX;
        }
        Ok(bus)
    }

    /// Attach a dedicated `controller-bridge` connection for durable release decisions
    /// (hgl-ai#764), keeping release write authority separate from ordinary seat turns.
    pub fn with_release_authority(mut self, authority: Bus) -> Self {
        self.release_authority = Some(Arc::new(authority));
        self
    }

    /// Attach an isolated Ed25519 NKey signer for durable release decisions on legacy
    /// shared-token hubs (hgl-ai#764), keeping release signing separate from turn credentials.
    pub fn with_release_signer(mut self, signer: nkeys::KeyPair) -> Self {
        self.release_signer = Some(Arc::new(signer));
        self
    }

    /// Whether this connection authenticated with an NKey hub user credential.
    pub fn uses_nkey(&self) -> bool {
        self.uses_nkey
    }

    /// The hub role named in this connection's NKey credential, if any.
    pub fn credential_role(&self) -> Option<&str> {
        self.cred_role.as_deref()
    }

    /// Prove this connection is the hub admin with a read-only request only that account
    /// may make. The credential's role label alone is not authority.
    pub async fn require_hub_admin(&self) -> Result<()> {
        if !self.uses_nkey || self.credential_role() != Some("admin") {
            return Err(BusError::Nats(
                "hub administrator credential required".into(),
            ));
        }
        let subject = self.api_subject("STREAM.LIST");
        self.guarded(&subject, async {
            let mut streams = self.js.streams();
            match streams.next().await {
                Some(Err(e)) => Err(nats("checking the hub administrator grant", e)),
                Some(Ok(_)) | None => Ok(()),
            }
        })
        .await
    }

    /// Can restricted intake verify a note from this sender for this repository?
    /// Shared intake returns None. A positive answer predicts eligibility only,
    /// never the authenticity of a particular note.
    pub fn permits_note_sender(&self, repo: &str, sender: &Seat) -> Option<bool> {
        self.intake.permits_sender(repo, sender)
    }

    /// Names the rules by which this connection accepts notes. A page skips a refused note,
    /// so a reader that keeps its place starts again when they change.
    pub fn intake_id(&self) -> String {
        self.intake.id()
    }

    /// Would restricted intake accept a direct note signed by this connection?
    /// Shared intake requires the caller to verify its own publisher bindings.
    pub fn permits_own_note_sender(&self, repo: &str, sender: &Seat) -> Option<bool> {
        let Some(public) = self.nkey_public() else {
            return Some(false);
        };
        self.intake.permits_signer(repo, sender, &public)
    }

    /// The public NKey of this connection's hub credential, if connected via NKey.
    pub fn nkey_public(&self) -> Option<String> {
        self.note_signer.as_deref().map(nkeys::KeyPair::public_key)
    }

    /// Ordinary note sender for this client. This is a name, not proof of
    /// authorship. Restricted receivers verify the signature independently.
    pub fn note_sender(&self) -> Option<&Seat> {
        self.note_sender.as_ref()
    }

    /// The coordinator accepted on `hgl.notes.build-recovery.*`, if configured with valid syntax.
    pub fn coord_seat(&self) -> Option<&Seat> {
        self.intake.coord()
    }

    /// Override the configured coordinator seat for connections opened without a `Config`.
    pub fn with_coord_seat(mut self, coord: Seat) -> Self {
        let mut intake = (*self.intake).clone();
        intake.set_coord(coord);
        self.intake = Arc::new(intake);
        self
    }

    fn api_subject(&self, suffix: &str) -> String {
        format!("{}.{suffix}", self.api_prefix)
    }

    fn kv_subject(&self, bucket: &str, key: &str) -> String {
        let subject = format!("$KV.{bucket}.{key}");
        if self.api_prefix == HUB_API_PREFIX {
            self.api_subject(&subject)
        } else {
            subject
        }
    }

    fn uses_local_nkey_api(&self) -> bool {
        self.uses_nkey && self.api_prefix == DEFAULT_API_PREFIX
    }

    /// Take a recorded violation for `subject`, if the hub reported one.
    fn take_denied(&self, subject: &str) -> bool {
        let Ok(mut d) = self.denied.lock() else {
            return false;
        };
        let quoted = format!("\"{subject}\"");
        match d.iter().position(|m| m.contains(&quoted)) {
            Some(i) => {
                d.remove(i);
                true
            }
            None => false,
        }
    }

    /// `err`, unless the hub reported a permissions violation for `subject`: then
    /// [`BusError::Denied`].
    pub(crate) fn denied_or(&self, subject: &str, err: BusError) -> BusError {
        if self.take_denied(subject) {
            self.denial(subject)
        } else {
            err
        }
    }

    fn denial(&self, subject: &str) -> BusError {
        BusError::Denied {
            subject: subject.to_string(),
            who: self.who.clone(),
        }
    }

    /// Run a publish to `subject`, failing at once with [`BusError::Denied`] when the hub
    /// reports a permissions violation for it, instead of waiting out the reply timeout.
    pub(crate) async fn guarded<T>(
        &self,
        subject: &str,
        fut: impl std::future::Future<Output = Result<T>>,
    ) -> Result<T> {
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
            r = fut => r.map_err(|e| self.denied_or(subject, e)),
            () = refused => Err(self.denial(subject)),
        }
    }

    async fn publish_note(
        &self,
        note: &Note,
        msg_id: &str,
        expected: Option<NoteFence<'_>>,
        origin: Option<(&Seat, &str)>,
    ) -> Result<SendReceipt> {
        self.publish_tracked(note, note.subject(), msg_id, expected, origin)
            .await
            .map_err(NoteSendError::into_error)
    }

    /// As [`Self::send`], preserving whether an error leaves delivery possible.
    pub async fn send_tracked(
        &self,
        note: &Note,
    ) -> std::result::Result<SendReceipt, NoteSendError> {
        self.publish_tracked(note, note.subject(), &note.msg_id(), None, None)
            .await
    }

    /// Publish a terminal receipt under the builder role's grant. Never fall
    /// back to an ordinary subject if that grant is missing.
    pub async fn send_builder_receipt(&self, note: &Note, msg_id: &str) -> Result<SendReceipt> {
        hgl_ai_proto::build::validate_protected_builder_receipt(note).map_err(BusError::Nats)?;
        self.publish_tracked(note, note.recipient.builder_subject(), msg_id, None, None)
            .await
            .map_err(NoteSendError::into_error)
    }

    async fn publish_tracked(
        &self,
        note: &Note,
        subject: String,
        msg_id: &str,
        expected: Option<NoteFence<'_>>,
        origin: Option<(&Seat, &str)>,
    ) -> std::result::Result<SendReceipt, NoteSendError> {
        let payload = encode_note(note)?;
        let mut publish = Publish::build().message_id(msg_id);
        if let Some(key) = &self.note_signer {
            publish = publish.header(
                note_auth::SIGNATURE,
                note_auth::sign(
                    key,
                    msg_id,
                    chrono::Utc::now().timestamp(),
                    &payload,
                    origin,
                )?,
            );
            if let Some((_, public)) = origin {
                publish = publish.header(note_auth::ORIGINAL_KEY, public);
            } else if matches!(
                note.kind,
                hgl_ai_proto::Kind::Ready | hgl_ai_proto::Kind::Receipt
            ) {
                publish = publish.header(note_auth::SIGNER, key.public_key());
            }
        }
        publish = publish.payload(payload.into());
        match expected {
            Some(NoteFence::Subject(seq)) => publish = publish.expected_last_subject_sequence(seq),
            Some(NoteFence::Stream(position)) => {
                publish = publish
                    .expected_last_sequence(position.after)
                    .expected_last_message_id(&position.marker_id);
            }
            None => {}
        }
        #[cfg(feature = "integration-tests")]
        self.before_write(&subject).await;
        // Once the client accepts the publish, losing or failing to decode
        // its ack is ambiguous. An explicit server rejection is conclusive.
        let mut submitted = false;
        let ack = self
            .guarded(&subject, async {
                let pending = self
                    .js
                    .send_publish(subject.clone(), publish)
                    .await
                    .map_err(|e| publish_error(&subject, e))?;
                submitted = true;
                pending.await.map_err(|e| {
                    use std::error::Error as _;
                    if let Some(NoteFence::Stream(position)) = expected
                        && matches!(
                            e.kind(),
                            jetstream::context::PublishErrorKind::WrongLastSequence
                                | jetstream::context::PublishErrorKind::WrongLastMessageId
                        )
                    {
                        submitted = false;
                        return BusError::Conflict {
                            key: STREAM_NOTES.into(),
                            expected: position.after,
                        };
                    }
                    if e.kind() == jetstream::context::PublishErrorKind::StreamNotFound
                        || e.source()
                            .is_some_and(|cause| cause.is::<jetstream::Error>())
                    {
                        submitted = false;
                    }
                    publish_error(&subject, e)
                })
            })
            .await
            .map_err(|e| {
                if submitted && !matches!(e, BusError::Denied { .. }) {
                    NoteSendError::Unconfirmed(e)
                } else {
                    NoteSendError::Rejected(e)
                }
            })?;
        Ok(SendReceipt {
            seq: ack.sequence,
            duplicate: ack.duplicate,
        })
    }

    async fn configure_inbox(
        &self,
        seat: &Seat,
        opts: InboxOptions,
        controller: Option<&Seat>,
    ) -> Result<jetstream::consumer::Consumer<pull::Config>> {
        let mut filters = vec![
            seat.subject(),
            seat.owner_subject(),
            seat.screen_subject(),
            seat.builder_subject(),
            seat.build_recovery_subject(),
            seat.deploy_subject(),
            Seat::broadcast().subject(),
        ];
        if let Some(controller) = controller {
            filters.extend([
                controller.subject(),
                controller.owner_subject(),
                controller.builder_subject(),
                controller.build_recovery_subject(),
                controller.deploy_subject(),
            ]);
        }
        let stream = self
            .js
            .get_stream(STREAM_NOTES)
            .await
            .map_err(|e| missing(&format!("stream {STREAM_NOTES}"), e))?;
        let previous = match stream.consumer_info(seat.consumer()).await {
            Ok(info) => Some(info),
            Err(e) if e.kind() == jetstream::context::ConsumerInfoErrorKind::NotFound => None,
            Err(e) => return Err(nats(&format!("reading the inbox of {seat}"), e)),
        };
        let mut metadata = std::collections::HashMap::new();
        if let Some(controller) = controller {
            let previous_start = match &previous {
                Some(info)
                    if info.config.filter_subjects.contains(&controller.subject())
                        && info
                            .config
                            .filter_subjects
                            .contains(&controller.owner_subject()) =>
                {
                    shadow_start(&info.config)
                }
                _ => None,
            };
            // JetStream keeps the existing delivery policy when a durable is updated.
            // Store the activation sequence with its filters so re-provisioning and
            // restarts retain the same floor.
            let start = previous_start.unwrap_or(stream.cached_info().state.last_sequence);
            metadata.insert(SHADOW_START.to_owned(), start.to_string());
        }
        let max_ack_pending = match (controller, opts.max_ack_pending) {
            (Some(_), _) => 1,
            (None, Some(cap)) => cap,
            // Updated in place: the durable keeps its pending deliveries and ack floor.
            (None, None) => previous
                .as_ref()
                .map_or(-1, |info| info.config.max_ack_pending),
        };
        let consumer = stream
            .create_consumer(pull::Config {
                durable_name: Some(seat.consumer()),
                description: Some(format!("inbox of seat {seat}")),
                deliver_policy: DeliverPolicy::All,
                ack_policy: AckPolicy::Explicit,
                ack_wait: opts.ack_wait,
                max_deliver: opts.max_deliver,
                // Shadow intake advances one note at a time. Other inboxes hold
                // the complete backlog while choosing a turn, unless capped.
                max_ack_pending,
                filter_subjects: filters,
                metadata,
                ..Default::default()
            })
            .await
            .map_err(|e| nats(&format!("opening the inbox of {seat}"), e))?;
        if previous.is_some() {
            let info = consumer.cached_info();
            tracing::info!(
                target: "hgl_ai_bus::inbox",
                consumer = %seat.consumer(),
                ack_floor = info.ack_floor.stream_sequence,
                shadow_start = ?shadow_start(&info.config),
                filter_subjects = ?info.config.filter_subjects,
                "updated durable consumer in place"
            );
        }
        Ok(consumer)
    }

    async fn read(
        &self,
        subjects: Vec<String>,
        from: u64,
        max: usize,
        wait: Duration,
        broadcast_start: Option<OffsetDateTime>,
        msg_id: Option<&str>,
    ) -> Result<(Vec<StreamNote>, Option<u64>)> {
        let (notes, last) =
            Box::pin(self.read_ids(subjects, from, max, wait, broadcast_start, msg_id)).await?;
        Ok((notes.into_iter().map(|(n, _)| n).collect(), last))
    }

    async fn read_ids(
        &self,
        subjects: Vec<String>,
        from: u64,
        max: usize,
        wait: Duration,
        broadcast_start: Option<OffsetDateTime>,
        msg_id: Option<&str>,
    ) -> Result<(Vec<(StreamNote, Option<String>)>, Option<u64>)> {
        let mut out = Vec::new();
        if max == 0 || subjects.is_empty() {
            return Ok((out, None));
        }
        let stream = self
            .js
            .get_stream(STREAM_NOTES)
            .await
            .map_err(|e| missing(&format!("stream {STREAM_NOTES}"), e))?;
        let config = pull::Config {
            description: Some("hgl-ai reader".to_string()),
            deliver_policy: DeliverPolicy::ByStartSequence {
                start_sequence: from.max(1),
            },
            ack_policy: AckPolicy::None,
            filter_subjects: subjects,
            inactive_threshold: READER_IDLE,
            memory_storage: true,
            ..Default::default()
        };
        let reader = reader::open(&stream, config)
            .await
            .map_err(|e| nats("opening a stream reader", e))?;
        let mut last = None;
        let read = self
            .read_with(
                &reader,
                max,
                wait,
                &mut out,
                &mut last,
                broadcast_start,
                msg_id,
            )
            .await;
        // NKey readers expire after READER_IDLE. Role imports and single-account
        // seat grants both omit consumer deletion.
        if !self.uses_nkey && self.api_prefix == DEFAULT_API_PREFIX {
            let name = &reader.cached_info().name;
            let subject = self.api_subject(&format!("CONSUMER.DELETE.{STREAM_NOTES}.{name}"));
            if let Err(e) = self
                .guarded(&subject, async {
                    stream
                        .delete_consumer(name)
                        .await
                        .map_err(|e| nats("deleting a stream reader", e))
                })
                .await
            {
                tracing::debug!("deleting the stream reader {name}: {e}");
            }
        }
        read.map(|()| (out, last))
    }

    /// Read up to `max` eligible messages (malformed ones count, and are skipped);
    /// `last` is the stream sequence of the last eligible message read.
    #[allow(clippy::too_many_arguments)]
    async fn read_with(
        &self,
        reader: &jetstream::consumer::PullConsumer,
        max: usize,
        wait: Duration,
        out: &mut Vec<(StreamNote, Option<String>)>,
        last: &mut Option<u64>,
        broadcast_start: Option<OffsetDateTime>,
        msg_id: Option<&str>,
    ) -> Result<()> {
        let deadline = Instant::now().checked_add(wait);
        let mut seen = 0;
        // Wait for the first, as an inbox fetch does; then read what is there without waiting.
        loop {
            let remaining = match deadline {
                Some(d) => d.saturating_duration_since(Instant::now()),
                None => MAX_PULL,
            };
            if remaining < MIN_PULL {
                break;
            }
            let batch = reader
                .batch()
                .max_messages(1)
                .expires(remaining.min(MAX_PULL))
                .messages()
                .await
                .map_err(|e| nats("reading the stream", e))?;
            let (_, n) = take_read(&self.intake, batch, out, last, broadcast_start, msg_id).await?;
            seen += n;
            if n > 0 {
                break;
            }
        }
        while seen < max {
            let batch = reader
                .fetch()
                .max_messages((max - seen).min(READ_BATCH))
                .messages()
                .await
                .map_err(|e| nats("reading the stream", e))?;
            let (received, n) =
                take_read(&self.intake, batch, out, last, broadcast_start, msg_id).await?;
            if !received {
                break;
            }
            seen += n;
        }
        Ok(())
    }

    async fn store<'a>(
        &self,
        cell: &'a OnceCell<Box<kv::Store>>,
        bucket: &str,
    ) -> Result<&'a kv::Store> {
        // Every bucket read and write awaits this. Boxing the one-time open
        // keeps its ~3.6 KiB out of each caller's future and debug poll frame.
        cell.get_or_try_init(|| {
            Box::pin(async {
                self.guarded(
                    &self.api_subject(&format!("STREAM.INFO.KV_{bucket}")),
                    async {
                        self.js
                            .get_key_value(bucket)
                            .await
                            .map(Box::new)
                            .map_err(|e| {
                                if is_unreachable_kv_open(&e) {
                                    BusError::Unreachable {
                                        url: self.url.clone(),
                                        reason: format!("opening bucket {bucket}: {e}"),
                                    }
                                } else {
                                    missing(&format!("bucket {bucket}"), e)
                                }
                            })
                    },
                )
                .await
            })
        })
        .await
        .map(Box::as_ref)
    }
}

/// Whether a JetStream request error failed because the hub timed out or had no
/// responders (exit 10 `Unreachable`), rather than a permanent server or key error.
pub(crate) fn is_unreachable_request(err: &(dyn std::error::Error + 'static)) -> bool {
    let mut cur: Option<&(dyn std::error::Error + 'static)> = Some(err);
    while let Some(e) = cur {
        if let Some(req) = e.downcast_ref::<jetstream::context::RequestError>() {
            return matches!(
                req.kind(),
                jetstream::context::RequestErrorKind::TimedOut
                    | jetstream::context::RequestErrorKind::NoResponders
            );
        }
        cur = e.source();
    }
    false
}

/// Whether opening a KV bucket failed because the hub request timed out or had no
/// responders (exit 10 `Unreachable`), rather than because the bucket is absent.
fn is_unreachable_kv_open(err: &jetstream::context::KeyValueError) -> bool {
    is_unreachable_request(err)
}

/// A seat's durable inbox consumer (`inbox-<seat>`).
pub struct Inbox {
    intake: Arc<Intake>,
    seat: Seat,
    consumer: jetstream::consumer::PullConsumer,
    client: async_nats::Client,
    js: jetstream::Context,
    startup: startup::Startup,
    /// Deliveries outstanding when the inbox opened (hgl-ai#1530).
    opened_pending: u64,
    allow_unknown: bool,
    bind_releases: bool,
}

fn shadow_start(config: &jetstream::consumer::Config) -> Option<u64> {
    config.metadata.get(SHADOW_START)?.parse().ok()
}

impl Inbox {
    /// A headless controller persists release decisions even for taskless notes.
    pub fn bind_release_decisions(&mut self) {
        self.bind_releases = true;
    }

    pub fn allow_unknown_kinds(&mut self) {
        self.allow_unknown = true;
    }

    /// Turn one message into a delivery, skipping old broadcasts and terminating malformed notes.
    async fn accept(
        &self,
        msg: jetstream::Message,
        generation: &mut Option<i128>,
    ) -> Result<Option<Delivery>> {
        let info = msg
            .info()
            .map_err(|e| nats("reading message metadata", e))?;
        let seq = info.stream_sequence;
        if self.seat.is_screen()
            && shadow_start(&self.consumer.cached_info().config).is_some_and(|start| seq <= start)
            && self.consumer.cached_info().config.max_ack_pending == 1
        {
            msg.double_ack()
                .await
                .map_err(|e| nats("skipping pre-activation shadow intake", e))?;
            return Ok(None);
        }
        if broadcast_before(&msg, &info, self.consumer.cached_info().created) {
            msg.double_ack()
                .await
                .map_err(|e| nats(&format!("skipping old broadcast {seq}"), e))?;
            return Ok(None);
        }
        let delivered = u64::try_from(info.delivered).unwrap_or(0);
        let subject = msg.subject.to_string();
        let msg_id = msg
            .headers
            .as_ref()
            .and_then(|h| h.get(async_nats::header::NATS_MESSAGE_ID))
            .map(|v| v.as_str().to_string());
        match self.intake.parse_delivery(
            self.allow_unknown,
            &subject,
            &msg.payload,
            msg.headers.as_ref(),
            info.published.unix_timestamp(),
        ) {
            Ok(note) => {
                // Even taskless controller deliveries can acquire durable ACK
                // decisions. The screen uses a shadow inbox without stream info.
                let mut stream_created = 0;
                if !self.seat.is_screen()
                    && (self.bind_releases || note.task().is_some() || note.kind.ends_task())
                {
                    // One pull batch belongs to one consumer on one stream.
                    if generation.is_none() {
                        let stream = self
                            .js
                            .get_stream(STREAM_NOTES)
                            .await
                            .map_err(|e| missing(STREAM_NOTES, e))?;
                        *generation = Some(stream.cached_info().created.unix_timestamp_nanos());
                    }
                    stream_created = generation.unwrap();
                    if info.published.unix_timestamp_nanos() < stream_created {
                        return Err(BusError::Nats(
                            "notes stream changed during delivery".into(),
                        ));
                    }
                }
                Ok(Some(Delivery {
                    stream_created,
                    seq,
                    delivered,
                    subject,
                    msg_id,
                    note,
                    published_at: chrono::DateTime::from_timestamp(
                        info.published.unix_timestamp(),
                        info.published.nanosecond(),
                    )
                    .expect("JetStream timestamp is in range"),
                    handle: Some(Handle {
                        js: self.js.clone(),
                        msg,
                        client: self.client.clone(),
                    }),
                }))
            }
            Err(reason) => {
                if self.seat.is_screen() {
                    tracing::warn!(seq, "terminating malformed screen intake");
                } else {
                    tracing::warn!(seat = %self.seat, seq, "terminating a malformed note: {reason}");
                }
                msg.ack_with(AckKind::Term)
                    .await
                    .map_err(|e| nats("terminating a malformed note", e))?;
                self.client
                    .flush()
                    .await
                    .map_err(|e| nats("terminating a malformed note", e))?;
                Ok(None)
            }
        }
    }
}

/// Collect a stream reader batch. Return whether it held any messages and how many were eligible.
async fn take_read(
    intake: &Intake,
    mut batch: pull::Batch,
    out: &mut Vec<(StreamNote, Option<String>)>,
    last: &mut Option<u64>,
    broadcast_start: Option<OffsetDateTime>,
    msg_id: Option<&str>,
) -> Result<(bool, usize)> {
    let mut received = false;
    let mut n = 0;
    while let Some(m) = batch.next().await {
        let msg = m.map_err(|e| nats("reading the stream", e))?;
        received = true;
        let info = msg
            .info()
            .map_err(|e| nats("reading message metadata", e))?;
        if broadcast_start.is_some_and(|start| broadcast_before(&msg, &info, start)) {
            continue;
        }
        n += 1;
        let seq = info.stream_sequence;
        *last = Some(last.map_or(seq, |l| l.max(seq)));
        let id = msg
            .headers
            .as_ref()
            .and_then(|h| h.get(async_nats::header::NATS_MESSAGE_ID))
            .map(|v| v.as_str().to_string());
        if msg_id.is_some_and(|want| id.as_deref() != Some(want)) {
            continue;
        }
        let subject = msg.subject.to_string();
        match intake.parse_with_provenance(
            false,
            &subject,
            &msg.payload,
            msg.headers.as_ref(),
            info.published.unix_timestamp(),
        ) {
            Ok((note, signed_sender)) => out.push((
                StreamNote {
                    seq,
                    published_at: Some(info.published.unix_timestamp()),
                    subject,
                    msg_id: id.clone(),
                    note,
                    signed_sender,
                },
                id,
            )),
            Err(why) => tracing::debug!(seq, "skipping a malformed note: {why}"),
        }
    }
    Ok((received, n))
}

fn check_inbox_seat(seat: &Seat) -> Result<()> {
    if seat.is_broadcast() {
        return Err(BusError::Nats(format!(
            "`{BROADCAST}` is the broadcast address; it has no inbox"
        )));
    }
    Ok(())
}

/// Use the hub's stored publish time and consumer creation time, independent of sender clocks.
fn broadcast_before(
    msg: &jetstream::Message,
    info: &jetstream::message::Info<'_>,
    start: OffsetDateTime,
) -> bool {
    info.published < start
        && msg.subject.as_str().rsplit_once('.') == Some((SUBJECT_PREFIX, BROADCAST))
}

/// Check that the finished envelope fits the note stream.
pub fn check_note(note: &Note) -> Result<()> {
    encode_note(note).map(|_| ())
}

fn encode_note(note: &Note) -> Result<Vec<u8>> {
    note.validate()?;
    let payload = serde_json::to_vec(note).map_err(|e| nats("encoding the note", e))?;
    if payload.len() > MAX_NOTE_BYTES {
        return Err(BusError::Nats(format!(
            "the note is {} bytes encoded; the limit is {MAX_NOTE_BYTES}",
            payload.len()
        )));
    }
    Ok(payload)
}

/// Parse and check one inbox payload; the error says why it is rejected. The subject is
/// the one the hub stored it under, which only a publisher allowed on it can choose:
/// - `hgl.notes.owner.<recipient>` requires sender `owner` (OWN-5).
/// - `hgl.notes.screen.<recipient>` requires sender `screen` (PROTO-20).
/// - `hgl.notes.builder.<recipient>` requires sender `builder-<label>` and kind `receipt`
///   (valid terminal builder summary) or `note` (builder refusal alert) (hgl-ai#1383).
/// - `hgl.notes.build-recovery.<recipient>` requires sender `coord_seat`, kind `receipt`,
///   and a valid `BuildRecovery` envelope (hgl-ai#1383).
/// - Ordinary `hgl.notes.<recipient>` rejects `owner` and `screen` and retains prior
///   compatibility behavior for other senders until B2c.5.
fn parse_note(
    subject: &str,
    payload: &[u8],
    coord: Option<&Seat>,
) -> std::result::Result<Note, String> {
    parse_delivery_note(subject, payload, false, coord)
}

fn parse_delivery_note(
    subject: &str,
    payload: &[u8],
    allow_unknown: bool,
    coord: Option<&Seat>,
) -> std::result::Result<Note, String> {
    if payload.len() > MAX_NOTE_BYTES {
        return Err(format!(
            "{} bytes, over the {MAX_NOTE_BYTES} byte limit",
            payload.len()
        ));
    }
    let mut note: Note = serde_json::from_slice(payload).map_err(|e| format!("not a note: {e}"))?;
    note.validate_delivery(allow_unknown)
        .map_err(|e| e.to_string())?;
    if subject
        .strip_prefix(hgl_ai_proto::BUILDER_NOTES_PREFIX)
        .is_some_and(|rest| rest.starts_with('.'))
    {
        if note.recipient.is_broadcast() || subject != note.recipient.builder_subject() {
            return Err(format!(
                "recipient {} does not match builder subject {subject}",
                note.recipient
            ));
        }
        if !hgl_ai_proto::build::is_builder_inbox(&note.sender) {
            return Err(format!(
                "sender {} on {subject}: builder notes require a builder-<label> sender",
                note.sender
            ));
        }
        match note.kind {
            hgl_ai_proto::Kind::Receipt => {
                hgl_ai_proto::build::validate_protected_builder_receipt(&note)?;
            }
            hgl_ai_proto::Kind::Note => {
                if !hgl_ai_proto::build::may_receive_receipts(&note.recipient) {
                    return Err(format!(
                        "recipient {} on {subject}: builder alerts go to a seat",
                        note.recipient
                    ));
                }
            }
            other => {
                return Err(format!(
                    "kind {other} on {subject}: builder notes allow only receipt or note"
                ));
            }
        }
        return Ok(note);
    }
    if subject
        .strip_prefix(hgl_ai_proto::BUILD_RECOVERY_NOTES_PREFIX)
        .is_some_and(|rest| rest.starts_with('.'))
    {
        if note.recipient.is_broadcast() || subject != note.recipient.build_recovery_subject() {
            return Err(format!(
                "recipient {} does not match build-recovery subject {subject}",
                note.recipient
            ));
        }
        let coord = coord.ok_or("build-recovery notes require a valid github.coord_seat")?;
        if note.sender != *coord
            || note.sender.is_reserved()
            || hgl_ai_proto::build::is_build_address(&note.sender)
        {
            return Err(format!(
                "sender {} on {subject}: build-recovery notes require coordinator seat {coord}",
                note.sender
            ));
        }
        if note.kind != hgl_ai_proto::Kind::Receipt {
            return Err(format!(
                "kind {} on {subject}: build-recovery notes require kind receipt",
                note.kind
            ));
        }
        let recovery: hgl_ai_proto::build::BuildRecovery =
            serde_json::from_str(note.body.trim())
                .map_err(|_| format!("invalid build-recovery payload on {subject}"))?;
        recovery.check(&note)?;
        return Ok(note);
    }
    if subject == note.recipient.deploy_subject() {
        if note.recipient.is_broadcast()
            || note.sender.as_str() != hgl_ai_proto::host::DEPLOY_SCHEDULE
            || note.kind != hgl_ai_proto::Kind::Note
        {
            return Err(format!("invalid deploy alert on {subject}"));
        }
        return Ok(note);
    }
    if note.kind == hgl_ai_proto::Kind::Unknown {
        #[derive(serde::Deserialize)]
        struct WireKind {
            kind: String,
        }
        let wire: WireKind = serde_json::from_slice(payload).map_err(|e| e.to_string())?;
        note.body = format!(
            "Unrecognized note kind {}.\n{}",
            hgl_ai_proto::redact::single_line(&wire.kind, 80),
            note.body
        );
    }
    if subject != note.subject() {
        if note.sender.is_screen() || subject == note.recipient.screen_subject() {
            return Err(format!(
                "sender {} on {subject}: screen notes require sender screen on {}",
                note.sender,
                note.recipient.screen_subject()
            ));
        }
        if note.sender.is_owner() || subject == note.recipient.owner_subject() {
            return Err(format!(
                "sender {} on {subject}: owner notes come only from the console on {}",
                note.sender,
                note.recipient.owner_subject()
            ));
        }
        return Err(format!(
            "recipient {} does not match subject {subject}",
            note.recipient
        ));
    }
    Ok(note)
}

struct Handle {
    js: jetstream::Context,
    msg: jetstream::Message,
    client: async_nats::Client,
}

/// JetStream's immutable position for a delivery. Retries keep its broker time
/// even when a replacement stream reuses the same sequence.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct DeliveryStamp {
    // Field order defines chronological order across stream recreation.
    pub stream_created: i128,
    pub seq: u64,
}

impl DeliveryStamp {
    /// A legacy checkout has only a sequence. Compare it in the caller's
    /// stream without persisting a guessed generation on the checkout.
    pub fn checkout(
        file: &hgl_ai_proto::task_tree::TaskFile,
        comparison_stream: i128,
    ) -> Option<Self> {
        Some(Self {
            stream_created: file.notes_stream.unwrap_or(comparison_stream),
            seq: file.effective_seq()?,
        })
    }
}

/// One delivered note. The receiver must `ack`, `nak` or let it time out.
pub struct Delivery {
    stream_created: i128,
    pub seq: u64,
    /// How many times JetStream has delivered it, this one included.
    pub delivered: u64,
    /// The actual JetStream subject the hub stored this note under.
    pub subject: String,
    /// The `Nats-Msg-Id` header stored with the note, if any.
    pub msg_id: Option<String>,
    pub note: Note,
    pub published_at: chrono::DateTime<chrono::Utc>,
    handle: Option<Handle>,
}

/// A lease in `HGL_LOCKS`, from [`Bus::lock_acquire`]. Dropping it releases nothing:
/// call [`Lease::release`], or the lease expires after the bucket's `max_age`.
pub struct Lease {
    store: kv::Store,
    url: String,
    name: String,
    record: LockRecord,
    value: bytes::Bytes,
    /// The revision that created (or took over) this lease in `HGL_LOCKS`: never changes
    /// across refreshes, so a later holder's generation in the same bucket is strictly greater.
    generation: u64,
    /// The revision of the lease's last write, refreshes included.
    revision: u64,
    /// The identity of the `HGL_LOCKS` the lease was taken in ([`Bus::locks_identity`]): a
    /// bucket made again restarts its revisions, so a revision is ours only under it.
    identity: i128,
}

impl Lease {
    fn lost(&self) -> BusError {
        BusError::LeaseLost {
            name: self.name.clone(),
        }
    }
}

/// A fresh lease token: 32 hex digits, unique per acquisition. From the standard
/// library's randomly keyed hasher (seeded by the OS once per process) over the clock,
/// the process and a counter, so it needs no random device of its own.
fn lease_token() -> String {
    use std::hash::{BuildHasher, Hasher};
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNT: AtomicU64 = AtomicU64::new(0);
    let n = COUNT.fetch_add(1, Ordering::Relaxed);
    let t = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let half = |salt: u64| {
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_u64(salt);
        h.write_u64(n);
        h.write_u128(t);
        h.write_u32(std::process::id());
        h.finish()
    };
    format!("{:016x}{:016x}", half(0), half(1))
}

/// The latest value of `key`, unless it was deleted.
async fn live_entry(store: &kv::Store, key: &str) -> Result<Option<kv::Entry>> {
    let entry = store
        .entry(key)
        .await
        .map_err(|e| nats(&format!("reading {key}"), e))?;
    Ok(entry.filter(|e| e.operation == kv::Operation::Put))
}

/// Like [`live_entry`], preserving [`BusError::Unreachable`] when the direct get times out.
pub(crate) async fn live_entry_at(
    store: &kv::Store,
    url: &str,
    key: &str,
) -> Result<Option<kv::Entry>> {
    let entry = entry_at(store, url, key).await?;
    Ok(entry.filter(|e| e.operation == kv::Operation::Put))
}

/// Raw latest KV entry of `key` (including delete/purge markers), preserving
/// [`BusError::Unreachable`] when the direct get times out.
pub(crate) async fn entry_at(store: &kv::Store, url: &str, key: &str) -> Result<Option<kv::Entry>> {
    store.entry(key).await.map_err(|e| {
        if e.kind() == kv::EntryErrorKind::TimedOut {
            BusError::Unreachable {
                url: url.to_owned(),
                reason: format!("reading {}/{key}: {e}", store.name),
            }
        } else {
            nats(&format!("reading {}/{key}", store.name), e)
        }
    })
}

async fn put_json<T: Serialize>(store: &kv::Store, key: &str, rec: &T) -> Result<()> {
    check_kv_key(key)?;
    let value = serde_json::to_vec(rec).map_err(|e| nats(&format!("encoding {key}"), e))?;
    store
        .put(key, value.into())
        .await
        .map_err(|e| nats(&format!("writing {key}"), e))?;
    Ok(())
}

/// Every live value of a JSON bucket, ordered by key. A value that does not
/// parse is logged and skipped.
async fn list_json<T: DeserializeOwned>(bus: &Bus, store: &kv::Store) -> Result<Vec<T>> {
    list_json_where(bus, store, |_| true, |record, _| record).await
}

/// Every live value, failing the read if any record is unreadable.
async fn list_json_strict<T: DeserializeOwned>(bus: &Bus, store: &kv::Store) -> Result<Vec<T>> {
    list_json_strict_where(bus, store, |_| true).await
}

async fn list_json_strict_where<T: DeserializeOwned>(
    bus: &Bus,
    store: &kv::Store,
    keep: impl Fn(&str) -> bool,
) -> Result<Vec<T>> {
    let names = keys(bus, store, keep).await?;
    let mut records = Vec::with_capacity(names.len());
    for key in names {
        check_kv_key(&key)?;
        if let Some(entry) = live_entry(store, &key).await? {
            let record = serde_json::from_slice(&entry.value)
                .map_err(|error| BusError::Nats(format!("{key} is unreadable: {error}")))?;
            records.push(record);
        }
    }
    Ok(records)
}

/// [`list_json`] of the keys `keep` accepts.
async fn list_json_where<T: DeserializeOwned, U>(
    bus: &Bus,
    store: &kv::Store,
    keep: impl Fn(&str) -> bool,
    project: impl Fn(T, u64) -> U,
) -> Result<Vec<U>> {
    let names = keys(bus, store, keep).await?;
    let mut out = Vec::with_capacity(names.len());
    for key in names {
        let Some(e) = live_entry(store, &key).await? else {
            continue;
        };
        match serde_json::from_slice(&e.value) {
            Ok(v) => out.push(project(v, e.revision)),
            Err(err) => tracing::warn!(key, "skipping an unreadable record: {err}"),
        }
    }
    Ok(out)
}

fn check_value_size(key: &str, len: usize) -> Result<()> {
    if len > MAX_VALUE_BYTES {
        return Err(BusError::Nats(format!(
            "state {key} would be {len} bytes; the limit is {MAX_VALUE_BYTES}"
        )));
    }
    Ok(())
}

/// A short, varying pause between compare-and-set attempts, so racing writers spread out.
fn backoff(attempt: u32) -> Duration {
    let jitter = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() % 7)
        .unwrap_or(0);
    Duration::from_millis(u64::from(attempt.min(10) + jitter))
}

/// A state key must satisfy §8 and also be a valid KV key.
fn check_state_key(key: &str) -> Result<()> {
    hgl_ai_proto::check_state_key(key)?;
    check_kv_key(key)
}

/// NATS KV key rules: `[-/_=.a-zA-Z0-9]`, no empty dot-separated token.
pub fn check_kv_key(key: &str) -> Result<()> {
    let chars_ok = key
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "-/_=.".contains(c));
    if chars_ok && !key.is_empty() && key.split('.').all(|t| !t.is_empty()) {
        Ok(())
    } else {
        Err(BusError::Nats(format!("invalid bucket key {key:?}")))
    }
}

fn nats(what: &str, e: impl std::fmt::Display) -> BusError {
    BusError::Nats(format!("{what}: {e}"))
}

/// A consumer delete refused because the consumer is gone (JetStream 10014).
fn consumer_gone(e: &async_nats::jetstream::stream::ConsumerError) -> bool {
    matches!(
        e.kind(),
        async_nats::jetstream::stream::ConsumerErrorKind::JetStream(j)
            if j.error_code() == async_nats::jetstream::ErrorCode::CONSUMER_NOT_FOUND
    )
}

/// A lookup error, with a hint when the stream or bucket was never provisioned.
fn missing(what: &str, e: impl std::fmt::Display) -> BusError {
    let text = e.to_string();
    if text.contains(STREAM_NOT_FOUND) {
        BusError::Nats(format!("{what} not found on the hub; run `hgl-ai init`"))
    } else {
        BusError::Nats(format!("opening {what}: {text}"))
    }
}

fn publish_error(subject: &str, e: jetstream::context::PublishError) -> BusError {
    match e.kind() {
        jetstream::context::PublishErrorKind::StreamNotFound => {
            BusError::Nats(format!("no stream takes {subject}; run `hgl-ai init`"))
        }
        _ => nats(&format!("publishing to {subject}"), e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_proto::Kind;

    #[test]
    fn only_native_precheck_probe_denials_are_quiet() {
        for subject in [
            "$JS.API.DIRECT.GET.KV_HGL_PRECHECK.$KV.HGL_PRECHECK.rules",
            "$KV.HGL_PRECHECK.rules",
        ] {
            assert!(expected_precheck_probe_denial(&format!(
                "Permissions Violation for Publish to \"{subject}\""
            )));
            assert!(!expected_precheck_probe_denial(&format!(
                "Permissions Violation for Publish to \"{subject}.other\""
            )));
        }
        assert!(!expected_precheck_probe_denial(
            "Permissions Violation for Publish to \"JS.HUB.API.$KV.HGL_PRECHECK.rules\""
        ));
    }

    fn note(to: &str) -> Note {
        Note::new(
            Seat::new("w1").unwrap(),
            Seat::new(to).unwrap(),
            Kind::Note,
            "hello",
        )
    }

    fn coord() -> Seat {
        Seat::new("coord").unwrap()
    }

    #[test]
    fn parse_accepts_a_valid_note() {
        let n = note("claude");
        let got = parse_note(
            "hgl.notes.claude",
            &serde_json::to_vec(&n).unwrap(),
            Some(&coord()),
        )
        .unwrap();
        assert_eq!(got, n);
        let b = note("all");
        assert!(
            parse_note(
                "hgl.notes.all",
                &serde_json::to_vec(&b).unwrap(),
                Some(&coord())
            )
            .is_ok()
        );
    }

    #[test]
    fn parse_rejects_malformed_payloads() {
        assert!(
            parse_note("hgl.notes.claude", b"not json", Some(&coord()))
                .unwrap_err()
                .starts_with("not a note")
        );
        assert!(parse_note("hgl.notes.claude", br#"{"v":1}"#, Some(&coord())).is_err());
        let mut n = note("claude");
        n.body = " \n".into();
        assert!(
            parse_note(
                "hgl.notes.claude",
                &serde_json::to_vec(&n).unwrap(),
                Some(&coord())
            )
            .unwrap_err()
            .contains("empty body")
        );
        let mut r = note("claude");
        r.kind = Kind::Ready;
        assert!(
            parse_note(
                "hgl.notes.claude",
                &serde_json::to_vec(&r).unwrap(),
                Some(&coord())
            )
            .unwrap_err()
            .contains("head")
        );
        let n = note("claude");
        let err = parse_note(
            "hgl.notes.w2",
            &serde_json::to_vec(&n).unwrap(),
            Some(&coord()),
        )
        .unwrap_err();
        assert!(err.contains("does not match"), "{err}");
        let mut big = note("claude");
        big.body = "x".repeat(MAX_NOTE_BYTES);
        let err = parse_note(
            "hgl.notes.claude",
            &serde_json::to_vec(&big).unwrap(),
            Some(&coord()),
        )
        .unwrap_err();
        assert!(err.contains("byte limit"), "{err}");
    }

    #[test]
    fn owner_notes_only_on_the_owner_subject() {
        let mut n = note("claude");
        n.sender = Seat::owner();
        n.kind = Kind::Answer;
        let bytes = serde_json::to_vec(&n).unwrap();
        assert_eq!(
            parse_note("hgl.notes.owner.claude", &bytes, Some(&coord()))
                .unwrap()
                .sender,
            Seat::owner()
        );
        let err = parse_note("hgl.notes.claude", &bytes, Some(&coord())).unwrap_err();
        assert!(err.contains("only from the console"), "{err}");
        let agent = serde_json::to_vec(&note("claude")).unwrap();
        let err = parse_note("hgl.notes.owner.claude", &agent, Some(&coord())).unwrap_err();
        assert!(err.contains("only from the console"), "{err}");
        let err = parse_note("hgl.notes.owner.w2", &bytes, Some(&coord())).unwrap_err();
        assert!(err.contains("only from the console"), "{err}");
    }

    #[test]
    fn conflict_messages() {
        let e = BusError::Conflict {
            key: "prs".into(),
            expected: 0,
        };
        assert_eq!(e.to_string(), "state prs already exists");
        let e = BusError::Conflict {
            key: "prs".into(),
            expected: 7,
        };
        assert_eq!(e.to_string(), "state prs is no longer at revision 7");
    }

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
        assert!(check_state_key("prs").is_ok());
        assert!(
            check_state_key(".prs").is_err(),
            "valid for §8, not for NATS"
        );
        assert!(matches!(check_state_key("a b"), Err(BusError::Proto(_))));
    }

    #[test]
    fn token_file() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("hub.token");
        std::fs::write(&p, "  s3cret\n").unwrap();
        assert_eq!(read_token(&p).unwrap().as_deref(), Some("s3cret"));
        std::fs::write(&p, "\n").unwrap();
        assert_eq!(read_token(&p).unwrap(), None);
        assert!(matches!(
            read_token(&dir.path().join("none")),
            Err(BusError::Token { .. })
        ));
    }

    #[test]
    fn missing_hint() {
        let e = missing(
            "stream HGL_NOTES",
            "stream not found (code 404, error code 10059)",
        );
        assert!(e.to_string().contains("hgl-ai init"));
        let e = missing("stream HGL_NOTES", "timed out");
        assert!(!e.to_string().contains("hgl-ai init"));
    }

    #[tokio::test]
    async fn detached_delivery_is_inert() {
        let d = Delivery::detached(3, 1, note("claude"));
        d.ack().await.unwrap();
        d.nak(Duration::from_secs(15)).await.unwrap();
        d.in_progress().await.unwrap();
        d.term().await.unwrap();
        assert_eq!((d.seq, d.delivered), (3, 1));
    }
}
