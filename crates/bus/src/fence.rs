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
//!   asserted with `Nats-Expected-Last-Sequence: N` over the whole bucket stream. Unlike
//!   the subject-filter form, the stream's last sequence never moves backwards when
//!   TTL-limited purge markers expire at the tip.

use std::time::Duration;

use async_nats::jetstream::context::PublishErrorKind;
use async_nats::jetstream::kv;
use async_nats::{HeaderMap, HeaderValue, header};
use hgl_ai_proto::{KV_STATE, check_state_key, utc_now_stamp};
use semver::Version;
use serde::{Deserialize, Serialize};

use crate::leases::{stream_identity, stream_state};
use crate::{Bus, BusError, Lease, Result, check_kv_key, check_value_size, live_entry, nats};

/// The first nats-server whose `Nats-Expected-Last-Subject-Sequence-Subject` is honoured
/// whatever the header order (nats-io/nats-server 2.11.7's release notes).
pub const FENCE_MIN_SERVER: (u64, u64, u64) = (2, 11, 7);

/// Maximum retries when installing an epoch against concurrent bucket writes.
const EPOCH_INSTALL_ATTEMPTS: u32 = 16;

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

/// How a fenced KV publish asserts the store has not moved.
pub(crate) enum FenceCondition<'a> {
    /// Whole-bucket stream sequence (`Nats-Expected-Last-Sequence`).
    Stream { stream: &'a str, token: u64 },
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

/// Newest sequence of `key` in `store`, a delete or purge marker included (0: no message).
async fn last_revision(store: &kv::Store, key: &str) -> Result<u64> {
    let entry = store
        .entry(key)
        .await
        .map_err(|e| nats(&format!("reading {}/{key}", store.name), e))?;
    Ok(entry.map_or(0, |e| e.revision))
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
        let server = self.fence_server()?;
        let write = match value {
            Some(v) => KvWrite::Put(v.as_bytes()),
            None => KvWrite::Purge { marker_ttl: None },
        };
        let r = self
            .publish_fenced_kv(
                KV_STATE,
                key,
                write,
                FenceCondition::Subject { filter, token },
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

    /// Stream-level fenced write to `bucket`/`key`, asserting `Nats-Expected-Last-Sequence:
    /// token` on `KV_<bucket>`. Requires [`Bus::stream_fence_check`] to have passed on the
    /// server this connection is currently on.
    pub(crate) async fn stream_fenced_write(
        &self,
        bucket: &str,
        key: &str,
        write: KvWrite<'_>,
        token: u64,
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
                },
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
    /// subject-filter assertion), without the server-check guard.
    pub(crate) async fn publish_fenced_kv(
        &self,
        bucket: &str,
        key: &str,
        write: KvWrite<'_>,
        cond: FenceCondition<'_>,
    ) -> Result<u64> {
        check_kv_key(key)?;
        let payload = match write {
            KvWrite::Put(bytes) => {
                check_value_size(key, bytes.len())?;
                bytes.to_vec()
            }
            KvWrite::Purge { .. } => Vec::new(),
        };
        let mut h = HeaderMap::new();
        let (filter_desc, token) = match cond {
            FenceCondition::Stream { stream, token } => {
                h.insert(
                    header::NATS_EXPECTED_LAST_SEQUENCE,
                    HeaderValue::from(token),
                );
                (stream, token)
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
                (filter, token)
            }
        };
        if let KvWrite::Purge { marker_ttl } = write {
            h.insert("KV-Operation", HeaderValue::from("PURGE"));
            h.insert("Nats-Rollup", HeaderValue::from("sub"));
            if let Some(ttl) = marker_ttl {
                let formatted = format_nats_ttl(ttl)?;
                h.insert(header::NATS_MESSAGE_TTL, HeaderValue::from(formatted));
            }
        }
        let subject = self.kv_subject(bucket, key);
        self.guarded(&subject, async {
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
            ack.await.map(|a| a.sequence).map_err(|e| match e.kind() {
                PublishErrorKind::WrongLastSequence => BusError::Fenced {
                    key: key.to_string(),
                    filter: filter_desc.to_string(),
                    token,
                },
                PublishErrorKind::TimedOut | PublishErrorKind::BrokenPipe => {
                    unanswered(self, bucket, key, &e)
                }
                _ => nats(&format!("writing {bucket}/{key} (fenced)"), e),
            })
        })
        .await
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

    /// Whether this hub enforces stream-level `Nats-Expected-Last-Sequence` on `bucket`,
    /// checked once per connected server id (re-checked after reconnecting to another
    /// server). Probes `probe_key` asserting its own newest sequence, which is strictly
    /// behind the stream's last sequence once an epoch has been written. Fails closed with
    /// [`BusError::FenceUnsupported`] if accepted, if `probe_key` moved, or if the server
    /// version is below [`FENCE_MIN_SERVER`].
    pub(crate) async fn stream_fence_check(
        &self,
        store: &kv::Store,
        bucket: &str,
        probe_key: &str,
    ) -> Result<()> {
        check_kv_key(probe_key)?;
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
        check_server_version(&info.version)?;
        let own = last_revision(store, probe_key).await?;
        match self
            .publish_fenced_kv(
                bucket,
                probe_key,
                KvWrite::Put(b"fence probe"),
                FenceCondition::Stream {
                    stream: &store.stream_name,
                    token: own,
                },
            )
            .await
        {
            Err(BusError::Fenced { .. }) => {}
            Ok(_) => {
                let _ = store.purge(probe_key).await;
                return Err(BusError::FenceUnsupported(format!(
                    "a stale stream-fenced write to {bucket}/{probe_key} was accepted"
                )));
            }
            Err(e) => return Err(e),
        }
        let after = last_revision(store, probe_key).await?;
        if after != own {
            return Err(BusError::FenceUnsupported(format!(
                "{bucket}/{probe_key} was written during the stream fence check, so its refusal proves nothing; try again"
            )));
        }
        if self.client.server_info().server_id != info.server_id {
            return Err(BusError::FenceUnsupported(
                "the connection moved to another server during the stream fence check; try again"
                    .into(),
            ));
        }
        *self
            .stream_fence_checked
            .lock()
            .expect("the stream fence check") = Some(info.server_id);
        Ok(())
    }

    /// Install a stream-fenced epoch in `bucket`/`epoch_key` bound to `lease` and both
    /// bucket identities (`HGL_LOCKS` and `bucket`), then verify the server enforces
    /// `Nats-Expected-Last-Sequence` via [`Bus::stream_fence_check`].
    ///
    /// Each attempt reads `bucket`'s stream identity and last sequence, reads the current
    /// epoch (stopping with [`BusError::LeaseLost`] if a newer lease generation of the same
    /// `HGL_LOCKS` bucket already installed its epoch), confirms `lease` by CAS refresh in
    /// its own `HGL_LOCKS` bucket, and publishes the new epoch asserting
    /// `Nats-Expected-Last-Sequence`. Returns `(epoch_seq, bucket_identity, epoch)`.
    pub(crate) async fn install_stream_epoch(
        &self,
        store: &kv::Store,
        bucket: &str,
        epoch_key: &str,
        probe_key: &str,
        lease: &mut Lease,
        holder: &str,
    ) -> Result<(u64, i128, FenceEpoch)> {
        check_kv_key(epoch_key)?;
        check_kv_key(probe_key)?;
        check_server_version(&self.client.server_info().version)?;
        let locks_id = lease.identity();
        let generation = lease.generation();

        for _ in 0..EPOCH_INSTALL_ATTEMPTS {
            let (bucket_id, last_seq) = stream_state(store, &self.url).await?;
            if let Some(entry) = live_entry(store, epoch_key).await?
                && let Ok(current) = serde_json::from_slice::<FenceEpoch>(&entry.value)
                && current.is_newer_than(locks_id, generation)
            {
                return Err(BusError::LeaseLost {
                    name: lease.name().to_string(),
                });
            }
            // Confirm our lease in its original HGL_LOCKS bucket after reading the epoch.
            lease.refresh().await?;

            let epoch = FenceEpoch {
                holder: holder.to_string(),
                at: utc_now_stamp(),
                generation,
                locks: locks_id.to_string(),
            };
            let bytes = serde_json::to_vec(&epoch)
                .map_err(|e| nats(&format!("encoding {bucket}/{epoch_key}"), e))?;
            let server = self.client.server_info().server_id;
            let published = self
                .publish_fenced_kv(
                    bucket,
                    epoch_key,
                    KvWrite::Put(&bytes),
                    FenceCondition::Stream {
                        stream: &store.stream_name,
                        token: last_seq,
                    },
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
                    if stream_identity(store, &self.url).await? != bucket_id
                        || self.locks_identity().await? != locks_id
                    {
                        return Err(BusError::LeaseLost {
                            name: lease.name().to_string(),
                        });
                    }
                    self.stream_fence_check(store, bucket, probe_key).await?;
                    return Ok((seq, bucket_id, epoch));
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
}
