//! Subscription usage (PROTO-23, PROTO-24): `HGL_USAGE` keeps the newest record per login,
//! compared on `observed_at`; each record that wins its key also goes to `hgl.usage.<key>`
//! on `HGL_USAGE_LOG`, the history, with an E2 sidecar on `HGL_EVENTS`.

use std::collections::BTreeMap;

use async_nats::jetstream::context::{Publish, PublishErrorKind};
use async_nats::jetstream::kv;
use async_nats::jetstream::message::StreamMessage;
use async_nats::jetstream::stream::{LastRawMessageErrorKind, Stream};
use hgl_ai_proto::{
    KV_USAGE, ProviderTurnUsage, QuotaRefusal, Runtime, STREAM_USAGE, UsageLabel, UsageRecord,
    check_account, check_label, parse_stamp, usage_key, usage_label_key, utc_now_stamp,
};
use serde::{Deserialize, Serialize};

/// Quota events link back to the last observation on the same subject, or 0 if none.
const OBSERVATION_SEQUENCE: &str = "Hgl-Usage-Observation-Sequence";
/// Profile-to-account identity keys in `HGL_USAGE`: `profile.<host>.<name>`.
const PROFILE_PREFIX: &str = "profile.";

/// The account a profile most recently reported on a host, ordered by its observation
/// time. Its `observed_at` is the report whose account observation must be readable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageProfile {
    pub runtime: Runtime,
    pub account: String,
    pub observed_at: String,
}

use crate::{
    APPEND_ATTEMPTS, Bus, BusError, MAX_VALUE_BYTES, Result, backoff, keys, live_entry, missing,
    nats, publish_error, put_json,
};

/// What [`Bus::usage_put`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UsagePut {
    /// The record is the newest: written at this revision and sent to the history, at
    /// `history_seq` (0 when a newer observation replaced it before this writer published
    /// it, and the replacer published it first).
    Written { revision: u64, history_seq: u64 },
    /// The hub holds an observation at least as new, from `host` at `observed_at`; nothing
    /// was written.
    Stale { host: String, observed_at: String },
}

impl Bus {
    /// Read the exact subscription observation, failing on an unreadable or mis-keyed record.
    pub async fn usage_observation(
        &self,
        runtime: Runtime,
        account: &str,
    ) -> Result<Option<UsageRecord>> {
        check_account(account)?;
        let key = usage_key(runtime, account);
        let store = self.store(&self.usage, KV_USAGE).await?;
        let Some(entry) = live_entry(store, &key).await? else {
            return Ok(None);
        };
        let record: UsageRecord = serde_json::from_slice(&entry.value)
            .map_err(|_| nats("reading usage observation", "invalid record"))?;
        record.validate()?;
        if record.key() != key {
            return Err(nats(
                "reading usage observation",
                "record key does not match",
            ));
        }
        Ok(Some(record))
    }

    /// Keep the account a host's profile most recently reported, ordered by observation
    /// time and separately from account observations (hgl-ai#2188): a login change replaces
    /// the profile's current account on that host, and two hosts binding the same profile
    /// name keep their own identities.
    async fn remember_profile(&self, store: &kv::Store, rec: &UsageRecord) -> Result<()> {
        let Some(profile) = &rec.profile else {
            return Ok(());
        };
        let key = format!("{PROFILE_PREFIX}{}.{profile}", rec.host);
        let new_at = parse_stamp(&rec.observed_at);
        let identity = UsageProfile {
            runtime: rec.runtime,
            account: rec.account.clone(),
            observed_at: rec.observed_at.clone(),
        };
        let value =
            serde_json::to_vec(&identity).map_err(|e| nats(&format!("encoding {key}"), e))?;
        let kv_subject = self.kv_subject(KV_USAGE, &key);
        let held = live_entry(store, &key).await?;
        if let Some(previous) = held
            .as_ref()
            .and_then(|entry| serde_json::from_slice::<UsageProfile>(&entry.value).ok())
            && let Some(old_at) = parse_stamp(&previous.observed_at)
        {
            let same = previous.runtime == rec.runtime && previous.account == rec.account;
            if new_at.is_none_or(|new_at| old_at > new_at || (old_at == new_at && same)) {
                return Ok(());
            }
        }
        let expected = held.as_ref().map_or(0, |entry| entry.revision);
        self.guarded(&kv_subject, async {
            if expected == 0 {
                store
                    .create(&key, value.clone().into())
                    .await
                    .map_err(|e| match e.kind() {
                        kv::CreateErrorKind::AlreadyExists => conflict(&key, 0),
                        _ => nats(&format!("writing usage {key}"), e),
                    })
            } else {
                store
                    .update(&key, value.clone().into(), expected)
                    .await
                    .map_err(|e| match e.kind() {
                        kv::UpdateErrorKind::WrongLastRevision => conflict(&key, expected),
                        _ => nats(&format!("writing usage {key}"), e),
                    })
            }
        })
        .await
        .map(|_| ())
    }

