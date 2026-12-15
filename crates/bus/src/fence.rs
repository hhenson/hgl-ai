//! Fenced KV writes asserted by the JetStream store:
//!
//! - **Subject-filter fence** (the landing fence, hgl-ai#123, docs/protocol.md §8): one
//!   sequence per repository under `HGL_STATE`, asserted with
//!   `Nats-Expected-Last-Subject-Sequence: N` and
//!   `Nats-Expected-Last-Subject-Sequence-Subject: $KV.HGL_STATE.landing.<repo>.*`.
//!   nats-server 2.11.0 to 2.11.6 can skip the comparison when the longer header comes
//!   first, which `async-nats` allows (headers are written in hash order); 2.11.7 fixed the
//!   parser. [`Bus::fence_check`] fails closed on older servers and on any server whose
//!   answer to a stale fenced write is not error 10071.
//! - **Stream-level fence** (TIMER-18 for `HGL_TIMERS`, BUILD-17 for builder buckets):
//!   asserted with `Nats-Expected-Last-Sequence: N` over the whole bucket stream, paired
//!   with a permanent per-bootstrap incarnation anchor key (`inc.<bucket_id>.<nonce>`)
//!   asserted via `Nats-Expected-Last-Subject-Sequence` +
//!   `Nats-Expected-Last-Subject-Sequence-Subject`. The stream's last sequence never moves
//!   backwards when TTL-limited purge markers expire at the tip, the random nonce binds the
//!   anchor to the bootstrap attempt that actually committed it, and the anchor never
//!   expires or resets across JetStream restarts, refusing stale writes or delayed epoch
//!   installs at commit time even if the bucket is deleted and recreated at an equal
//!   sequence number.

use std::time::Duration;
use tokio::time::Instant;

use async_nats::jetstream::context::{PublishErrorKind, RequestErrorKind};
use async_nats::jetstream::kv;
use async_nats::jetstream::stream::DirectGetErrorKind;
use async_nats::{HeaderMap, HeaderValue, header};
use hgl_ai_proto::{KV_STATE, check_state_key, utc_now_stamp};
use semver::Version;
use serde::{Deserialize, Serialize};

use crate::leases::{stream_identity, stream_state, stream_state_with_messages};
use crate::{
    Bus, BusError, Lease, Result, check_kv_key, check_value_size, entry_at, live_entry_at, nats,
};

/// The first nats-server whose `Nats-Expected-Last-Subject-Sequence-Subject` is honoured
/// whatever the header order (nats-io/nats-server 2.11.7's release notes).
pub const FENCE_MIN_SERVER: (u64, u64, u64) = (2, 11, 7);

/// Maximum retries when installing an epoch against concurrent bucket writes.
const EPOCH_INSTALL_ATTEMPTS: u32 = 16;

/// Maximum retries for capability probes when a concurrent write advances the stream tip.
const FENCE_CHECK_ATTEMPTS: u32 = 4;

/// The epoch record written when a lease holder takes ownership of a fenced bucket.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FenceEpoch {
    pub holder: String,
    pub at: String,
    /// The `HGL_LOCKS` revision that created the holder's lease.
    pub generation: u64,
    /// The `HGL_LOCKS` stream identity (`created` unix nanos, decimal string).
    pub locks: String,
}

impl FenceEpoch {
    /// The `HGL_LOCKS` stream identity recorded in this epoch, if well-formed.
    pub fn locks_identity(&self) -> Option<i128> {
        self.locks.parse().ok()
    }

    /// Whether this epoch belongs to a strictly newer lease generation in the same
    /// `HGL_LOCKS` bucket.
    pub fn is_newer_than(&self, locks_identity: i128, generation: u64) -> bool {
        self.locks_identity() == Some(locks_identity) && self.generation > generation
    }

    /// Whether this epoch matches the given `HGL_LOCKS` identity and lease generation.
    pub fn matches(&self, locks_identity: i128, generation: u64) -> bool {
        self.locks_identity() == Some(locks_identity) && self.generation == generation
    }
}

/// Generate a per-bootstrap-attempt incarnation anchor key (`inc.<bucket_id>.<nonce>`).
/// Binding each bootstrap attempt to a fresh random nonce guarantees a different pending
/// install cannot reproduce the successful bootstrap's anchor in a replacement stream.
pub(crate) fn new_incarnation_key(bucket_identity: i128) -> String {
    format!("inc.{bucket_identity}.{}", crate::lease_token())
}

/// Unique `Nats-Msg-Id` for a stream-fenced publish at sequence `seq`
/// (`expected_last_seq + 1`), distinct across bucket incarnations, lease generations, and
/// sequence positions.
pub(crate) fn stream_msg_id(bucket_identity: i128, generation: u64, seq: u64) -> String {
    format!("hgl.f.{bucket_identity}.{generation}.{seq}")
}

