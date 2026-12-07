//! `HGL_BUILD` (recipes and run summaries), builder records in `HGL_HOSTS`, and the
//! replies of build jobs (docs/build.md, docs/protocol.md §3).

use std::time::{Duration, Instant};

use async_nats::jetstream::consumer::DeliverPolicy;
use async_nats::jetstream::stream::RawMessageErrorKind;
use async_nats::jetstream::{kv, stream};
use hgl_ai_proto::build::{BUILDER_PREFIX, BuilderRecord, KV_BUILD, builder_key};
use hgl_ai_proto::{KV_HOSTS, Note, STREAM_NOTES, Seat};

use super::{
    Bus, BusError, Result, check_kv_key, keys, kv_read, list_json_where, live_entry, missing, nats,
};

/// Revisions kept per `HGL_BUILD` key: a recipe's history (`recipe show --rev N`).
pub const BUILD_HISTORY: i64 = 64;

/// Provisioning entry of `HGL_BUILD`: file storage, history [`BUILD_HISTORY`], no age
/// limit (run summaries are trimmed by count by their writers).
pub(crate) const BUCKET: (&str, &str, stream::StorageType, i64, Duration) = (
    KV_BUILD,
    "hgl-ai build recipes and run summaries",
    stream::StorageType::File,
    BUILD_HISTORY,
    Duration::ZERO,
);

pub(crate) fn is_builder_key(k: &str) -> bool {
    k.starts_with(BUILDER_PREFIX)
}

/// One revision of an `HGL_BUILD` key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildEntry {
    pub value: Vec<u8>,
    pub revision: u64,
    /// Unix seconds of the write.
    pub created: i64,
}

const POLL: Duration = Duration::from_millis(500);

impl Bus {
    async fn build_store(&self) -> Result<&kv::Store> {
        self.store(&self.build, KV_BUILD).await
    }

    /// The latest value of `key` in `HGL_BUILD`, unless deleted.
    pub async fn build_get(&self, key: &str) -> Result<Option<BuildEntry>> {
        check_kv_key(key)?;
        let store = self.build_store().await?;
        Ok(live_entry(store, key).await?.map(entry))
    }

    /// The value of `key` at `revision`, if that revision is still kept and is a write.
    pub async fn build_get_revision(&self, key: &str, revision: u64) -> Result<Option<BuildEntry>> {
        check_kv_key(key)?;
        let store = self.build_store().await?;
        // Ask for this subject so a revision belonging to another key never enters
        // the client (or its diagnostics).
        let subject = format!("{}{key}", store.prefix);
        match store
            .stream
            .get_first_raw_message_by_subject(&subject, revision)
            .await
        {
            Ok(m)
                if m.subject.as_str() == subject
                    && m.sequence == revision
                    && kv_read::is_put(Some(&m.headers)) =>
            {
                Ok(Some(BuildEntry {
                    value: m.payload.to_vec(),
                    revision: m.sequence,
                    created: m.time.unix_timestamp(),
                }))
            }
            Ok(_) => Ok(None),
            Err(e) if e.kind() == RawMessageErrorKind::NoMessageFound => Ok(None),
            Err(e) => Err(nats(&format!("reading {key} at revision {revision}"), e)),
        }
    }

    /// Every kept revision of `key`, oldest first (deletes left out).
    pub async fn build_history(&self, key: &str) -> Result<Vec<BuildEntry>> {
        check_kv_key(key)?;
        let store = self.build_store().await?;
        let Some(latest) = live_entry(store, key).await? else {
            return Ok(Vec::new());
        };
        if self.uses_local_nkey_api() {
            return history_by_sequence(store, key, latest.revision).await;
        }
        let mut out = Vec::new();
        kv_read::read(self, store, key, DeliverPolicy::All, false, |m| {
            if kv_read::is_put(m.headers.as_ref()) {
                let info = m
                    .info()
                    .map_err(|e| nats("reading build revision metadata", e))?;
                out.push(BuildEntry {
                    value: m.payload.to_vec(),
                    revision: info.stream_sequence,
                    created: info.published.unix_timestamp(),
                });
            }
            Ok(())
        })
        .await?;
        Ok(out)
    }

    /// Write `key`; returns the new revision.
    pub async fn build_put(&self, key: &str, value: &[u8]) -> Result<u64> {
        check_kv_key(key)?;
        super::check_value_size(key, value.len())?;
        let store = self.build_store().await?;
        self.guarded(&self.kv_subject(KV_BUILD, key), async {
            store
                .put(key, value.to_vec().into())
                .await
                .map_err(|e| nats(&format!("writing {key}"), e))
        })
        .await
    }