    /// Write `HGL_USAGE/<runtime>.<account>` if `rec` is newer than what it holds
    /// (compare-and-set on `observed_at`, so of several hosts reporting one login the
    /// newest observation stays), then publish it to the history.
    pub async fn usage_put(&self, rec: &UsageRecord) -> Result<UsagePut> {
        rec.validate()?;
        let key = rec.key();
        let new_at = parse_stamp(&rec.observed_at);
        let store = self.store(&self.usage, KV_USAGE).await?;
        let kv_subject = self.kv_subject(KV_USAGE, &key);
        for attempt in 0..APPEND_ATTEMPTS {
            if let Err(e) = self.remember_profile(store, rec).await {
                match e {
                    BusError::Conflict { .. } => {
                        tokio::time::sleep(backoff(attempt)).await;
                        continue;
                    }
                    e => return Err(e),
                }
            }
            let held = live_entry(store, &key).await?;
            // Only a valid record under its own key is an observation that won the key; any
            // other value is overwritten and never reaches the history.
            let previous = held.as_ref().and_then(|entry| winning(&entry.value, &key));
            if let Some((entry, old)) = held.as_ref().zip(previous.as_ref()) {
                let old_at = parse_stamp(&old.observed_at);
                let stale = old_at.is_some() && old_at >= new_at;
                // An equal observation finds a stop between the two writes; a newer one is
                // about to replace the held record, so the history gets it first and a newer
                // observation never strands it (PROTO-24, hgl-ai#1586).
                if old_at == new_at || !stale {
                    match self
                        .usage_history_repair(store, old, &entry.value, entry.revision)
                        .await
                    {
                        Ok(Repair::Recorded(_)) => {}
                        Ok(Repair::Moved) | Err(BusError::Conflict { .. }) => {
                            tokio::time::sleep(backoff(attempt)).await;
                            continue;
                        }
                        Err(e) => return Err(e),
                    }
                }
                if stale {
                    return Ok(UsagePut::Stale {
                        host: old.host.clone(),
                        observed_at: old.observed_at.clone(),
                    });
                }
            }
            let expected = held.as_ref().map_or(0, |entry| entry.revision);
            let mut observed = rec.clone();
            observed.inherit_exhaustion(previous.as_ref());
            let value =
                serde_json::to_vec(&observed).map_err(|e| nats(&format!("encoding {key}"), e))?;
            if value.len() > MAX_VALUE_BYTES {
                return Err(BusError::Nats(format!(
                    "usage {key} would be {} bytes; the limit is {MAX_VALUE_BYTES}",
                    value.len()
                )));
            }
            let res = self
                .guarded(&kv_subject, async {
                    if expected == 0 {
                        // A deleted key counts as absent (`create` replaces a tombstone).
                        store
                            .create(&key, value.clone().into())
                            .await
                            .map_err(|e| match e.kind() {
                                kv::CreateErrorKind::AlreadyExists => conflict(&key, 0),
                                _ => nats(&format!("writing usage {key}"), e),
                            })
                    } else {
                        store
                            .update(&key, value.clone().into(), expected)
                            .await
                            .map_err(|e| match e.kind() {
                                kv::UpdateErrorKind::WrongLastRevision => conflict(&key, expected),
                                _ => nats(&format!("writing usage {key}"), e),
                            })
                    }
                })
                .await;
            match res {
                Ok(revision) => {
                    let history_seq = self
                        .usage_history_written(store, &observed, &value, revision)
                        .await?;
                    return Ok(UsagePut::Written {
                        revision,
                        history_seq,
                    });
                }
                Err(BusError::Conflict { .. }) => tokio::time::sleep(backoff(attempt)).await,
                Err(e) => return Err(e),
            }
        }
        Err(conflict(&key, 0))
    }