/// How a fenced KV publish asserts the store has not moved.
pub(crate) enum FenceCondition<'a> {
    /// Whole-bucket stream sequence (`Nats-Expected-Last-Sequence`), optionally paired with
    /// an incarnation subject-sequence assertion (`Nats-Expected-Last-Subject-Sequence` +
    /// `Nats-Expected-Last-Subject-Sequence-Subject`) and/or a non-empty
    /// `Nats-Expected-Last-Msg-Id`.
    Stream {
        stream: &'a str,
        token: u64,
        incarnation: Option<(&'a str, u64)>,
        expected_last_msg_id: Option<&'a str>,
    },
    /// Subject-filter sequence (`Nats-Expected-Last-Subject-Sequence` +
    /// `Nats-Expected-Last-Subject-Sequence-Subject`).
    Subject { filter: &'a str, token: u64 },
}

/// What a fenced KV publish writes to the key.
pub(crate) enum KvWrite<'a> {
    /// Store raw bytes at the key.
    Put(&'a [u8]),
    /// Purge the key and its history (`KV-Operation: PURGE`, `Nats-Rollup: sub`),
    /// optionally expiring the purge marker itself after `marker_ttl` (`Nats-TTL`).
    Purge { marker_ttl: Option<Duration> },
}

/// Result of [`Bus::install_stream_epoch`]: committed sequence, incarnation anchor
/// `(subject, seq)`, bucket identity, `HGL_LOCKS` max age, confirmation deadline, and
/// installed epoch record.
pub(crate) struct InstalledEpoch {
    pub seq: u64,
    pub inc_subject: String,
    pub inc_seq: u64,
    pub bucket_identity: i128,
    pub locks_max_age: Duration,
    pub confirmed_until: Option<Instant>,
    pub epoch: FenceEpoch,
}

/// Outcome of [`Bus::stream_fence_check_checked`] distinguishing an observed bucket
/// replacement from other errors so callers can classify [`BusError::LeaseLost`] without
/// issuing a follow-up `STREAM.INFO`.
pub(crate) enum StreamFenceCheckError {
    BucketReplaced,
    Other(BusError),
}

enum PublishFencedError {
    WrongLastSequence,
    WrongLastMessageId,
    Other(BusError),
}

fn parse_server_version(text: &str) -> Option<Version> {
    let text = text.trim();
    let text = text.strip_prefix('v').unwrap_or(text);
    // Older version strings may omit the patch number.
    let (core, suffix) = text.split_at(text.find(['-', '+']).unwrap_or(text.len()));
    if core.split('.').count() == 2 {
        Version::parse(&format!("{core}.0{suffix}")).ok()
    } else {
        Version::parse(text).ok()
    }
}

/// `major.minor.patch` of a server version string (`2.15.3`, `v2.11.0-RC.1`).
pub fn server_version(v: &str) -> Option<(u64, u64, u64)> {
    parse_server_version(v).map(|v| (v.major, v.minor, v.patch))
}

/// Whether a nats-server of `version` fences ([`FENCE_MIN_SERVER`] or later). Landings
/// need it, and the hub is never taken below it while they run (docs/protocol.md §8).
pub fn fence_supported(version: &str) -> bool {
    let (major, minor, patch) = FENCE_MIN_SERVER;
    parse_server_version(version)
        .is_some_and(|v| v.cmp_precedence(&Version::new(major, minor, patch)).is_ge())
}

/// Format a per-message TTL for the `Nats-TTL` header. JetStream requires at least 1 s
/// and whole-second resolution for `Nats-TTL`.
pub(crate) fn format_nats_ttl(ttl: Duration) -> Result<String> {
    if ttl < Duration::from_secs(1) || ttl.subsec_nanos() != 0 {
        return Err(BusError::Nats(format!(
            "invalid Nats-TTL {ttl:?}: must be a whole number of seconds >= 1s"
        )));
    }
    Ok(format!("{}s", ttl.as_secs()))
}

/// The error of a fenced write that got no answer: the hub is unreachable (exit 10), and
/// whether it was written is unknown.
fn unanswered(bus: &Bus, bucket: &str, key: &str, why: impl std::fmt::Display) -> BusError {
    BusError::Unreachable {
        url: bus.url.clone(),
        reason: format!(
            "writing {bucket}/{key} (fenced): {why}; whether it was written is unknown"
        ),
    }
}

/// Newest sequence of `key` in `store`, a delete or purge marker included (0: no message),
/// preserving [`BusError::Unreachable`] on timeout.
async fn last_revision(store: &kv::Store, url: &str, key: &str) -> Result<u64> {
    Ok(entry_at(store, url, key).await?.map_or(0, |e| e.revision))
}

/// Read `(subject, msg_id)` of message `seq` in `store` (`msg_id` is empty if untagged;
/// `None` when the message expired or was deleted), preserving [`BusError::Unreachable`]
/// on timeout.
async fn raw_tip_at(store: &kv::Store, url: &str, seq: u64) -> Result<Option<(String, String)>> {
    match store.stream.direct_get(seq).await {
        Ok(msg) => {
            let msg_id = msg
                .headers
                .get(header::NATS_MESSAGE_ID)
                .map(|v| v.as_str().to_string())
                .unwrap_or_default();
            Ok(Some((msg.subject.to_string(), msg_id)))
        }
        Err(e) if e.kind() == DirectGetErrorKind::NotFound => Ok(None),
        Err(e) if e.kind() == DirectGetErrorKind::TimedOut => Err(BusError::Unreachable {
            url: url.to_owned(),
            reason: format!("reading {} seq {seq}: {e}", store.name),
        }),
        Err(e) => Err(nats(&format!("reading {} seq {seq}", store.name), e)),
    }
}

#[derive(Serialize)]
struct FilteredStreamInfoRequest<'a> {
    offset: usize,
    deleted_details: bool,
    subjects_filter: &'a str,
}

#[derive(Deserialize)]
struct FilteredStreamInfoState {
    #[serde(default)]
    subjects: Option<std::collections::HashMap<String, usize>>,
}

#[derive(Deserialize)]
struct FilteredStreamInfoPage {
    created: String,
    state: FilteredStreamInfoState,
    #[serde(default)]
    total: Option<usize>,
}

fn parse_rfc3339_nanos(text: &str) -> std::result::Result<i128, chrono::ParseError> {
    let dt = chrono::DateTime::parse_from_rfc3339(text)?;
    Ok(i128::from(dt.timestamp()) * 1_000_000_000 + i128::from(dt.timestamp_subsec_nanos()))
}

/// Paginate `STREAM.INFO.<stream>` with `subjects_filter`, comparing `created` from **each
/// actual reply page** against `expected_bucket_id` before accepting its subjects or
/// end-of-list (avoiding `async-nats 0.42`'s `InfoWithSubjects::poll_next`, which leaves
/// `self.info` stuck on page 0). Returns `Ok(None)` immediately on any page whose creation
/// identity differs from `expected_bucket_id` (zero follow-up requests), preserving
/// [`BusError::Unreachable`] on timeout or no-responders.
async fn stream_subjects_for_bucket_at(
    js: &async_nats::jetstream::Context,
    store: &kv::Store,
    url: &str,
    filter: &str,
    expected_bucket_id: i128,
) -> Result<Option<Vec<String>>> {
    let subject = format!("STREAM.INFO.{}", store.stream_name);
    let mut offset = 0usize;
    let mut out = Vec::new();
    loop {
        let payload = FilteredStreamInfoRequest {
            offset,
            deleted_details: false,
            subjects_filter: filter,
        };
        let resp: async_nats::jetstream::response::Response<FilteredStreamInfoPage> = js
            .request(subject.clone(), &payload)
            .await
            .map_err(|e| match e.kind() {
                RequestErrorKind::TimedOut | RequestErrorKind::NoResponders => {
                    BusError::Unreachable {
                        url: url.to_owned(),
                        reason: format!("reading bucket {} subjects ({filter}): {e}", store.name),
                    }
                }
                _ => nats(&format!("reading bucket {} subjects", store.name), e),
            })?;
        let page = match resp {
            async_nats::jetstream::response::Response::Ok(page) => page,
            async_nats::jetstream::response::Response::Err { error } => {
                return Err(nats(
                    &format!("reading bucket {} subjects", store.name),
                    error,
                ));
            }
        };
        let observed_id = parse_rfc3339_nanos(&page.created)
            .map_err(|e| nats(&format!("parsing bucket {} created time", store.name), e))?;
        if observed_id != expected_bucket_id {
            return Ok(None);
        }
        let subjects = page.state.subjects.unwrap_or_default();
        let count = subjects.len();
        out.extend(subjects.into_keys());
        offset += count;
        if count == 0 || page.total.is_some_and(|total| total <= offset) {
            break;
        }
    }
    out.sort();
    out.dedup();
    Ok(Some(out))
}