    /// Include the latest delete marker when a trimmed build is redelivered.
    pub async fn build_revision(&self, key: &str) -> Result<u64> {
        check_kv_key(key)?;
        let store = self.build_store().await?;
        Ok(store
            .entry(key)
            .await
            .map_err(|e| nats("reading build revision", e))?
            .map_or(0, |e| e.revision))
    }

    /// Replace an active build configuration only at the observed revision, or create it
    /// if absent when `expected` is zero.
    pub async fn build_update(&self, key: &str, value: &[u8], expected: u64) -> Result<u64> {
        self.write_build_entry(key, value, (expected != 0).then_some(expected))
            .await
    }

    /// Replace a run at its exact revision. Zero requires a key with no history,
    /// so an intervening write and delete also fences a displaced builder.
    pub async fn build_update_revision(
        &self,
        key: &str,
        value: &[u8],
        revision: u64,
    ) -> Result<u64> {
        self.write_build_entry(key, value, Some(revision)).await
    }

    async fn write_build_entry(
        &self,
        key: &str,
        value: &[u8],
        revision: Option<u64>,
    ) -> Result<u64> {
        check_kv_key(key)?;
        super::check_value_size(key, value.len())?;
        let store = self.build_store().await?;
        let conflict = || BusError::Conflict {
            key: key.to_string(),
            expected: revision.unwrap_or(0),
        };
        self.guarded(&self.kv_subject(KV_BUILD, key), async {
            let Some(expected) = revision else {
                return store.create(key, value.to_vec().into()).await.map_err(|e| {
                    match e.kind() {
                        kv::CreateErrorKind::AlreadyExists => conflict(),
                        _ => nats(&format!("creating {key}"), e),
                    }
                });
            };
            store
                .update(key, value.to_vec().into(), expected)
                .await
                .map_err(|e| match e.kind() {
                    kv::UpdateErrorKind::WrongLastRevision => conflict(),
                    _ => nats(&format!("updating {key}"), e),
                })
        })
        .await
    }

    /// Delete `key` and its history. A missing key is fine.
    pub async fn build_del(&self, key: &str) -> Result<()> {
        check_kv_key(key)?;
        let store = self.build_store().await?;
        self.guarded(&self.kv_subject(KV_BUILD, key), async {
            store
                .purge(key)
                .await
                .map_err(|e| nats(&format!("deleting {key}"), e))
        })
        .await
    }

    /// The live keys of `HGL_BUILD` that start with `prefix`, sorted.
    pub async fn build_keys(&self, prefix: &str) -> Result<Vec<String>> {
        let store = self.build_store().await?;
        keys(self, store, |key| key.starts_with(prefix)).await
    }

    /// Write `HGL_HOSTS/builder.<label>`; it expires like a host record.
    pub async fn builder_put(&self, rec: &BuilderRecord) -> Result<()> {
        let store = self.store(&self.hosts, KV_HOSTS).await?;
        super::put_json(store, &builder_key(&rec.label), rec).await
    }

    /// Remove a builder record (a builder stopping or retiring).
    pub async fn builder_del(&self, label: &str) -> Result<()> {
        let key = builder_key(label);
        check_kv_key(&key)?;
        let store = self.store(&self.hosts, KV_HOSTS).await?;
        store
            .purge(&key)
            .await
            .map_err(|e| nats(&format!("deleting {key}"), e))
    }

    /// Every live builder record, ordered by label.
    pub async fn builders(&self) -> Result<Vec<BuilderRecord>> {
        let store = self.store(&self.hosts, KV_HOSTS).await?;
        let mut records: Vec<BuilderRecord> = list_json_where(self, store, is_builder_key).await?;
        let now = chrono::Utc::now().timestamp();
        for entry in Box::pin(self.power_entries()).await? {
            if entry.presence.released {
                continue;
            }
            if let super::power::ServiceRecord::Builder(b) = entry.advertised(now) {
                records.push(b);
            }
        }
        let mode = Box::pin(self.state_get("mode")).await?;
        for record in &mut records {
            let (own, revision) =
                Box::pin(self.state_last(&format!("builder.{}", record.label))).await?;
            record.state = match own.as_ref().map(|e| e.value.trim()) {
                Some("retire") => "retired".to_string(),
                Some("drain") => "draining".to_string(),
                _ if mode.as_ref().is_some_and(|m| m.value.trim() == "drain") => {
                    "draining".to_string()
                }
                None if revision == 0 => record.state.clone(),
                _ if record.image_digest.is_some() => "comparison".to_string(),
                _ => "active".to_string(),
            };
        }
        records.sort_by(|a, b| a.label.cmp(&b.label));
        Ok(records)
    }