    /// After `rec`, a host's current login of its runtime, was reported: mark the other
    /// records of the same runtime that this host last reported (no profile) as replaced
    /// by it, so a login the host signed out of stops looking current. A newer
    /// observation of such a login from any host replaces the record and clears the mark.
    /// Only a record the host observed before `rec` is marked: a late or stale report never
    /// hides a login the host reported later (hgl-ai#1585). When the host already holds a
    /// profile-less record of the runtime reported after `rec`, mark `rec`'s own record
    /// `replaced_by` the newest of them if the KV still holds `rec`'s observation unmarked
    /// (same host, same `observed_at`, no profile; hgl-ai#1923), and leave other records
    /// untouched. Observations stamp the second, so of two in the same second the one
    /// written to the KV first is the earlier, and only while the KV holds `rec`'s own
    /// observation unmarked: a stale report, or one already replaced, marks nothing of its
    /// second. Call it after [`Bus::usage_put`]. Returns the keys marked. A record with a
    /// profile is one of several logins the host holds at once and replaces nothing.
    pub async fn usage_supersede(&self, rec: &UsageRecord) -> Result<Vec<String>> {
        rec.validate()?;
        let mut marked = Vec::new();
        if rec.profile.is_some() {
            return Ok(marked);
        }
        let store = self.store(&self.usage, KV_USAGE).await?;
        let own = rec.key();
        let prefix = format!("{}.", rec.runtime);
        // The KV revision of `rec`'s own record, when that record is this observation and
        // current: it orders a record of the same second (hgl-ai#1922) and gates marking
        // `rec`'s own record when a newer login is already held (hgl-ai#1923).
        let own_revision = live_entry(store, &own).await?.and_then(|e| {
            winning(&e.value, &own)
                .filter(|r| {
                    r.host == rec.host
                        && r.profile.is_none()
                        && r.observed_at == rec.observed_at
                        && r.replaced_by.is_none()
                })
                .map(|_| e.revision)
        });
        let names = keys(self, store, |k| k.starts_with(&prefix) && k != own).await?;
        let mut earlier = Vec::new();
        let mut newest: Option<(chrono::DateTime<chrono::Utc>, bool, u64, String)> = None;
        for key in names {
            let Some(e) = live_entry(store, &key).await? else {
                continue;
            };
            let Some(other) = winning(&e.value, &key) else {
                continue;
            };
            if other.host != rec.host
                || other.profile.is_some()
                || other.runtime != rec.runtime
                || other.account == rec.account
            {
                continue;
            }
            if let Some(rank) = reported_after(&other, e.revision, rec, own_revision) {
                if newest
                    .as_ref()
                    .is_none_or(|best| rank > (best.0, best.1, best.2))
                {
                    newest = Some((rank.0, rank.1, rank.2, other.account));
                }
            } else if other.replaced_by.as_deref() != Some(rec.account.as_str())
                && reported_before(&other, e.revision, rec, own_revision)
            {
                earlier.push(key);
            }
        }
        if let Some((_, _, _, replacer)) = newest {
            if own_revision.is_some() {
                let kv_subject = self.kv_subject(KV_USAGE, &own);
                for attempt in 0..APPEND_ATTEMPTS {
                    let Some(e) = live_entry(store, &own).await? else {
                        break;
                    };
                    let Some(mut held) = winning(&e.value, &own) else {
                        break;
                    };
                    if held.host != rec.host
                        || held.profile.is_some()
                        || held.observed_at != rec.observed_at
                        || held.replaced_by.is_some()
                    {
                        break;
                    }
                    // The history gets the observation as it won the key before the mark
                    // changes the stored bytes (hgl-ai#1586).
                    match self
                        .usage_history_repair(store, &held, &e.value, e.revision)
                        .await
                    {
                        Ok(Repair::Recorded(_)) => {}
                        Ok(Repair::Moved) | Err(BusError::Conflict { .. }) => {
                            tokio::time::sleep(backoff(attempt)).await;
                            continue;
                        }
                        Err(err) => return Err(err),
                    }
                    held.replaced_by = Some(replacer.clone());
                    let value = serde_json::to_vec(&held)
                        .map_err(|e| nats(&format!("encoding {own}"), e))?;
                    let res = self
                        .guarded(&kv_subject, async {
                            store
                                .update(&own, value.into(), e.revision)
                                .await
                                .map_err(|err| match err.kind() {
                                    kv::UpdateErrorKind::WrongLastRevision => {
                                        conflict(&own, e.revision)
                                    }
                                    _ => nats(&format!("marking usage {own}"), err),
                                })
                        })
                        .await;
                    match res {
                        Ok(_) => {
                            marked.push(own.clone());
                            break;
                        }
                        Err(BusError::Conflict { .. }) => {
                            tokio::time::sleep(backoff(attempt)).await;
                        }
                        Err(err) => return Err(err),
                    }
                }
            }
            return Ok(marked);
        }
        for key in earlier {
            let kv_subject = self.kv_subject(KV_USAGE, &key);
            for attempt in 0..APPEND_ATTEMPTS {
                let Some(e) = live_entry(store, &key).await? else {
                    break;
                };
                let Some(mut old) = winning(&e.value, &key) else {
                    break;
                };
                // Checked again on every retry: a write between the read and the update
                // can make the record newer than `rec`.
                if old.host != rec.host
                    || old.profile.is_some()
                    || old.runtime != rec.runtime
                    || old.account == rec.account
                    || old.replaced_by.as_deref() == Some(rec.account.as_str())
                    || !reported_before(&old, e.revision, rec, own_revision)
                {
                    break;
                }
                // The history gets the observation as it won the key before the mark
                // changes the stored bytes (hgl-ai#1586).
                match self
                    .usage_history_repair(store, &old, &e.value, e.revision)
                    .await
                {
                    Ok(Repair::Recorded(_)) => {}
                    Ok(Repair::Moved) | Err(BusError::Conflict { .. }) => {
                        tokio::time::sleep(backoff(attempt)).await;
                        continue;
                    }
                    Err(err) => return Err(err),
                }
                old.replaced_by = Some(rec.account.clone());
                let value =
                    serde_json::to_vec(&old).map_err(|e| nats(&format!("encoding {key}"), e))?;
                let res = self
                    .guarded(&kv_subject, async {
                        store
                            .update(&key, value.into(), e.revision)
                            .await
                            .map_err(|err| match err.kind() {
                                kv::UpdateErrorKind::WrongLastRevision => {
                                    conflict(&key, e.revision)
                                }
                                _ => nats(&format!("marking usage {key}"), err),
                            })
                    })
                    .await;
                match res {
                    Ok(_) => {
                        marked.push(key.clone());
                        break;
                    }
                    Err(BusError::Conflict { .. }) => tokio::time::sleep(backoff(attempt)).await,
                    Err(err) => return Err(err),
                }
            }
        }
        Ok(marked)
    }