enum AnchorLookup {
    Found {
        key: String,
        subject: String,
        revision: u64,
        value: Vec<u8>,
    },
    Missing,
    BucketReplaced,
}

/// Look up the committed incarnation anchor for `bucket_id`
/// (`$KV.<bucket>.inc.<bucket_id>.<nonce>`), comparing the stream creation time returned
/// in every filtered `STREAM.INFO` page against `bucket_id` before accepting subjects or
/// end-of-list so replacement on page 0 or between pages is propagated immediately with
/// zero follow-up `STREAM.INFO` requests.
async fn find_incarnation_anchor_entry(
    js: &async_nats::jetstream::Context,
    store: &kv::Store,
    url: &str,
    bucket: &str,
    bucket_id: i128,
) -> Result<AnchorLookup> {
    let prefix = format!("$KV.{bucket}.");
    let Some(subjects) = stream_subjects_for_bucket_at(
        js,
        store,
        url,
        &format!("$KV.{bucket}.inc.{bucket_id}.*"),
        bucket_id,
    )
    .await?
    else {
        return Ok(AnchorLookup::BucketReplaced);
    };
    if subjects.is_empty() {
        return Ok(AnchorLookup::Missing);
    }
    for subject in subjects {
        let Some(key) = subject.strip_prefix(&prefix) else {
            continue;
        };
        if let Some(entry) = live_entry_at(store, url, key).await?
            && entry.revision > 0
        {
            return Ok(AnchorLookup::Found {
                key: key.to_string(),
                subject,
                revision: entry.revision,
                value: entry.value.to_vec(),
            });
        }
    }
    if stream_identity(store, url).await? != bucket_id {
        return Ok(AnchorLookup::BucketReplaced);
    }
    Ok(AnchorLookup::Missing)
}

/// Find the committed incarnation anchor `(subject, revision)` for `bucket_id`
/// (`$KV.<bucket>.inc.<bucket_id>.<nonce>`), if present.
async fn find_incarnation_anchor(
    js: &async_nats::jetstream::Context,
    store: &kv::Store,
    url: &str,
    bucket: &str,
    bucket_id: i128,
) -> Result<AnchorLookup> {
    find_incarnation_anchor_entry(js, store, url, bucket, bucket_id).await
}

fn check_server_version(version: &str) -> Result<()> {
    if fence_supported(version) {
        return Ok(());
    }
    Err(BusError::FenceUnsupported(format!(
        "nats-server {} is older than 2.11.7 (fenced headers missing, or skipped by header order)",
        version.chars().take(40).collect::<String>()
    )))
}

impl Bus {
    /// The version the hub's server reported in its `INFO` on this connection.
    pub fn server_version_text(&self) -> String {
        self.client.server_info().version
    }

    /// The stream subject of the `HGL_STATE` keys one token under `prefix`
    /// (`landing.<repo>.`), as the filter a fenced write asserts: the stored subject, not
    /// the publish route. One token, so `landing.alpha.` does not take in the keys of a
    /// repository `alpha.docs` (`landing.alpha.docs.<pr>`).
    pub fn state_filter(prefix: &str) -> String {
        format!("$KV.{KV_STATE}.{prefix}*")
    }

    /// Write `value` to `key` (`None`: purge it), only if the newest message under
    /// `filter` ([`Bus::state_filter`]) is still `token`. Returns the new sequence: the
    /// next token. [`BusError::Fenced`] when another write under the filter came first;
    /// [`BusError::FenceUnsupported`] unless [`Bus::fence_check`] passed on the server this
    /// connection is on now; [`BusError::Unreachable`] when the write got no answer, or the
    /// connection moved to another server during it. Never retried here: a write with no
    /// answer leaves the token unknown.
    pub async fn fenced_write(
        &self,
        key: &str,
        value: Option<&str>,
        filter: &str,
        token: u64,
    ) -> Result<u64> {
        check_state_key(key)?;
        #[cfg(feature = "integration-tests")]
        self.before_write(key).await;
        let server = self.fence_server()?;
        let write = match value {
            Some(v) => KvWrite::Put(v.as_bytes()),
            None => KvWrite::Purge { marker_ttl: None },
        };
        // Overlapping account imports can deliver one publish several times.
        // A key outside the filter does not advance the fence, so each copy
        // could otherwise supersede the revision we return for a later CAS.
        // Only copies of this call share an ID. A retry must check its fence.
        let msg_id = format!("hgl.subject.{}", crate::lease_token());
        let r = self
            .publish_fenced_kv(
                KV_STATE,
                key,
                write,
                FenceCondition::Subject { filter, token },
                Some(&msg_id),
            )
            .await;
        if self.client.server_info().server_id != server {
            return Err(unanswered(
                self,
                KV_STATE,
                key,
                "the connection moved to another server during the write",
            ));
        }
        r
    }

    /// Stream-level fenced write to `bucket`/`key`, asserting `Nats-Expected-Last-Sequence`
    /// and the bucket's permanent incarnation anchor `(inc_subject, inc_seq)` on
    /// `KV_<bucket>`. Requires [`Bus::stream_fence_check`] to have passed on the server
    /// this connection is on now.
    pub(crate) async fn stream_fenced_write(
        &self,
        bucket: &str,
        key: &str,
        write: KvWrite<'_>,
        token: u64,
        incarnation: (&str, u64),
        msg_id: &str,
    ) -> Result<u64> {
        let server = self.stream_fence_server()?;
        let stream = format!("KV_{bucket}");
        let r = self
            .publish_fenced_kv(
                bucket,
                key,
                write,
                FenceCondition::Stream {
                    stream: &stream,
                    token,
                    incarnation: Some(incarnation),
                    expected_last_msg_id: None,
                },
                Some(msg_id),
            )
            .await;
        if self.client.server_info().server_id != server {
            return Err(unanswered(
                self,
                bucket,
                key,
                "the connection moved to another server during the write",
            ));
        }
        r
    }

    /// The server id [`Bus::fence_check`] passed on, if the connection is on it now.
    fn fence_server(&self) -> Result<String> {
        let now = self.client.server_info().server_id;
        let checked = self.fence_checked.lock().expect("the fence check").clone();
        match checked {
            Some(id) if id == now => Ok(id),
            _ => Err(BusError::FenceUnsupported(
                "the fence is not checked on the server this connection is on now".into(),
            )),
        }
    }