    /// Pending (undelivered) notes waiting in `inbox`'s durable consumer, if provisioned.
    pub async fn builder_pending(&self, inbox: &Seat) -> Result<Option<u64>> {
        let (_, info) = self.inbox_consumer(inbox).await?;
        Ok(info.map(|i| i.num_pending))
    }

    /// The last note sent to `address` (an address no inbox serves, such as a build's
    /// reply address), waiting up to `wait` for one. A note that does not parse is an error.
    pub async fn reply_wait(&self, address: &Seat, wait: Duration) -> Result<Option<Note>> {
        Ok(self
            .reply_wait_after(address, 0, wait)
            .await?
            .map(|(_, n)| n))
    }

    /// [`Bus::reply_wait`] for a note after stream sequence `after` (one already read and
    /// passed over), with its sequence; polling at the same pace either way.
    pub async fn reply_wait_after(
        &self,
        address: &Seat,
        after: u64,
        wait: Duration,
    ) -> Result<Option<(u64, Note)>> {
        Ok(self
            .poll_reply(address, after, wait, false)
            .await?
            .map(|(reply, _)| (reply.seq, reply.note)))
    }

    /// Read receipts in publication order, retaining the message ID that names
    /// their build delivery. A late displaced receipt cannot hide an earlier result.
    pub async fn next_build_reply(
        &self,
        address: &Seat,
        after: u64,
        wait: Duration,
    ) -> Result<Option<(super::StreamNote, Option<String>)>> {
        self.poll_reply(address, after, wait, true).await
    }

    async fn poll_reply(
        &self,
        address: &Seat,
        mut after: u64,
        wait: Duration,
        oldest_first: bool,
    ) -> Result<Option<(super::StreamNote, Option<String>)>> {
        let stream = self
            .js
            .get_stream(STREAM_NOTES)
            .await
            .map_err(|e| missing(&format!("stream {STREAM_NOTES}"), e))?;
        let subject = address.subject();
        let deadline = Instant::now().checked_add(wait);
        loop {
            let message = if oldest_first {
                stream
                    .get_first_raw_message_by_subject(&subject, after.saturating_add(1))
                    .await
            } else {
                stream.get_last_raw_message_by_subject(&subject).await
            };
            match message {
                Ok(m) if m.sequence > after => {
                    let note = match self.intake.parse(
                        m.subject.as_str(),
                        &m.payload,
                        Some(&m.headers),
                        m.time.unix_timestamp(),
                    ) {
                        Ok(note) => note,
                        Err(_) if oldest_first => {
                            after = m.sequence;
                            if deadline.is_some_and(|d| Instant::now() >= d) {
                                return Ok(None);
                            }
                            continue;
                        }
                        Err(r) => {
                            return Err(BusError::Nats(format!("the reply to {address}: {r}")));
                        }
                    };
                    let id = m.headers.get(async_nats::header::NATS_MESSAGE_ID)
                        .map(|h| h.as_str().to_owned());
                    return Ok(Some((super::StreamNote { seq: m.sequence, note }, id)));
                }
                // Already read: wait for a newer one.
                Ok(_) => {}
                Err(e)
                    if e.kind()
                        == async_nats::jetstream::stream::LastRawMessageErrorKind::NoMessageFound => {}
                Err(e) => return Err(nats(&format!("reading {subject}"), e)),
            }
            let left = match deadline {
                Some(d) => d.saturating_duration_since(Instant::now()),
                None => POLL,
            };
            if left.is_zero() {
                return Ok(None);
            }
            tokio::time::sleep(left.min(POLL)).await;
        }
    }
}

/// Read through the sequence API available under deployed single-account NKey grants.
async fn history_by_sequence(store: &kv::Store, key: &str, latest: u64) -> Result<Vec<BuildEntry>> {
    let subject = format!("{}{key}", store.prefix);
    let mut out = Vec::new();
    let mut next = 1;
    while next <= latest {
        let m = match store
            .stream
            .get_first_raw_message_by_subject(&subject, next)
            .await
        {
            Ok(m) if m.sequence <= latest => m,
            Ok(_) => break,
            Err(e) if e.kind() == RawMessageErrorKind::NoMessageFound => break,
            Err(e) => return Err(nats(&format!("reading the history of {key}"), e)),
        };
        if kv_read::is_put(Some(&m.headers)) {
            out.push(BuildEntry {
                value: m.payload.to_vec(),
                revision: m.sequence,
                created: m.time.unix_timestamp(),
            });
        }
        if m.sequence == latest {
            break;
        }
        next = m.sequence + 1;
    }
    Ok(out)
}

fn entry(e: kv::Entry) -> BuildEntry {
    BuildEntry {
        value: e.value.to_vec(),
        revision: e.revision,
        created: e.created.unix_timestamp(),
    }
}