    /// Delete every usage record of `account`, whatever its runtime (`hgl-ai usage forget`).
    /// A host still holding the login writes its record again at its next collection. The
    /// label and the history stay. Returns the keys deleted; a key still live after the
    /// retries is a [`BusError::Conflict`].
    pub async fn usage_forget(&self, account: &str) -> Result<Vec<String>> {
        check_account(account)?;
        let store = self.store(&self.usage, KV_USAGE).await?;
        let suffix = format!(".{account}");
        let names = keys(self, store, |k| {
            k.ends_with(&suffix) && !k.starts_with("label.") && !k.starts_with(PROFILE_PREFIX)
        })
        .await?;
        let mut gone = Vec::new();
        for key in names {
            let subject = self.kv_subject(KV_USAGE, &key);
            // Gone, by this call or another: a key still live when the retries run out is
            // a conflict, never a quiet success.
            let mut settled = false;
            for attempt in 0..APPEND_ATTEMPTS {
                let Some(e) = live_entry(store, &key).await? else {
                    settled = true;
                    break;
                };
                // The history keeps what the KV loses: a winner whose writer has not yet
                // published it gets its row first, and only that revision is purged
                // (hgl-ai#1922).
                if let Some(held) = winning(&e.value, &key) {
                    match self
                        .usage_history_repair(store, &held, &e.value, e.revision)
                        .await
                    {
                        Ok(Repair::Recorded(_)) => {}
                        Ok(Repair::Moved) | Err(BusError::Conflict { .. }) => {
                            tokio::time::sleep(backoff(attempt)).await;
                            continue;
                        }
                        Err(err) => return Err(err),
                    }
                }
                let res = self
                    .guarded(&subject, async {
                        store
                            .purge_expect_revision(&key, Some(e.revision))
                            .await
                            .map_err(|err| match err.kind() {
                                kv::UpdateErrorKind::WrongLastRevision => {
                                    conflict(&key, e.revision)
                                }
                                _ => nats(&format!("deleting {key}"), err),
                            })
                    })
                    .await;
                match res {
                    Ok(()) => {
                        gone.push(key.clone());
                        settled = true;
                        break;
                    }
                    Err(BusError::Conflict { .. }) => tokio::time::sleep(backoff(attempt)).await,
                    Err(err) => return Err(err),
                }
            }
            if !settled {
                return Err(conflict(&key, 0));
            }
        }
        Ok(gone)
    }