    /// The server id [`Bus::stream_fence_check`] passed on, if the connection is on it now.
    fn stream_fence_server(&self) -> Result<String> {
        let now = self.client.server_info().server_id;
        let checked = self
            .stream_fence_checked
            .lock()
            .expect("the stream fence check")
            .clone();
        match checked {
            Some(id) if id == now => Ok(id),
            _ => Err(BusError::FenceUnsupported(
                "the stream fence is not checked on the server this connection is on now".into(),
            )),
        }
    }

    /// Single shared implementation of a fenced KV publish (put or purge, stream-level or
    /// subject-filter assertion), mapping both 10071 and 10070 to [`BusError::Fenced`].
    pub(crate) async fn publish_fenced_kv(
        &self,
        bucket: &str,
        key: &str,
        write: KvWrite<'_>,
        cond: FenceCondition<'_>,
        msg_id: Option<&str>,
    ) -> Result<u64> {
        let (filter_desc, token) = match &cond {
            FenceCondition::Stream { stream, token, .. } => (*stream, *token),
            FenceCondition::Subject { filter, token } => (*filter, *token),
        };
        self.publish_fenced_kv_raw(bucket, key, write, cond, msg_id)
            .await
            .map_err(|e| match e {
                PublishFencedError::WrongLastSequence | PublishFencedError::WrongLastMessageId => {
                    BusError::Fenced {
                        key: key.to_string(),
                        filter: filter_desc.to_string(),
                        token,
                    }
                }
                PublishFencedError::Other(err) => err,
            })
    }

    /// Low-level fenced KV publish that distinguishes JetStream 10071
    /// (`WrongLastSequence`) from 10070 (`WrongLastMessageId`).
    async fn publish_fenced_kv_raw(
        &self,
        bucket: &str,
        key: &str,
        write: KvWrite<'_>,
        cond: FenceCondition<'_>,
        msg_id: Option<&str>,
    ) -> std::result::Result<u64, PublishFencedError> {
        check_kv_key(key).map_err(PublishFencedError::Other)?;
        let payload = match write {
            KvWrite::Put(bytes) => {
                check_value_size(key, bytes.len()).map_err(PublishFencedError::Other)?;
                bytes.to_vec()
            }
            KvWrite::Purge { .. } => Vec::new(),
        };
        let mut h = HeaderMap::new();
        if let Some(id) = msg_id {
            h.insert(header::NATS_MESSAGE_ID, HeaderValue::from(id));
        }
        match cond {
            FenceCondition::Stream {
                token,
                incarnation,
                expected_last_msg_id,
                ..
            } => {
                h.insert(
                    header::NATS_EXPECTED_LAST_SEQUENCE,
                    HeaderValue::from(token),
                );
                if let Some((subject, seq)) = incarnation {
                    h.insert(
                        header::NATS_EXPECTED_LAST_SUBJECT_SEQUENCE,
                        HeaderValue::from(seq),
                    );
                    h.insert(
                        "Nats-Expected-Last-Subject-Sequence-Subject",
                        HeaderValue::from(subject),
                    );
                }
                if let Some(last_id) = expected_last_msg_id {
                    if last_id.is_empty() {
                        return Err(PublishFencedError::Other(BusError::FenceUnsupported(
                            "empty Nats-Expected-Last-Msg-Id is ignored by JetStream".into(),
                        )));
                    }
                    h.insert(
                        header::NATS_EXPECTED_LAST_MESSAGE_ID,
                        HeaderValue::from(last_id),
                    );
                }
            }
            FenceCondition::Subject { filter, token } => {
                h.insert(
                    header::NATS_EXPECTED_LAST_SUBJECT_SEQUENCE,
                    HeaderValue::from(token),
                );
                h.insert(
                    "Nats-Expected-Last-Subject-Sequence-Subject",
                    HeaderValue::from(filter),
                );
            }
        }
        if let KvWrite::Purge { marker_ttl } = write {
            h.insert("KV-Operation", HeaderValue::from("PURGE"));
            h.insert("Nats-Rollup", HeaderValue::from("sub"));
            if let Some(ttl) = marker_ttl {
                let formatted = format_nats_ttl(ttl).map_err(PublishFencedError::Other)?;
                h.insert(header::NATS_MESSAGE_TTL, HeaderValue::from(formatted));
            }
        }
        let subject = self.kv_subject(bucket, key);
        let res: Result<std::result::Result<u64, PublishFencedError>> = self
            .guarded(&subject, async {
                let ack = self
                    .js
                    .publish_with_headers(subject.clone(), h, payload.into())
                    .await
                    .map_err(|e| match e.kind() {
                        PublishErrorKind::TimedOut | PublishErrorKind::BrokenPipe => {
                            unanswered(self, bucket, key, &e)
                        }
                        _ => nats(&format!("writing {bucket}/{key} (fenced)"), e),
                    })?;
                match ack.await {
                    Ok(a) => Ok(Ok(a.sequence)),
                    Err(e) => match e.kind() {
                        PublishErrorKind::WrongLastSequence => {
                            Ok(Err(PublishFencedError::WrongLastSequence))
                        }
                        PublishErrorKind::WrongLastMessageId => {
                            Ok(Err(PublishFencedError::WrongLastMessageId))
                        }
                        PublishErrorKind::TimedOut | PublishErrorKind::BrokenPipe => {
                            Err(unanswered(self, bucket, key, &e))
                        }
                        _ => Err(nats(&format!("writing {bucket}/{key} (fenced)"), e)),
                    },
                }
            })
            .await;
        match res {
            Ok(inner) => inner,
            Err(e) => Err(PublishFencedError::Other(e)),
        }
    }

    /// Whether this hub fences, checked on each server the connection is on before a
    /// fenced write there (a reconnect to another server checks again): the server is
    /// nats-server 2.11.7 or later (from its `INFO`), and a deliberately stale fenced write
    /// is refused with 10071. The probe writes `probe`, a key under `filter`, asserting the
    /// probe key's own newest sequence, which is not the filter's while another key under
    /// it was written later (the holder's epoch): a server that honours the filter refuses
    /// it; one that checks only the key's own sequence accepts it. A refusal counts only
    /// while the probe key is still at that sequence afterwards (otherwise it may have been
    /// the key's own). Accepted, the probe is purged and the check fails:
    /// [`BusError::FenceUnsupported`]. A failure is not kept.
    pub async fn fence_check(&self, filter: &str, probe: &str) -> Result<()> {
        check_state_key(probe)?;
        let info = self.client.server_info();
        if self
            .fence_checked
            .lock()
            .expect("the fence check")
            .as_deref()
            == Some(info.server_id.as_str())
        {
            return Ok(());
        }
        check_server_version(&info.version)?;
        let (_, own) = self.state_last(probe).await?;
        match self
            .publish_fenced_kv(
                KV_STATE,
                probe,
                KvWrite::Put(b"fence probe"),
                FenceCondition::Subject { filter, token: own },
                None,
            )
            .await
        {
            Err(BusError::Fenced { .. }) => {}
            Ok(_) => {
                let _ = self.state_del(probe).await;
                return Err(BusError::FenceUnsupported(format!(
                    "a stale fenced write to {probe} was accepted: the server checked only the key's own sequence"
                )));
            }
            Err(e) => return Err(e),
        }
        let (_, after) = self.state_last(probe).await?;
        if after != own {
            return Err(BusError::FenceUnsupported(format!(
                "{probe} was written during the fence check, so its refusal proves nothing; try again"
            )));
        }
        if self.client.server_info().server_id != info.server_id {
            return Err(BusError::FenceUnsupported(
                "the connection moved to another server during the fence check; try again".into(),
            ));
        }
        *self.fence_checked.lock().expect("the fence check") = Some(info.server_id);
        Ok(())
    }

    /// Whether this hub enforces:
    /// 1. `Nats-Expected-Last-Sequence` (10071, asserting an unreachable sequence so a
    ///    delayed probe can never commit on an empty or replacement stream),
    /// 2. `Nats-Expected-Last-Subject-Sequence-Subject` combined with a matching
    ///    `Nats-Expected-Last-Sequence`, publishing only to the incarnation-private anchor
    ///    `inc.<bucket_id>.<nonce>` at its nonzero revision `dest_rev >= 1` while asserting
    ///    `dest_rev` on a fresh random absent selector (`$KV.<bucket>.inc.probe.<nonce>`,
    ///    whose revision is `0` in every incarnation). A healthy server refuses with 10071
    ///    without mutating the current stream, an active replacement, or an empty purged
    ///    replacement retaining the same nonzero tip. A server ignoring the selector falls
    ///    back to checking `inc.<bucket_id>.<nonce>`: on the same incarnation it accepts
    ///    (`dest_rev == dest_rev`) and fails closed; on any replacement incarnation that
    ///    anchor is absent (`0 != dest_rev >= 1`), so even a delayed probe with an ignored
    ///    selector is rejected without touching the successor's epoch or stream sequence.
    ///    Fails closed before publishing if no incarnation anchor exists for `bucket_id`,
    ///    or if the bucket is replaced mid-check (never retrying on a replacement bucket).
    /// 3. `Nats-Expected-Last-Msg-Id` combined with a matching `Nats-Expected-Last-Sequence`
    ///    (strictly 10070 `WrongLastMessageId`, retrying or failing closed on 10071).
    ///
    /// Checked once per connected server id (re-checked after reconnecting to another
    /// server). When `expected_bucket_id` is `Some(id)`, the check verifies the bucket
    /// still has identity `id` before issuing any probe (preventing a replacement between
    /// the caller's identity check and probe setup from becoming the check's baseline).
    /// Every probe carries a unique `Nats-Msg-Id` and performs no cleanup write on
    /// refusal or unexpected acceptance. Fails closed with [`BusError::FenceUnsupported`]
    /// if any probe is accepted, no incarnation anchor exists, the bucket is replaced
    /// before or during the check, races persist past retries, `probe_key` moves, or the
    /// server is below [`FENCE_MIN_SERVER`].
    /// Wrapper around [`Bus::stream_fence_check_checked`] for public callers that do not
    /// carry a lease/writer handle (mapping an observed bucket replacement to
    /// [`BusError::FenceUnsupported`]).
    pub(crate) async fn stream_fence_check(
        &self,
        store: &kv::Store,
        bucket: &str,
        probe_key: &str,
    ) -> Result<()> {
        self.stream_fence_check_checked(store, bucket, probe_key, None)
            .await
            .map_err(|e| match e {
                StreamFenceCheckError::BucketReplaced => BusError::FenceUnsupported(format!(
                    "{bucket} was replaced during the stream fence check; try again"
                )),
                StreamFenceCheckError::Other(err) => err,
            })
    }