    /// Publish a refusal without updating the latest usage record in KV.
    pub async fn usage_quota_refusal(&self, event: &QuotaRefusal, turn_id: &str) -> Result<u64> {
        event.validate()?;
        let subject = event.subject();
        let msg_id = format!("quota_refusal.{turn_id}.{}", event.at);
        let payload = serde_json::to_vec(event)
            .map_err(|e| nats(&format!("encoding quota refusal for {subject}"), e))?;
        let stream = self.usage_stream().await?;
        for attempt in 0..APPEND_ATTEMPTS {
            let latest = usage_latest(&stream, &subject).await?;
            let expected = latest.as_ref().map_or(0, |m| m.sequence);
            let observation = latest.as_ref().map_or(0, observation_sequence);
            // Check the subject head at publish so a racing observation is never hidden
            // behind an event pointing to an older observation.
            let publish = Publish::build()
                .payload(payload.clone().into())
                .message_id(&msg_id)
                .header(OBSERVATION_SEQUENCE, observation.to_string())
                .expected_last_subject_sequence(expected);
            match self.publish_usage(&subject, publish, Some(expected)).await {
                Err(BusError::Conflict { .. }) => tokio::time::sleep(backoff(attempt)).await,
                Ok(seq) => {
                    self.publish_hub_event_best_effort(&hgl_ai_proto::Event::for_refusal(
                        turn_id, event,
                    ))
                    .await;
                    return Ok(seq);
                }
                Err(e) => return Err(e),
            }
        }
        Err(conflict(&subject, 0))
    }

    /// Publish one provider turn without replacing a subscription observation.
    pub async fn usage_provider_turn(
        &self,
        event: &ProviderTurnUsage,
        turn_id: &str,
    ) -> Result<u64> {
        event.validate()?;
        let subject = event.subject();
        let msg_id = format!("provider_turn.{turn_id}.{}", event.at);
        let payload = serde_json::to_vec(event).map_err(|e| nats("encoding provider turn", e))?;
        let stream = self.usage_stream().await?;
        for attempt in 0..APPEND_ATTEMPTS {
            let latest = usage_latest(&stream, &subject).await?;
            let expected = latest.as_ref().map_or(0, |m| m.sequence);
            let observation = latest.as_ref().map_or(0, observation_sequence);
            let publish = Publish::build()
                .payload(payload.clone().into())
                .message_id(&msg_id)
                .header(OBSERVATION_SEQUENCE, observation.to_string())
                .expected_last_subject_sequence(expected);
            match self.publish_usage(&subject, publish, Some(expected)).await {
                Err(BusError::Conflict { .. }) => tokio::time::sleep(backoff(attempt)).await,
                r => return r,
            }
        }
        Err(conflict(&subject, 0))
    }

    async fn usage_stream(&self) -> Result<Stream> {
        self.js
            .get_stream(STREAM_USAGE)
            .await
            .map_err(|e| missing(&format!("stream {STREAM_USAGE}"), e))
    }