    /// Core implementation of [`Bus::stream_fence_check`] that returns
    /// [`StreamFenceCheckError::BucketReplaced`] directly whenever an identity change is
    /// observed before or during the check, so lease/writer callers can immediately stop
    /// and return [`BusError::LeaseLost`] without a follow-up `STREAM.INFO`.
    pub(crate) async fn stream_fence_check_checked(
        &self,
        store: &kv::Store,
        bucket: &str,
        probe_key: &str,
        expected_bucket_id: Option<i128>,
    ) -> std::result::Result<(), StreamFenceCheckError> {
        check_kv_key(probe_key).map_err(StreamFenceCheckError::Other)?;
        let info = self.client.server_info();
        if self
            .stream_fence_checked
            .lock()
            .expect("the stream fence check")
            .as_deref()
            == Some(info.server_id.as_str())
        {
            return Ok(());
        }
        check_server_version(&info.version).map_err(StreamFenceCheckError::Other)?;
        let own = last_revision(store, &self.url, probe_key)
            .await
            .map_err(StreamFenceCheckError::Other)?;
        let (observed_id, tip, messages) = stream_state_with_messages(store, &self.url)
            .await
            .map_err(StreamFenceCheckError::Other)?;
        if expected_bucket_id.is_some_and(|expected| observed_id != expected) {
            return Err(StreamFenceCheckError::BucketReplaced);
        }
        let bucket_id = expected_bucket_id.unwrap_or(observed_id);

        // Probe 1: Nats-Expected-Last-Sequence strictly unreachable on any live or
        // replacement stream (never 0 or a low sequence that a recreated bucket could
        // match). Rejects cleanly with 10071 even on an empty stream.
        let seq_expected = if tip == u64::MAX {
            u64::MAX - 1
        } else {
            u64::MAX
        };
        let probe1_id = format!("hgl.probe.{bucket_id}.{}", crate::lease_token());
        match self
            .publish_fenced_kv_raw(
                bucket,
                probe_key,
                KvWrite::Put(b"fence probe"),
                FenceCondition::Stream {
                    stream: &store.stream_name,
                    token: seq_expected,
                    incarnation: None,
                    expected_last_msg_id: None,
                },
                Some(&probe1_id),
            )
            .await
        {
            Err(PublishFencedError::WrongLastSequence) => {}
            Err(PublishFencedError::WrongLastMessageId) => {
                return Err(StreamFenceCheckError::Other(BusError::FenceUnsupported(
                    format!(
                        "unexpected wrong-last-message-id during sequence probe on {bucket}/{probe_key}"
                    ),
                )));
            }
            Ok(_) => {
                return Err(StreamFenceCheckError::Other(BusError::FenceUnsupported(
                    format!("a stale stream-fenced write to {bucket}/{probe_key} was accepted"),
                )));
            }
            Err(PublishFencedError::Other(e)) => return Err(StreamFenceCheckError::Other(e)),
        }

        if tip == 0 || messages == 0 {
            return Err(StreamFenceCheckError::Other(BusError::FenceUnsupported(
                format!("{bucket} has no incarnation anchor to prove subject-selector fencing"),
            )));
        }

        // Probe 2: matching stream sequence + incarnation-private destination
        // (`inc.<bucket_id>.<nonce>` at nonzero revision `dest_rev >= 1`) asserted against
        // a fresh random absent selector (`$KV.<bucket>.inc.probe.<nonce>`).
        // - Healthy server: `0 != dest_rev` refuses unconditionally on current, active
        //   replacement, empty replacement, and empty purged replacement streams.
        // - Selector-ignoring server: falls back to checking `inc.<bucket_id>.<nonce>`,
        //   accepting on the same incarnation (`FenceUnsupported`) while STILL refusing on
        //   any replacement incarnation because `inc.<bucket_id>.<nonce>` is absent (`0 != dest_rev`).
        // - Replacement mid-check (`cur_id != bucket_id`): return `BucketReplaced`
        //   immediately without retrying on the replacement bucket.
        let mut incarnation_proved = false;
        for _ in 0..FENCE_CHECK_ATTEMPTS {
            let (cur_id, cur_tip, cur_messages) = stream_state_with_messages(store, &self.url)
                .await
                .map_err(StreamFenceCheckError::Other)?;
            if cur_id != bucket_id {
                return Err(StreamFenceCheckError::BucketReplaced);
            }
            let cur_own = last_revision(store, &self.url, probe_key)
                .await
                .map_err(StreamFenceCheckError::Other)?;
            if cur_own != own {
                return Err(StreamFenceCheckError::Other(BusError::FenceUnsupported(
                    format!(
                        "{bucket}/{probe_key} was written during the stream fence check, so its refusal proves nothing; try again"
                    ),
                )));
            }
            if cur_tip == 0 || cur_messages == 0 {
                return Err(StreamFenceCheckError::Other(BusError::FenceUnsupported(
                    format!("{bucket} has no incarnation anchor to prove subject-selector fencing"),
                )));
            }
            let (dest_key, dest_rev, dest_payload) = match find_incarnation_anchor_entry(
                &self.js, store, &self.url, bucket, cur_id,
            )
            .await
            .map_err(StreamFenceCheckError::Other)?
            {
                AnchorLookup::Found {
                    key,
                    revision,
                    value,
                    ..
                } => (key, revision, value),
                AnchorLookup::BucketReplaced => return Err(StreamFenceCheckError::BucketReplaced),
                AnchorLookup::Missing => {
                    return Err(StreamFenceCheckError::Other(BusError::FenceUnsupported(
                        format!(
                            "{bucket} has no incarnation anchor to prove subject-selector fencing"
                        ),
                    )));
                }
            };
            let selected_subj = format!("$KV.{bucket}.inc.probe.{}", crate::lease_token());
            let probe2_id = format!("hgl.probe.{cur_id}.{}", crate::lease_token());
            match self
                .publish_fenced_kv_raw(
                    bucket,
                    &dest_key,
                    KvWrite::Put(&dest_payload),
                    FenceCondition::Stream {
                        stream: &store.stream_name,
                        token: cur_tip,
                        incarnation: Some((&selected_subj, dest_rev)),
                        expected_last_msg_id: None,
                    },
                    Some(&probe2_id),
                )
                .await
            {
                Err(PublishFencedError::WrongLastSequence) => {
                    let (after_id, after_tip) = stream_state(store, &self.url)
                        .await
                        .map_err(StreamFenceCheckError::Other)?;
                    if after_id != bucket_id {
                        return Err(StreamFenceCheckError::BucketReplaced);
                    }
                    if after_tip == cur_tip
                        && last_revision(store, &self.url, &dest_key)
                            .await
                            .map_err(StreamFenceCheckError::Other)?
                            == dest_rev
                    {
                        incarnation_proved = true;
                        break;
                    }
                    // Concurrent write in the same incarnation raced the tip; retry.
                }
                Err(PublishFencedError::WrongLastMessageId) => {
                    return Err(StreamFenceCheckError::Other(BusError::FenceUnsupported(
                        format!(
                            "unexpected wrong-last-message-id during incarnation probe on {bucket}/{dest_key}"
                        ),
                    )));
                }
                Ok(_) => {
                    return Err(StreamFenceCheckError::Other(BusError::FenceUnsupported(
                        format!(
                            "a mismatched incarnation-subject write to {bucket}/{dest_key} was accepted"
                        ),
                    )));
                }
                Err(PublishFencedError::Other(e)) => return Err(StreamFenceCheckError::Other(e)),
            }
        }
        if !incarnation_proved {
            return Err(StreamFenceCheckError::Other(BusError::FenceUnsupported(
                format!("{bucket} kept advancing during the incarnation fence check; try again"),
            )));
        }

        // Probe 3: matching stream sequence + mismatched Nats-Expected-Last-Msg-Id.
        // Strictly require 10070 (WrongLastMessageId); retry or fail closed on 10071.
        let mut msg_id_proved = false;
        for _ in 0..FENCE_CHECK_ATTEMPTS {
            let (cur_id, cur_tip) = stream_state(store, &self.url)
                .await
                .map_err(StreamFenceCheckError::Other)?;
            if cur_id != bucket_id {
                return Err(StreamFenceCheckError::BucketReplaced);
            }
            if cur_tip == 0 {
                return Err(StreamFenceCheckError::Other(BusError::FenceUnsupported(
                    format!("{bucket} became empty during the message-id fence check; try again"),
                )));
            }
            let mismatch = format!("hgl.probe.mismatch.{}", crate::lease_token());
            let probe3_id = format!("hgl.probe.{cur_id}.{}", crate::lease_token());
            match self
                .publish_fenced_kv_raw(
                    bucket,
                    probe_key,
                    KvWrite::Put(b"fence probe"),
                    FenceCondition::Stream {
                        stream: &store.stream_name,
                        token: cur_tip,
                        incarnation: None,
                        expected_last_msg_id: Some(&mismatch),
                    },
                    Some(&probe3_id),
                )
                .await
            {
                Err(PublishFencedError::WrongLastMessageId) => {
                    msg_id_proved = true;
                    break;
                }
                Err(PublishFencedError::WrongLastSequence) => {
                    // Sequence raced; retry without treating 10071 as msg-id proof.
                    continue;
                }
                Ok(_) => {
                    return Err(StreamFenceCheckError::Other(BusError::FenceUnsupported(
                        format!(
                            "a mismatched Nats-Expected-Last-Msg-Id write to {bucket}/{probe_key} was accepted"
                        ),
                    )));
                }
                Err(PublishFencedError::Other(e)) => return Err(StreamFenceCheckError::Other(e)),
            }
        }
        if !msg_id_proved {
            return Err(StreamFenceCheckError::Other(BusError::FenceUnsupported(
                format!("{bucket} kept advancing during the message-id fence check; try again"),
            )));
        }

        if stream_identity(store, &self.url)
            .await
            .map_err(StreamFenceCheckError::Other)?
            != bucket_id
        {
            return Err(StreamFenceCheckError::BucketReplaced);
        }

        let after = last_revision(store, &self.url, probe_key)
            .await
            .map_err(StreamFenceCheckError::Other)?;
        if after != own {
            return Err(StreamFenceCheckError::Other(BusError::FenceUnsupported(
                format!(
                    "{bucket}/{probe_key} was written during the stream fence check, so its refusal proves nothing; try again"
                ),
            )));
        }
        if self.client.server_info().server_id != info.server_id {
            return Err(StreamFenceCheckError::Other(BusError::FenceUnsupported(
                "the connection moved to another server during the stream fence check; try again"
                    .into(),
            )));
        }
        *self
            .stream_fence_checked
            .lock()
            .expect("the stream fence check") = Some(info.server_id);
        Ok(())
    }

    /// Confirm that `lease` belongs to `self`'s `HGL_LOCKS` bucket, refresh it by CAS,
    /// verify the reply arrived inside `locks_max_age`, and verify `self` still observes
    /// `lease`'s exact record. Returns the confirmation deadline (`started + locks_max_age`)
    /// when `locks_max_age > 0`, so callers can carry it through subsequent awaited reads.
    async fn confirm_lease_on_bus(
        &self,
        lease: &mut Lease,
        locks_max_age: Duration,
    ) -> Result<Option<Instant>> {
        let name = lease.name().to_string();
        let lost = || BusError::LeaseLost { name: name.clone() };
        if self.locks_identity().await? != lease.identity()
            || self.lock_get(&name).await?.as_ref() != Some(lease.record())
        {
            return Err(lost());
        }
        let started = Instant::now();
        lease.refresh().await?;
        let deadline = (locks_max_age > Duration::ZERO).then(|| started + locks_max_age);
        if deadline.is_some_and(|d| Instant::now() >= d) {
            return Err(lost());
        }
        if self.locks_identity().await? != lease.identity()
            || self.lock_get(&name).await?.as_ref() != Some(lease.record())
        {
            return Err(lost());
        }
        if deadline.is_some_and(|d| Instant::now() >= d) {
            return Err(lost());
        }
        Ok(deadline)
    }