    /// Publish the record this writer put at `revision` to the history, under the same
    /// guard as a repair: a writer that resumes after another published its record, even
    /// past the duplicate window, adds no second row or event. Returns the record's
    /// history sequence, or 0 when it has since left the KV unpublished by this writer
    /// (whoever replaced, marked or forgot it published it first).
    async fn usage_history_written(
        &self,
        store: &kv::Store,
        rec: &UsageRecord,
        value: &[u8],
        revision: u64,
    ) -> Result<u64> {
        for attempt in 0..APPEND_ATTEMPTS {
            match self.usage_history_repair(store, rec, value, revision).await {
                Ok(Repair::Recorded(seq)) => return Ok(seq),
                Ok(Repair::Moved) => return Ok(0),
                Err(BusError::Conflict { .. }) => tokio::time::sleep(backoff(attempt)).await,
                Err(e) => return Err(e),
            }
        }
        Err(conflict(&rec.subject(), 0))
    }

    /// A stop between the KV write and the history publish leaves the held record (read
    /// at `revision`; `value` is its encoding there) out of the history: publish it and its
    /// event when the history lacks it. The publish expects the subject's last sequence as
    /// read, so a writer that advanced the history meanwhile turns it into
    /// [`BusError::Conflict`] and the caller retries from fresh state. Whatever the history
    /// holds (it outlives `usage_forget`), the KV decides: the record is published while
    /// the KV still holds it at `revision`, and is [`Repair::Moved`] otherwise, as every
    /// writer that moves a record on (a newer put, a mark, a forget) publishes it first.
    /// A replaced mark is not part of the observation and is left out.
    async fn usage_history_repair(
        &self,
        store: &kv::Store,
        held: &UsageRecord,
        value: &[u8],
        revision: u64,
    ) -> Result<Repair> {
        let last = match self.usage_history_state(held).await? {
            HistoryState::Has { seq } => return Ok(Repair::Recorded(seq)),
            HistoryState::Lacks { last } => last,
        };
        // Read after the history: a writer that moves the record on publishes it first,
        // so a record the KV no longer holds at `revision` needs nothing from this caller.
        let current = live_entry(store, &held.key()).await?;
        if current.map(|e| e.revision) != Some(revision) {
            return Ok(Repair::Moved);
        }
        let (observed, value) = if held.replaced_by.is_some() {
            let mut unmarked = held.clone();
            unmarked.replaced_by = None;
            let value = serde_json::to_vec(&unmarked)
                .map_err(|e| nats(&format!("encoding {}", held.key()), e))?;
            (unmarked, value)
        } else {
            (held.clone(), value.to_vec())
        };
        let subject = observed.subject();
        let publish = Publish::build()
            .payload(value.into())
            .message_id(format!("{}.{}", observed.key(), observed.observed_at))
            .expected_last_subject_sequence(last);
        let seq = self.publish_usage(&subject, publish, Some(last)).await?;
        self.publish_hub_event_best_effort(&hgl_ai_proto::Event::for_usage(&observed))
            .await;
        Ok(Repair::Recorded(seq))
    }

    /// Where the history stands for `rec`: whether its latest retained observation, even
    /// when quota events follow it or the deduplication window has elapsed, is `rec`.
    async fn usage_history_state(&self, rec: &UsageRecord) -> Result<HistoryState> {
        let stream = self.usage_stream().await?;
        let subject = rec.subject();
        let Some(latest) = usage_latest(&stream, &subject).await? else {
            return Ok(HistoryState::Lacks { last: 0 });
        };
        let last = latest.sequence;
        let lacks = HistoryState::Lacks { last };
        let observed = match observation_sequence(&latest) {
            0 => return Ok(lacks),
            n if n == latest.sequence => latest,
            n => match stream.get_raw_message(n).await {
                Ok(m) => m,
                Err(e) if e.kind() == LastRawMessageErrorKind::NoMessageFound => return Ok(lacks),
                Err(e) => return Err(nats(&format!("reading the history of {subject}"), e)),
            },
        };
        let Some(history) = (observed.subject.as_str() == subject)
            .then(|| serde_json::from_slice::<UsageRecord>(&observed.payload).ok())
            .flatten()
        else {
            return Ok(lacks);
        };
        if history.observed_at == rec.observed_at {
            return Ok(HistoryState::Has {
                seq: observed.sequence,
            });
        }
        Ok(lacks)
    }

    async fn publish_usage(
        &self,
        subject: &str,
        publish: Publish,
        expected: Option<u64>,
    ) -> Result<u64> {
        self.guarded(subject, async {
            let ack = self
                .js
                .send_publish(subject.to_string(), publish)
                .await
                .map_err(|e| publish_error(subject, e))?
                .await
                .map_err(|e| match expected {
                    Some(seq) if e.kind() == PublishErrorKind::WrongLastSequence => {
                        conflict(subject, seq)
                    }
                    _ => publish_error(subject, e),
                })?;
            Ok(ack.sequence)
        })
        .await
    }

    /// The label in force for one account.
    pub async fn usage_account_label(&self, account: &str) -> Result<Option<String>> {
        check_account(account)?;
        let store = self.store(&self.usage, KV_USAGE).await?;
        let key = usage_label_key(account);
        match live_entry(store, &key).await? {
            Some(e) => serde_json::from_slice::<UsageLabel>(&e.value)
                .map(|l| Some(l.label))
                .map_err(|e| nats(&format!("reading usage {key}"), e)),
            None => Ok(None),
        }
    }

    /// The current account of each `(host, profile)` identity written with collected
    /// profile observations. Independent of which observation currently wins
    /// `HGL_USAGE/<runtime>.<account>`.
    pub async fn usage_profile_accounts(&self) -> Result<BTreeMap<(String, String), UsageProfile>> {
        let store = self.store(&self.usage, KV_USAGE).await?;
        let names = keys(self, store, |k| k.starts_with(PROFILE_PREFIX)).await?;
        let mut out = BTreeMap::new();
        for key in names {
            let Some(entry) = live_entry(store, &key).await? else {
                continue;
            };
            let Some(rest) = key.strip_prefix(PROFILE_PREFIX) else {
                continue;
            };
            let Some((host, profile)) = rest.split_once('.') else {
                continue;
            };
            if host.is_empty() || profile.is_empty() || host.contains('.') || profile.contains('.')
            {
                continue;
            }
            let Ok(identity) = serde_json::from_slice::<UsageProfile>(&entry.value) else {
                tracing::warn!(key, "skipping an unreadable usage profile mapping");
                continue;
            };
            if check_account(&identity.account).is_err() {
                continue;
            }
            out.insert((host.to_string(), profile.to_string()), identity);
        }
        Ok(out)
    }

    /// Every usage record, ordered by key, with the owner's labels in force (a label set
    /// or removed after a record was written shows at once).
    pub async fn usage(&self) -> Result<Vec<UsageRecord>> {
        let (records, labels) = self.usage_all().await?;
        Ok(records
            .into_iter()
            .map(|mut r| {
                // The label in force, not the one the record was written with.
                r.label = labels.get(&r.account).cloned();
                r
            })
            .collect())
    }

    /// Every label, by account fingerprint.
    pub async fn usage_labels(&self) -> Result<BTreeMap<String, String>> {
        Ok(self.usage_all().await?.1)
    }

    /// Label an account (`hgl-ai usage label`); `None` removes the label.
    pub async fn usage_label(&self, account: &str, label: Option<&str>) -> Result<()> {
        check_account(account)?;
        let store = self.store(&self.usage, KV_USAGE).await?;
        let key = usage_label_key(account);
        let subject = self.kv_subject(KV_USAGE, &key);
        match label {
            Some(l) => {
                check_label(l)?;
                let rec = UsageLabel {
                    label: l.to_string(),
                    set_at: utc_now_stamp(),
                };
                self.guarded(&subject, put_json(store, &key, &rec)).await
            }
            None => {
                self.guarded(&subject, async {
                    store
                        .purge(&key)
                        .await
                        .map_err(|e| nats(&format!("deleting {key}"), e))
                })
                .await
            }
        }
    }