    /// Install a stream-fenced epoch in `bucket`/`epoch_key` bound to `lease`, `HGL_LOCKS`,
    /// and `bucket`'s permanent incarnation anchor (`inc.<bucket_id>`), then verify the
    /// server's fence capabilities via [`Bus::stream_fence_check`] and reconfirm lease
    /// ownership through the final awaited read before returning.
    ///
    /// The epoch's `holder` is always derived from `lease.record().holder`.
    pub(crate) async fn install_stream_epoch(
        &self,
        store: &kv::Store,
        bucket: &str,
        epoch_key: &str,
        probe_key: &str,
        lease: &mut Lease,
    ) -> Result<InstalledEpoch> {
        check_kv_key(epoch_key)?;
        check_kv_key(probe_key)?;
        check_server_version(&self.client.server_info().version)?;
        let locks_id = lease.identity();
        let generation = lease.generation();
        let holder = lease.record().holder.clone();
        let locks_max_age = self.locks_max_age().await?;

        // Bind destination `self` to `lease` before reading or touching `bucket`.
        if self.locks_identity().await? != locks_id
            || self.lock_get(lease.name()).await?.as_ref() != Some(lease.record())
        {
            return Err(BusError::LeaseLost {
                name: lease.name().to_string(),
            });
        }

        for _ in 0..EPOCH_INSTALL_ATTEMPTS {
            let (bucket_id, last_seq) = stream_state(store, &self.url).await?;
            let cur_epoch = match live_entry_at(store, &self.url, epoch_key).await? {
                Some(entry) => serde_json::from_slice::<FenceEpoch>(&entry.value).ok(),
                None => None,
            };
            if cur_epoch
                .as_ref()
                .is_some_and(|cur| cur.is_newer_than(locks_id, generation))
            {
                return Err(BusError::LeaseLost {
                    name: lease.name().to_string(),
                });
            }

            let inc_entry = if last_seq == 0 {
                None
            } else {
                match find_incarnation_anchor(&self.js, store, &self.url, bucket, bucket_id).await?
                {
                    AnchorLookup::Found {
                        subject, revision, ..
                    } => Some((subject, revision)),
                    AnchorLookup::Missing => None,
                    AnchorLookup::BucketReplaced => {
                        return Err(BusError::LeaseLost {
                            name: lease.name().to_string(),
                        });
                    }
                }
            };

            // Establish a per-bootstrap-attempt permanent incarnation anchor key
            // `inc.<bucket_id>.<nonce>` before any epoch write so every subsequent epoch
            // install and write is fenced at commit time even across expired tips, untagged
            // tips, JetStream restarts, and delayed sibling bootstrap installs.
            let Some((inc_subj, inc_seq)) = inc_entry else {
                let (tip_incarnation, tip_msg_id) = if last_seq == 0 {
                    (None, None)
                } else {
                    match raw_tip_at(store, &self.url, last_seq).await? {
                        Some((tip_subject, msg_id)) if !msg_id.is_empty() => {
                            (Some((tip_subject, last_seq)), Some(msg_id))
                        }
                        _ => {
                            return Err(BusError::FenceUnsupported(format!(
                                "{bucket} has no incarnation anchor at sequence {last_seq} and its tip has no message ID to fence at commit"
                            )));
                        }
                    }
                };
                self.confirm_lease_on_bus(lease, locks_max_age).await?;
                let inc_key = new_incarnation_key(bucket_id);
                let inc_msg_id = format!(
                    "hgl.inc.{bucket_id}.{generation}.{}.{}",
                    last_seq + 1,
                    crate::lease_token()
                );
                let inc_payload = bucket_id.to_string();
                let server = self.client.server_info().server_id;
                let created = self
                    .publish_fenced_kv(
                        bucket,
                        &inc_key,
                        KvWrite::Put(inc_payload.as_bytes()),
                        FenceCondition::Stream {
                            stream: &store.stream_name,
                            token: last_seq,
                            incarnation: tip_incarnation
                                .as_ref()
                                .map(|(s, seq)| (s.as_str(), *seq)),
                            expected_last_msg_id: tip_msg_id.as_deref(),
                        },
                        Some(&inc_msg_id),
                    )
                    .await;
                if self.client.server_info().server_id != server {
                    return Err(unanswered(
                        self,
                        bucket,
                        &inc_key,
                        "the connection moved to another server during incarnation anchor install",
                    ));
                }
                match created {
                    Ok(_) => continue,
                    Err(BusError::Fenced { .. }) => continue,
                    Err(e) => return Err(e),
                }
            };

            // Confirm lease ownership on `self` after reading the epoch and before publish.
            self.confirm_lease_on_bus(lease, locks_max_age).await?;

            let epoch = FenceEpoch {
                holder: holder.clone(),
                at: utc_now_stamp(),
                generation,
                locks: locks_id.to_string(),
            };
            let bytes = serde_json::to_vec(&epoch)
                .map_err(|e| nats(&format!("encoding {bucket}/{epoch_key}"), e))?;
            let msg_id = stream_msg_id(bucket_id, generation, last_seq + 1);
            let server = self.client.server_info().server_id;
            let published = self
                .publish_fenced_kv(
                    bucket,
                    epoch_key,
                    KvWrite::Put(&bytes),
                    FenceCondition::Stream {
                        stream: &store.stream_name,
                        token: last_seq,
                        incarnation: Some((&inc_subj, inc_seq)),
                        expected_last_msg_id: None,
                    },
                    Some(&msg_id),
                )
                .await;
            if self.client.server_info().server_id != server {
                return Err(unanswered(
                    self,
                    bucket,
                    epoch_key,
                    "the connection moved to another server during epoch install",
                ));
            }
            match published {
                Ok(seq) => {
                    if stream_identity(store, &self.url).await? != bucket_id {
                        return Err(BusError::LeaseLost {
                            name: lease.name().to_string(),
                        });
                    }
                    match self
                        .stream_fence_check_checked(store, bucket, probe_key, Some(bucket_id))
                        .await
                    {
                        Ok(()) => {}
                        Err(StreamFenceCheckError::BucketReplaced) => {
                            return Err(BusError::LeaseLost {
                                name: lease.name().to_string(),
                            });
                        }
                        Err(StreamFenceCheckError::Other(e)) => return Err(e),
                    }
                    // Reconfirm lease ownership and verify the stream tip while staying
                    // strictly inside the confirmation deadline through the final read.
                    let confirmed_until = self.confirm_lease_on_bus(lease, locks_max_age).await?;
                    if stream_state(store, &self.url).await? != (bucket_id, seq)
                        || confirmed_until.is_some_and(|d| Instant::now() >= d)
                    {
                        return Err(BusError::LeaseLost {
                            name: lease.name().to_string(),
                        });
                    }
                    return Ok(InstalledEpoch {
                        seq,
                        inc_subject: inc_subj,
                        inc_seq,
                        bucket_identity: bucket_id,
                        locks_max_age,
                        confirmed_until,
                        epoch,
                    });
                }
                Err(BusError::Fenced { .. }) => continue,
                Err(e) => return Err(e),
            }
        }
        Err(BusError::LeaseLost {
            name: lease.name().to_string(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions() {
        assert_eq!(server_version("2.15.3"), Some((2, 15, 3)));
        assert_eq!(server_version("v2.11.0-RC.1"), Some((2, 11, 0)));
        assert_eq!(server_version("2.10"), Some((2, 10, 0)));
        assert_eq!(server_version("x"), None);
        assert!(server_version("2.10.29").unwrap() < FENCE_MIN_SERVER);
        // r6's finding 2 on #254: 2.11.0 to 2.11.6 can skip the filter comparison.
        assert!(server_version("2.11.0").unwrap() < FENCE_MIN_SERVER);
        assert!(server_version("2.11.6").unwrap() < FENCE_MIN_SERVER);
        assert!(server_version("2.11.7").unwrap() >= FENCE_MIN_SERVER);
        assert!(server_version("2.12.0").unwrap() >= FENCE_MIN_SERVER);
        assert!(!fence_supported("2.11.6") && fence_supported("v2.11.7") && !fence_supported("x"));
        // r6's finding 4: one token, so a dotted repository is not under its parent.
        assert_eq!(
            Bus::state_filter("landing.alpha."),
            "$KV.HGL_STATE.landing.alpha.*"
        );
    }

    #[test]
    fn epoch_ordering_is_bound_to_locks_identity() {
        let ep = FenceEpoch {
            holder: "gen-b".into(),
            at: "20261203T030000Z".into(),
            generation: 10,
            locks: "123456789".into(),
        };
        assert_eq!(ep.locks_identity(), Some(123456789));
        assert!(ep.is_newer_than(123456789, 9));
        assert!(!ep.is_newer_than(123456789, 10));
        assert!(!ep.is_newer_than(123456789, 11));
        assert!(!ep.is_newer_than(999999999, 1));
        assert!(ep.matches(123456789, 10));
        assert!(!ep.matches(999999999, 10));
        assert!(!ep.matches(123456789, 9));
    }

    #[test]
    fn nats_ttl_formatting_requires_whole_seconds_at_least_one() {
        assert_eq!(format_nats_ttl(Duration::from_secs(1)).unwrap(), "1s");
        assert_eq!(format_nats_ttl(Duration::from_secs(3600)).unwrap(), "3600s");
        assert!(format_nats_ttl(Duration::ZERO).is_err());
        assert!(format_nats_ttl(Duration::from_millis(500)).is_err());
        assert!(format_nats_ttl(Duration::from_millis(1500)).is_err());
    }

    #[test]
    fn stream_msg_ids_and_incarnation_keys_are_distinct() {
        let a = stream_msg_id(100, 1, 2);
        let b = stream_msg_id(200, 1, 2);
        let c = stream_msg_id(100, 2, 2);
        let d = stream_msg_id(100, 1, 3);
        assert_ne!(a, b);
        assert_ne!(a, c);
        assert_ne!(a, d);
        let k1 = new_incarnation_key(123);
        let k2 = new_incarnation_key(123);
        assert!(k1.starts_with("inc.123."));
        assert!(k2.starts_with("inc.123."));
        assert_ne!(k1, k2);
    }

    #[test]
    fn rfc3339_nanos_matches_offset_datetime() {
        let parsed = parse_rfc3339_nanos("2026-12-03T12:34:56.789123456Z").unwrap();
        let expected = time::OffsetDateTime::from_unix_timestamp_nanos(parsed).unwrap();
        assert_eq!(parsed, expected.unix_timestamp_nanos());
        assert_eq!(expected.year(), 2026);
        assert_eq!(expected.nanosecond(), 789_123_456);
    }
}