    async fn usage_all(&self) -> Result<(Vec<UsageRecord>, BTreeMap<String, String>)> {
        let store = self.store(&self.usage, KV_USAGE).await?;
        let names = keys(self, store, |_| true).await?;
        let mut records = Vec::new();
        let mut labels = BTreeMap::new();
        for key in names {
            let Some(e) = live_entry(store, &key).await? else {
                continue;
            };
            if key.starts_with(PROFILE_PREFIX) {
                continue;
            }
            if let Some(account) = key.strip_prefix("label.") {
                match serde_json::from_slice::<UsageLabel>(&e.value) {
                    Ok(l) => {
                        labels.insert(account.to_string(), l.label);
                    }
                    Err(err) => tracing::warn!(key, "skipping an unreadable label: {err}"),
                }
                continue;
            }
            match serde_json::from_slice::<UsageRecord>(&e.value) {
                Ok(r) => records.push(r),
                Err(err) => tracing::warn!(key, "skipping an unreadable usage record: {err}"),
            }
        }
        Ok((records, labels))
    }
}

async fn usage_latest(stream: &Stream, subject: &str) -> Result<Option<StreamMessage>> {
    match stream.get_last_raw_message_by_subject(subject).await {
        Ok(m) => Ok(Some(m)),
        Err(e) if e.kind() == LastRawMessageErrorKind::NoMessageFound => Ok(None),
        Err(e) => Err(nats(&format!("reading the history of {subject}"), e)),
    }
}

fn observation_sequence(m: &StreamMessage) -> u64 {
    m.headers
        .get(OBSERVATION_SEQUENCE)
        .map_or(m.sequence, |h| h.as_str().parse().unwrap_or(0))
}

/// Where the history stands for a held record; `last` is the subject's last sequence
/// (0 for none).
enum HistoryState {
    /// The history's latest observation of the key is this one, at `seq`.
    Has { seq: u64 },
    /// The history's latest observation of the key is another, or there is none.
    Lacks { last: u64 },
}

/// What [`Bus::usage_history_repair`] found or did.
enum Repair {
    /// The history has the record at this sequence, or now has it there.
    Recorded(u64),
    /// The KV no longer holds the record at the revision read: whoever moved it published
    /// it first, and the caller's read is stale.
    Moved,
}

/// The record in `value` if it is a valid observation stored under its own `key`.
fn winning(value: &[u8], key: &str) -> Option<UsageRecord> {
    serde_json::from_slice::<UsageRecord>(value)
        .ok()
        .filter(|r| r.validate().is_ok() && r.key() == key)
}

/// Whether the host reported `old` (at KV revision `old_revision`) before `rec`: observed
/// in an earlier second, or in the same second and written to the KV before `rec`'s own
/// current record (`own_revision`). An unreadable stamp is never before.
fn reported_before(
    old: &UsageRecord,
    old_revision: u64,
    rec: &UsageRecord,
    own_revision: Option<u64>,
) -> bool {
    match (parse_stamp(&old.observed_at), parse_stamp(&rec.observed_at)) {
        (Some(old_at), Some(new_at)) if old_at == new_at => {
            own_revision.is_some_and(|own| old_revision < own)
        }
        (Some(old_at), Some(new_at)) => old_at < new_at,
        _ => false,
    }
}

/// Ordering rank for a same-host record observed after `rec`: `(observed_at, unmarked,
/// revision)`. In the same second only an unmarked record written to the KV after `rec`'s
/// own current record counts: a replaced record's KV revision is the mark's, not its
/// observation's (hgl-ai#1923).
fn reported_after(
    other: &UsageRecord,
    other_revision: u64,
    rec: &UsageRecord,
    own_revision: Option<u64>,
) -> Option<(chrono::DateTime<chrono::Utc>, bool, u64)> {
    let (Some(other_at), Some(rec_at)) = (
        parse_stamp(&other.observed_at),
        parse_stamp(&rec.observed_at),
    ) else {
        return None;
    };
    if other_at > rec_at {
        Some((other_at, other.replaced_by.is_none(), other_revision))
    } else if other_at == rec_at
        && other.replaced_by.is_none()
        && own_revision.is_some_and(|own| other_revision > own)
    {
        Some((other_at, true, other_revision))
    } else {
        None
    }
}

fn conflict(key: &str, expected: u64) -> BusError {
    BusError::Conflict {
        key: key.to_string(),
        expected,
    }
}
