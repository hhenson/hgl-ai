//! `HGL_BUILD` (recipes and run summaries), builder records in `HGL_HOSTS`, and the
//! replies of build jobs (docs/build.md, docs/protocol.md §3).

use futures::stream::{self as futures_stream, StreamExt, TryStreamExt};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use async_nats::jetstream::consumer::DeliverPolicy;
use async_nats::jetstream::stream::RawMessageErrorKind;
use async_nats::jetstream::{kv, stream};
use hgl_ai_proto::build::{
    BUILDER_PREFIX, BuildCompletion, BuildJob, BuildMove, BuildRecovery, BuildStatus,
    BuilderRecord, CompletionDedupKey, KV_BUILD, ReceiptCheck, ReceiptGeneration, ReceiptTrust,
    ResolvedReceipt, RunRecord, Summary, builder_inbox, builder_key, check_build_id,
    completion_delivery_key, completion_digest, is_build_address, is_builder_inbox, move_key,
    reply_seat, run_key, validate_protected_builder_receipt,
};
use hgl_ai_proto::{KV_HOSTS, Kind, Note, STREAM_NOTES, Seat};

use super::power::PowerObservation;
use super::{
    Bus, BusError, Result, check_kv_key, is_unreachable_request, keys, kv_read, list_json_where,
    live_entry, live_entry_at, missing, nats,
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

// A run updated between LastPerSubject batches can appear again. Each
// candidate gets one summary read and one contribution to the sample.
fn distinct_run_keys(mut keys: Vec<String>) -> Vec<String> {
    keys.sort_unstable();
    keys.dedup();
    keys
}

/// One revision of an `HGL_BUILD` key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildEntry {
    pub value: Vec<u8>,
    pub revision: u64,
    /// Unix seconds of the write.
    pub created: i64,
}

/// A replacement preserves the dispatch stamp but has its own JetStream publication time.
pub struct BuildDelivery {
    pub seq: u64,
    pub sender: Seat,
    pub job: BuildJob,
    pub dispatched_at: String,
    pub published_at: i64,
    pub msg_id: Option<String>,
}

/// The summary and its last hub write, from a single KV read.
pub struct ActiveRun {
    pub summary: Summary,
    pub revision: u64,
    pub updated_at: i64,
}

/// Queue and running work for both the CLI and console. A recorded build
/// supersedes every delivery of the same ID, including during a handoff.
#[derive(Default)]
pub struct BuildActivity {
    pub runs: Vec<ActiveRun>,
    pub pending: BTreeMap<String, Vec<(BuildJob, String)>>,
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
        #[cfg(feature = "integration-tests")]
        self.before_write(&format!("before-read:{key}")).await;
        let value = live_entry_at(store, &self.url, key).await?.map(entry);
        #[cfg(feature = "integration-tests")]
        self.before_write(&format!("after-read:{key}")).await;
        Ok(value)
    }

    /// Observe the current run and subsequent changes without a read/subscribe gap.
    pub async fn wait_run(&self, id: &str, matches: impl Fn(&Summary) -> bool) -> Result<Summary> {
        use crate::reader;
        use async_nats::jetstream::consumer::{AckPolicy, pull};

        let key = run_key(id);
        check_kv_key(&key)?;
        let store = self.build_store().await?;
        // Role accounts import the consumer's pull service. A KV push
        // consumer's delivery inbox would be on the hub account.
        let config = pull::Config {
            filter_subject: format!("{}{key}", store.prefix),
            deliver_policy: DeliverPolicy::LastPerSubject,
            ack_policy: AckPolicy::None,
            inactive_threshold: reader::READER_IDLE,
            memory_storage: true,
            ..Default::default()
        };
        let consumer = reader::open(&store.stream, config)
            .await
            .map_err(|e| nats("opening build run reader", e))?;
        let mut watch = consumer
            .stream()
            .max_messages_per_batch(8)
            .heartbeat(Duration::from_secs(1))
            .expires(Duration::from_secs(4))
            .messages()
            .await
            .map_err(|e| nats("watching build run", e))?;
        while let Some(change) = watch.next().await {
            let entry = change.map_err(|e| nats("watching build run", e))?;
            if !kv_read::is_put(entry.headers.as_ref()) {
                break;
            }
            let run: Summary = serde_json::from_slice(&entry.payload)
                .map_err(|_| BusError::Undecodable { key: key.clone() })?;
            if run.id == id && matches(&run) {
                return Ok(run);
            }
        }
        Err(nats("watching build run", "watch ended"))
    }

    /// The value of `key` at `revision`, if that revision is still kept and is a write.
    pub async fn build_get_revision(&self, key: &str, revision: u64) -> Result<Option<BuildEntry>> {
        check_kv_key(key)?;
        #[cfg(feature = "integration-tests")]
        self.before_write(&format!("before-revision:{key}")).await;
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
            Err(e) if is_unreachable_request(&e) => Err(BusError::Unreachable {
                url: self.url.clone(),
                reason: format!("reading {key} at revision {revision}: {e}"),
            }),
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
        #[cfg(feature = "integration-tests")]
        self.before_write(key).await;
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

    /// Trim only the revision that was inspected. A newly claimed run wins the race.
    pub async fn build_del_revision(&self, key: &str, revision: u64) -> Result<()> {
        check_kv_key(key)?;
        let store = self.build_store().await?;
        self.guarded(&self.kv_subject(KV_BUILD, key), async {
            store
                .purge_expect_revision(key, Some(revision))
                .await
                .map_err(|e| match e.kind() {
                    kv::UpdateErrorKind::WrongLastRevision => BusError::Conflict {
                        key: key.into(),
                        expected: revision,
                    },
                    _ => nats(&format!("deleting {key}"), e),
                })
        })
        .await?;
        #[cfg(feature = "integration-tests")]
        self.before_write(&format!("deleted:{key}")).await;
        Ok(())
    }

    /// The live keys of `HGL_BUILD` that start with `prefix`, sorted.
    pub async fn build_keys(&self, prefix: &str) -> Result<Vec<String>> {
        let store = self.build_store().await?;
        if let Some(parent) = prefix.strip_suffix('.')
            && check_kv_key(parent).is_ok()
        {
            return kv_read::filtered_keys(self, store, &format!("{parent}.>"), |_| true).await;
        }
        keys(self, store, |key| key.starts_with(prefix)).await
    }

    /// Candidates only. Delayed publication and, on legacy grants, long runs
    /// can fall outside this scan. Filter by ended_at and report incomplete
    /// coverage until there is an index by completion time.
    pub async fn build_run_keys_in(
        &self,
        include: impl Fn(chrono::DateTime<chrono::Utc>) -> bool,
    ) -> Result<Vec<String>> {
        let store = self.build_store().await?;
        if self.uses_local_nkey_api() {
            // Older single-account grants only allow subject names before
            // the direct read. Include one day of carry-in by submission ID.
            return kv_read::keys_by_subject(store, "run.*", |key| {
                let Some(id) = key
                    .strip_prefix("run.")
                    .filter(|id| check_build_id(id).is_ok())
                else {
                    return false;
                };
                let Ok(submitted) =
                    chrono::NaiveDateTime::parse_from_str(&id[..15], "%Y%m%d-%H%M%S")
                else {
                    return false;
                };
                [0, 12, 24]
                    .into_iter()
                    .any(|h| include(submitted.and_utc() + chrono::Duration::hours(h)))
            })
            .await
            .map(distinct_run_keys);
        }
        let mut keys = Vec::new();
        kv_read::read(
            self,
            store,
            "run.*",
            DeliverPolicy::LastPerSubject,
            true,
            |m| {
                if !kv_read::is_put(m.headers.as_ref()) {
                    return Ok(());
                }
                let info = m
                    .info()
                    .map_err(|e| nats("reading build run metadata", e))?;
                let Some(at) = chrono::DateTime::from_timestamp(info.published.unix_timestamp(), 0)
                else {
                    return Ok(());
                };
                // Allow the final record to arrive just after the day boundary.
                if (include(at) || include(at - chrono::Duration::minutes(5)))
                    && let Some(key) = m.subject.strip_prefix(&store.prefix)
                    && key
                        .strip_prefix("run.")
                        .is_some_and(|id| check_build_id(id).is_ok())
                {
                    keys.push(key.to_string());
                }
                Ok(())
            },
        )
        .await?;
        Ok(distinct_run_keys(keys))
    }

    /// Watch the current record and subsequent heartbeats of a non-sleeping test
    /// builder. The live CLI fixtures use one account for the KV push consumer.
    #[cfg(feature = "integration-tests")]
    pub async fn wait_builder(
        &self,
        label: &str,
        matches: impl Fn(&BuilderRecord) -> bool,
    ) -> Result<()> {
        let key = builder_key(label);
        check_kv_key(&key)?;
        let store = self.store(&self.hosts, KV_HOSTS).await?;
        let mut updates = store
            .watch_with_history(&key)
            .await
            .map_err(|e| nats("watching builder", e))?;
        while let Some(update) = updates
            .try_next()
            .await
            .map_err(|e| nats("reading builder", e))?
        {
            if update.operation == kv::Operation::Put {
                let record: BuilderRecord = serde_json::from_slice(&update.value)
                    .map_err(|_| BusError::Undecodable { key: key.clone() })?;
                if record.label == label && matches(&record) {
                    return Ok(());
                }
            }
        }
        Err(nats("watching builder", "watch ended"))
    }

    /// Write `HGL_HOSTS/builder.<label>`; it expires like a host record.
    pub async fn builder_put(&self, rec: &BuilderRecord) -> Result<()> {
        self.put_heartbeat(&builder_key(&rec.label), rec).await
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
        Ok(self
            .read_builders(None)
            .await?
            .into_iter()
            .map(|(b, _)| b)
            .collect())
    }

    /// A direct heartbeat and one or more reservations can share a label.
    /// Keep each observation attached to its advertisement through sorting.
    pub async fn observed_builders(
        &self,
        now: i64,
    ) -> Result<Vec<(BuilderRecord, PowerObservation)>> {
        self.read_builders(Some(now)).await
    }

    async fn read_builders(
        &self,
        now: Option<i64>,
    ) -> Result<Vec<(BuilderRecord, PowerObservation)>> {
        let store = self.store(&self.hosts, KV_HOSTS).await?;
        let mut records = list_json_where(self, store, is_builder_key, |b, revision| {
            (b, PowerObservation::Hosts { revision })
        })
        .await?;
        let now = now.unwrap_or_else(|| chrono::Utc::now().timestamp());
        for entry in Box::pin(self.power_entries()).await? {
            if entry.presence.released {
                continue;
            }
            if let super::power::ServiceRecord::Builder(b) = entry.advertised(now) {
                records.push((*b, entry.observation(now)));
            }
        }
        let mode = Box::pin(self.state_get("mode")).await?;
        for (record, _) in &mut records {
            let (own, revision) =
                Box::pin(self.state_last(&format!("builder.{}", record.label))).await?;
            record.state = match own.as_ref().map(|e| e.value.trim()) {
                Some("retire") => "retired".to_string(),
                Some("drain") => "draining".to_string(),
                _ if mode.as_ref().is_some_and(|m| m.value.trim() == "drain") => {
                    "draining".to_string()
                }
                _ if record.restart_window.is_some() => "draining".to_string(),
                None if revision == 0 => record.state.clone(),
                _ if record.image_digest.is_some() => "comparison".to_string(),
                _ => "active".to_string(),
            };
        }
        records.sort_by(|(a, _), (b, _)| a.label.cmp(&b.label));
        Ok(records)
    }

    /// Undelivered build requests on this inbox's own subject. A durable's pending
    /// count also includes broadcasts and administrative notes.
    pub async fn builder_pending_jobs(&self, inbox: &Seat) -> Result<Vec<(BuildJob, String)>> {
        Ok(self
            .builder_inbox_jobs(inbox, false)
            .await?
            .into_iter()
            .map(|d| (d.job, d.dispatched_at))
            .collect())
    }

    /// Builder inboxes with retained notes, even after their heartbeats expire.
    pub async fn retained_builder_inboxes(&self) -> Result<BTreeMap<String, Seat>> {
        let stream = self
            .js
            .get_stream_no_info(STREAM_NOTES)
            .await
            .map_err(|e| nats("opening the notes stream", e))?;
        let prefix = format!("{}.", hgl_ai_proto::SUBJECT_PREFIX);
        let info = self.api_subject(&format!("STREAM.INFO.{STREAM_NOTES}"));
        self.guarded(&info, async {
            let mut subjects = stream
                .info_with_subjects(format!("{prefix}*"))
                .await
                .map_err(|e| nats("listing builder inboxes", e))?;
            let mut inboxes = BTreeMap::new();
            while let Some((subject, _)) = subjects
                .try_next()
                .await
                .map_err(|e| nats("listing builder inboxes", e))?
            {
                if let Some(name) = subject.strip_prefix(&prefix)
                    && let Ok(inbox) = Seat::new(name)
                    && let Some(label) = hgl_ai_proto::build::builder_label(&inbox)
                {
                    inboxes.insert(label.to_owned(), inbox);
                }
            }
            Ok(inboxes)
        })
        .await
    }

    /// Pending and delivered requests, excluding expired notes. The ACK
    /// floor is conservative, so callers must reconcile with run records.
    pub async fn builder_deliveries(&self, inbox: &Seat) -> Result<Vec<BuildDelivery>> {
        self.builder_inbox_jobs(inbox, true).await
    }

    /// Include pulled jobs waiting for their first record. A trimmed run keeps
    /// a revision, and a move can outlive its run in the handoff journal.
    /// Reconcile against the run scan afterwards so a concurrent claim wins.
    pub async fn unrecorded_builds<'a>(
        &self,
        builders: impl IntoIterator<Item = &'a BuilderRecord>,
    ) -> Result<BTreeMap<String, (String, BuildJob, String)>> {
        let mut pending = BTreeMap::new();
        for b in builders {
            for BuildDelivery {
                seq,
                job,
                dispatched_at: stamp,
                ..
            } in self.builder_deliveries(&b.inbox).await?
            {
                if self.build_revision(&run_key(&job.id)).await? == 0
                    && self
                        .build_movement(&job.id)
                        .await?
                        .is_none_or(|m| m.owns_delivery(&job, &b.label, seq))
                {
                    pending.insert(job.id.clone(), (b.label.clone(), job, stamp));
                }
            }
        }
        Ok(pending)
    }

    /// All lanes count, including sleeping, comparison and retired builders.
    pub async fn build_activity<'a>(
        &self,
        builders: impl IntoIterator<Item = &'a BuilderRecord>,
    ) -> Result<BuildActivity> {
        const FETCH_CONCURRENCY: usize = 16;
        let mut pending = self.unrecorded_builds(builders).await?;
        // Read the runs last, so a claim or move during the inbox scan
        // takes precedence. The visible list limit does not limit this scan.
        let mut activity = BuildActivity::default();
        let keys = self.build_keys("run.").await?;
        let mut reads = futures_stream::iter(keys.into_iter().map(|key| async move {
            let entry = self.build_get(&key).await?;
            Ok::<_, BusError>((key, entry))
        }))
        .buffer_unordered(FETCH_CONCURRENCY);
        while let Some((key, entry)) = reads.try_next().await? {
            if let Some(entry) = entry
                && let Ok(s) = serde_json::from_slice::<Summary>(&entry.value)
                && run_key(&s.id) == key
            {
                pending.remove(&s.id);
                if !s.status.is_final() {
                    activity.runs.push(ActiveRun {
                        summary: s,
                        revision: entry.revision,
                        updated_at: entry.created,
                    });
                }
            }
        }
        for (label, job, stamp) in pending.into_values() {
            activity
                .pending
                .entry(label)
                .or_default()
                .push((job, stamp));
        }
        Ok(activity)
    }

    /// Worktree inputs still eligible for delivery or redelivery. The ack floor
    /// is conservative when deliveries finish out of order. Reading the stream
    /// also excludes requests that have expired since the durable last pulled.
    pub async fn builder_snapshot_ids(
        &self,
        inbox: &Seat,
    ) -> Result<std::collections::BTreeSet<String>> {
        Ok(self
            .builder_inbox_jobs(inbox, true)
            .await?
            .into_iter()
            .filter_map(|d| d.job.worktree.then_some(d.job.id))
            .collect())
    }

    /// Read build deliveries with sequence, submission time and verified sender. Including
    /// delivered jobs starts at the acknowledgement floor, so check the run
    /// and delivery owner before acting on a job.
    async fn builder_inbox_jobs(
        &self,
        inbox: &Seat,
        include_delivered: bool,
    ) -> Result<Vec<BuildDelivery>> {
        let (stream, info) = self.inbox_consumer(inbox).await?;
        let mut seq = match info {
            Some(i) if include_delivered && i.num_ack_pending > 0 => {
                i.ack_floor.stream_sequence + 1
            }
            Some(i) if i.num_pending == 0 => return Ok(Vec::new()),
            Some(i) => i.delivered.stream_sequence + 1,
            None => 1,
        };
        let subject = inbox.subject();
        let last = self
            .guarded(
                &self.api_subject(&format!("STREAM.MSG.GET.{STREAM_NOTES}")),
                async {
                    match stream.get_last_raw_message_by_subject(&subject).await {
                        Ok(msg) => Ok(msg.sequence),
                        Err(e) if e.kind() == RawMessageErrorKind::NoMessageFound => Ok(0),
                        Err(e) => Err(nats("reading builder inbox tail", e)),
                    }
                },
            )
            .await?;
        let mut jobs = Vec::new();
        while seq <= last {
            let Some(msg) = self
                .stream_raw(STREAM_NOTES, &stream, seq, Some(&subject))
                .await?
            else {
                break;
            };
            if msg.sequence > last {
                break;
            }
            seq = msg.sequence + 1;
            if let Ok(note) = self.intake.parse(
                &subject,
                &msg.payload,
                Some(&msg.headers),
                msg.time.unix_timestamp(),
            ) && note.kind == Kind::Build
                && let Ok(job) = serde_json::from_str::<BuildJob>(&note.body)
                && job.check(&note).is_ok()
            {
                jobs.push(BuildDelivery {
                    seq: msg.sequence,
                    sender: note.sender,
                    job,
                    dispatched_at: note.created_at,
                    published_at: msg.time.unix_timestamp(),
                    msg_id: msg
                        .headers
                        .get(async_nats::header::NATS_MESSAGE_ID)
                        .map(|v| v.as_str().to_owned()),
                });
            }
        }
        Ok(jobs)
    }

    /// The last note sent on the ordinary subject `hgl.notes.<address>` (used by log
    /// request/reply and other non-build-receipt replies), waiting up to `wait` for one.
    /// A note that does not parse is an error. Never reads protected builder or
    /// build-recovery subjects.
    pub async fn reply_wait(&self, address: &Seat, wait: Duration) -> Result<Option<Note>> {
        Ok(self
            .reply_wait_after(address, 0, wait)
            .await?
            .map(|(_, n)| n))
    }

    /// [`Bus::reply_wait`] for a note on `hgl.notes.<address>` after stream sequence
    /// `after` (one already read and passed over), with its sequence.
    pub async fn reply_wait_after(
        &self,
        address: &Seat,
        after: u64,
        wait: Duration,
    ) -> Result<Option<(u64, Note)>> {
        Ok(self
            .poll_ordinary_reply(address, after, wait)
            .await?
            .map(|(reply, _)| (reply.seq, reply.note)))
    }

    /// Read build receipts and recovery notices in strict stream sequence order across
    /// ordinary (`hgl.notes.<address>`), builder (`hgl.notes.builder.<address>`), and
    /// build-recovery (`hgl.notes.build-recovery.<address>`), preserving each message's
    /// actual broker `subject`, `seq`, and `Nats-Msg-Id`. Invalid or forged inputs are
    /// skipped so a valid later reply is still received.
    pub async fn next_build_reply(
        &self,
        address: &Seat,
        mut after: u64,
        wait: Duration,
    ) -> Result<Option<(super::StreamNote, Option<String>)>> {
        let stream = self
            .js
            .get_stream(STREAM_NOTES)
            .await
            .map_err(|e| missing(&format!("stream {STREAM_NOTES}"), e))?;
        let subjects = [
            address.subject(),
            address.builder_subject(),
            address.build_recovery_subject(),
        ];
        let initial_last = stream.cached_info().state.last_sequence;
        let deadline = Instant::now().checked_add(wait);
        loop {
            let next_seq = after.saturating_add(1);
            let mut earliest: Option<async_nats::jetstream::message::StreamMessage> = None;
            for subject in &subjects {
                if let Some(m) = self
                    .stream_raw(STREAM_NOTES, &stream, next_seq, Some(subject))
                    .await?
                    && m.sequence > after
                    && earliest.as_ref().is_none_or(|e| m.sequence < e.sequence)
                {
                    earliest = Some(m);
                }
            }
            if let Some(m) = earliest {
                let subject = m.subject.to_string();
                match self.intake.parse_with_provenance(
                    false,
                    &subject,
                    &m.payload,
                    Some(&m.headers),
                    m.time.unix_timestamp(),
                ) {
                    Ok((note, signed_sender)) => {
                        let id = m
                            .headers
                            .get(async_nats::header::NATS_MESSAGE_ID)
                            .map(|h| h.as_str().to_owned());
                        return Ok(Some((
                            super::StreamNote {
                                published_at: Some(m.time.unix_timestamp()),
                                seq: m.sequence,
                                subject,
                                msg_id: id.clone(),
                                note,
                                signed_sender,
                            },
                            id,
                        )));
                    }
                    Err(why) => {
                        tracing::debug!(
                            seq = m.sequence,
                            %subject,
                            "skipping invalid build reply: {why}"
                        );
                        after = m.sequence;
                        if deadline
                            .is_some_and(|d| Instant::now() >= d && m.sequence >= initial_last)
                        {
                            return Ok(None);
                        }
                        continue;
                    }
                }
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

    async fn poll_ordinary_reply(
        &self,
        address: &Seat,
        after: u64,
        wait: Duration,
    ) -> Result<Option<(super::StreamNote, Option<String>)>> {
        let stream = self
            .js
            .get_stream(STREAM_NOTES)
            .await
            .map_err(|e| missing(&format!("stream {STREAM_NOTES}"), e))?;
        let subject = address.subject();
        let deadline = Instant::now().checked_add(wait);
        loop {
            match stream.get_last_raw_message_by_subject(&subject).await {
                Ok(m) if m.sequence > after => {
                    let stored_subject = m.subject.to_string();
                    let (note, signed_sender) = self
                        .intake
                        .parse_with_provenance(
                            false,
                            &stored_subject,
                            &m.payload,
                            Some(&m.headers),
                            m.time.unix_timestamp(),
                        )
                        .map_err(|r| BusError::Nats(format!("the reply to {address}: {r}")))?;
                    let id = m
                        .headers
                        .get(async_nats::header::NATS_MESSAGE_ID)
                        .map(|h| h.as_str().to_owned());
                    return Ok(Some((
                        super::StreamNote {
                            published_at: Some(m.time.unix_timestamp()),
                            seq: m.sequence,
                            subject: stored_subject,
                            msg_id: id.clone(),
                            note,
                            signed_sender,
                        },
                        id,
                    )));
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

    /// Read the committed handoff fence (`BuildMove`) for build `id`, checking both
    /// `HGL_BUILD/run.<id>` and the `HGL_STATE/moved.build.<id>` journal that outlives
    /// normal run trimming.
    pub async fn build_movement(&self, id: &str) -> Result<Option<BuildMove>> {
        Box::pin(self.build_movement_inner(id)).await
    }

    async fn build_movement_inner(&self, id: &str) -> Result<Option<BuildMove>> {
        check_build_id(id).map_err(|_| BusError::Nats("invalid build id".into()))?;
        #[derive(serde::Deserialize)]
        struct Pending {
            handoff: Option<BuildMove>,
        }
        let malformed = |reason| BusError::InvalidBuildMovement {
            id: id.to_owned(),
            reason,
        };
        let pending = self
            .build_get(&run_key(id))
            .await?
            .map(|e| serde_json::from_slice::<Pending>(&e.value))
            .transpose()
            .map_err(|_| malformed("invalid run record"))?
            .and_then(|p| p.handoff);
        let (saved, _) = self.state_last_bytes(&move_key(id)).await?;
        let saved = saved
            .as_deref()
            .map(serde_json::from_slice::<BuildMove>)
            .transpose()
            .map_err(|_| malformed("invalid handoff journal"))?;
        let latest = saved.into_iter().chain(pending).max_by_key(|m| m.through);
        if latest.as_ref().is_some_and(|m| m.job.id != id) {
            return Err(malformed("handoff build id mismatch"));
        }
        Ok(latest)
    }

    /// Validate and resolve a build receipt or coordinator build-recovery notice across
    /// protected (`hgl.notes.builder.*`, `hgl.notes.build-recovery.*`) and legacy
    /// (`hgl.notes.*`) subjects. Hub/transport failures return `Err(BusError)`; structural
    /// or provenance rejections return `Ok(ReceiptCheck::Invalid(_))`.
    pub async fn resolve_build_receipt(
        &self,
        reply: &super::StreamNote,
        msg_id: Option<&str>,
        expected_id: Option<&str>,
    ) -> Result<ReceiptCheck> {
        Box::pin(self.resolve_build_receipt_inner(reply, msg_id, expected_id)).await
    }

    async fn resolve_build_receipt_inner(
        &self,
        reply: &super::StreamNote,
        msg_id: Option<&str>,
        expected_id: Option<&str>,
    ) -> Result<ReceiptCheck> {
        let note = &reply.note;
        let effective_msg_id = msg_id.or(reply.msg_id.as_deref());
        if reply.subject == note.recipient.builder_subject() {
            let summary = match validate_protected_builder_receipt(note) {
                Ok(s) => s,
                Err(why) => return Ok(ReceiptCheck::Invalid(why)),
            };
            let movement = self.build_movement(&summary.id).await?;
            return Ok(validate_protected_builder_receipt_delivery(
                reply,
                effective_msg_id,
                expected_id,
                movement.as_ref(),
            ));
        }
        if reply.subject == note.recipient.build_recovery_subject() {
            let Some(coord) = self.coord_seat() else {
                return Ok(ReceiptCheck::Invalid(
                    "build-recovery notes require a valid github.coord_seat".into(),
                ));
            };
            if note.sender != *coord || note.sender.is_reserved() || is_build_address(&note.sender)
            {
                return Ok(ReceiptCheck::Invalid(format!(
                    "build-recovery sender {} is not coordinator {}",
                    note.sender, coord
                )));
            }
            let recovery: BuildRecovery = match serde_json::from_str(note.body.trim()) {
                Ok(r) => r,
                Err(_) => {
                    return Ok(ReceiptCheck::Invalid(
                        "invalid build-recovery payload".into(),
                    ));
                }
            };
            if let Err(why) = recovery.check(note) {
                return Ok(ReceiptCheck::Invalid(why));
            }
            match &recovery {
                BuildRecovery::Expired { job, .. } => {
                    let movement = self.build_movement(&job.id).await?;
                    return Ok(validate_build_recovery_expired(
                        reply,
                        effective_msg_id,
                        coord,
                        expected_id,
                        movement.as_ref(),
                    ));
                }
                BuildRecovery::CompletionRef {
                    delivery,
                    run_rev,
                    completion_rev,
                    job,
                    ..
                } => {
                    let movement = self.build_movement(&job.id).await?;
                    let run_key = run_key(&job.id);
                    let run_at_rev = self.build_get_revision(&run_key, *run_rev).await?;
                    let latest_run = self.build_get(&run_key).await?;
                    let comp_key = completion_delivery_key(*delivery);
                    let comp_at_rev = self.build_get_revision(&comp_key, *completion_rev).await?;
                    return Ok(validate_build_recovery_completion_ref(
                        reply,
                        effective_msg_id,
                        coord,
                        expected_id,
                        movement.as_ref(),
                        run_at_rev.as_ref().map(|e| e.value.as_slice()),
                        latest_run
                            .as_ref()
                            .map(|e| (e.revision, e.value.as_slice())),
                        comp_at_rev.as_ref().map(|e| e.value.as_slice()),
                    ));
                }
            }
        }
        if reply.subject == note.recipient.subject() {
            let summary = match parse_legacy_receipt_body(note, expected_id) {
                Ok(s) => s,
                Err(why) => return Ok(ReceiptCheck::Invalid(why)),
            };
            let movement = if check_build_id(&summary.id).is_ok() {
                self.build_movement(&summary.id).await?
            } else {
                None
            };
            return Ok(validate_legacy_ordinary_receipt(
                reply,
                effective_msg_id,
                expected_id,
                movement.as_ref(),
            ));
        }
        Ok(ReceiptCheck::Invalid(format!(
            "unexpected build receipt subject {}",
            reply.subject
        )))
    }
}

/// Validate a protected builder execution receipt (`hgl.notes.builder.<recipient>`) against
/// its `Nats-Msg-Id` generation and optional `BuildMove` fence.
pub fn validate_protected_builder_receipt_delivery(
    reply: &super::StreamNote,
    msg_id: Option<&str>,
    expected_id: Option<&str>,
    movement: Option<&BuildMove>,
) -> ReceiptCheck {
    let note = &reply.note;
    if reply.subject != note.recipient.builder_subject() {
        return ReceiptCheck::Invalid("receipt is not on the builder subject".into());
    }
    let summary = match validate_protected_builder_receipt(note) {
        Ok(s) => s,
        Err(why) => return ReceiptCheck::Invalid(why),
    };
    if let Some(id) = expected_id {
        if summary.id != id {
            return ReceiptCheck::Invalid("receipt build id mismatch".into());
        }
        if reply_seat(id).ok().as_ref() != Some(&note.recipient) {
            return ReceiptCheck::Invalid(
                "receipt recipient is not the build reply address".into(),
            );
        }
    }
    let Some(ReceiptGeneration::Delivery(delivery)) =
        msg_id.and_then(|id| ReceiptGeneration::from_message_id(id, &note.recipient))
    else {
        return ReceiptCheck::Invalid(
            "builder receipt missing matching build-receipt message id".into(),
        );
    };
    if delivery == 0 || delivery >= reply.seq {
        return ReceiptCheck::Invalid("builder receipt delivery sequence is out of order".into());
    }
    if let Some(m) = movement {
        if !m.owns_generation(&summary.host, delivery) {
            return ReceiptCheck::Invalid("builder receipt generation is fenced by handoff".into());
        }
        let job = &m.job;
        if job.check(note).is_err()
            || summary.id != job.id
            || summary.repo != job.repo
            || summary.head.as_deref() != Some(job.head.as_str())
            || summary.base != job.base
            || summary.worktree != job.worktree
            || (note.recipient != job.reply_to && job.notify.as_ref() != Some(&note.recipient))
        {
            return ReceiptCheck::Invalid("builder receipt differs from frozen handoff job".into());
        }
    }
    let build_id = summary.id.clone();
    ReceiptCheck::Valid(ResolvedReceipt {
        summary,
        trust: ReceiptTrust::Builder,
        dedup_key: Some(CompletionDedupKey {
            build_id,
            delivery,
            expired: false,
        }),
    })
}

/// Validate a coordinator sleep-expiry `NotRun` notice (`hgl.notes.build-recovery.<recipient>`)
/// against its committed `BuildMove` fence (`to == None`, matching `from`, `through`, and `job`)
/// and `build-expired-<through>-<recipient>` message ID. Works for both `r-<id>` and notify seat,
/// including after normal run trimming.
pub fn validate_build_recovery_expired(
    reply: &super::StreamNote,
    msg_id: Option<&str>,
    coord: &Seat,
    expected_id: Option<&str>,
    movement: Option<&BuildMove>,
) -> ReceiptCheck {
    let note = &reply.note;
    if reply.subject != note.recipient.build_recovery_subject() {
        return ReceiptCheck::Invalid("expiry is not on the build-recovery subject".into());
    }
    if note.sender != *coord || note.sender.is_reserved() || is_build_address(&note.sender) {
        return ReceiptCheck::Invalid("expiry sender is not the configured coordinator".into());
    }
    let recovery: BuildRecovery = match serde_json::from_str(note.body.trim()) {
        Ok(r) => r,
        Err(_) => return ReceiptCheck::Invalid("invalid build-recovery payload".into()),
    };
    if let Err(why) = recovery.check(note) {
        return ReceiptCheck::Invalid(why);
    }
    let BuildRecovery::Expired {
        through,
        from,
        job,
        summary,
        ..
    } = recovery
    else {
        return ReceiptCheck::Invalid("expected expired build-recovery payload".into());
    };
    if let Some(id) = expected_id {
        if job.id != id {
            return ReceiptCheck::Invalid("build-recovery expiry build id mismatch".into());
        }
        if note.recipient != job.reply_to {
            return ReceiptCheck::Invalid("build-recovery expiry recipient mismatch".into());
        }
    }
    let Some(ReceiptGeneration::Expired(seq)) =
        msg_id.and_then(|id| ReceiptGeneration::from_message_id(id, &note.recipient))
    else {
        return ReceiptCheck::Invalid(
            "build-recovery expiry missing matching build-expired message id".into(),
        );
    };
    if seq != through || through >= reply.seq {
        return ReceiptCheck::Invalid("build-recovery expiry sequence mismatch".into());
    }
    let Some(m) = movement else {
        return ReceiptCheck::Invalid(
            "build-recovery expiry lacks a committed handoff fence".into(),
        );
    };
    if m.to.is_some()
        || m.from.as_deref() != Some(from.as_str())
        || m.through != through
        || m.job != job
    {
        return ReceiptCheck::Invalid(
            "build-recovery expiry disagrees with committed handoff".into(),
        );
    }
    let build_id = job.id;
    ReceiptCheck::Valid(ResolvedReceipt {
        summary,
        trust: ReceiptTrust::RecoveryExpired,
        dedup_key: Some(CompletionDedupKey {
            build_id,
            delivery: through,
            expired: true,
        }),
    })
}

/// Validate and resolve a coordinator "already final" completion reference
/// (`hgl.notes.build-recovery.<recipient>`) against the winning `HGL_BUILD/run.<id>`
/// provenance and builder-written `HGL_BUILD/completion.<delivery>` evidence.
/// Rejects orphan `completion.<delivery>` writes, mutable `run.<id>` rows without matching
/// builder completion bytes, and historical `run.<id>` rows without provenance.
#[allow(clippy::too_many_arguments)]
pub fn validate_build_recovery_completion_ref(
    reply: &super::StreamNote,
    msg_id: Option<&str>,
    coord: &Seat,
    expected_id: Option<&str>,
    movement: Option<&BuildMove>,
    run_at_rev: Option<&[u8]>,
    latest_run: Option<(u64, &[u8])>,
    completion_at_rev: Option<&[u8]>,
) -> ReceiptCheck {
    let note = &reply.note;
    if reply.subject != note.recipient.build_recovery_subject() {
        return ReceiptCheck::Invalid("completion ref is not on the build-recovery subject".into());
    }
    if note.sender != *coord || note.sender.is_reserved() || is_build_address(&note.sender) {
        return ReceiptCheck::Invalid(
            "completion ref sender is not the configured coordinator".into(),
        );
    }
    let recovery: BuildRecovery = match serde_json::from_str(note.body.trim()) {
        Ok(r) => r,
        Err(_) => return ReceiptCheck::Invalid("invalid build-recovery payload".into()),
    };
    if let Err(why) = recovery.check(note) {
        return ReceiptCheck::Invalid(why);
    }
    let BuildRecovery::CompletionRef {
        delivery,
        run_rev,
        completion_rev,
        digest,
        host,
        job,
        ..
    } = recovery
    else {
        return ReceiptCheck::Invalid("expected completion-ref build-recovery payload".into());
    };
    if let Some(id) = expected_id {
        if job.id != id {
            return ReceiptCheck::Invalid("completion ref build id mismatch".into());
        }
        if note.recipient != job.reply_to {
            return ReceiptCheck::Invalid("completion ref recipient mismatch".into());
        }
    }
    let Some(ReceiptGeneration::Recovery(seq)) =
        msg_id.and_then(|id| ReceiptGeneration::from_message_id(id, &note.recipient))
    else {
        return ReceiptCheck::Invalid(
            "completion ref missing matching build-recovery message id".into(),
        );
    };
    if seq != delivery || delivery >= reply.seq {
        return ReceiptCheck::Invalid("completion ref delivery sequence mismatch".into());
    }
    if let Some(m) = movement
        && !m.owns_delivery(&job, &host, delivery)
    {
        return ReceiptCheck::Invalid("completion ref delivery is fenced by handoff".into());
    }
    let Some(run_bytes) = run_at_rev else {
        return ReceiptCheck::Invalid(
            "orphan completion evidence: referenced winning run revision is absent".into(),
        );
    };
    let run_rec: RunRecord = match serde_json::from_slice(run_bytes) {
        Ok(r) => r,
        Err(_) => return ReceiptCheck::Invalid("invalid winning run record".into()),
    };
    let Some(prov) = &run_rec.completion else {
        return ReceiptCheck::Invalid(
            "historical run row without completion provenance cannot establish completion".into(),
        );
    };
    if prov.delivery != delivery || prov.completion_rev != completion_rev || prov.digest != digest {
        return ReceiptCheck::Invalid(
            "winning run provenance does not match completion reference".into(),
        );
    }
    if run_rec.summary.id != job.id
        || run_rec.summary.repo != job.repo
        || run_rec.summary.head.as_deref() != Some(job.head.as_str())
        || run_rec.summary.base != job.base
        || run_rec.summary.worktree != job.worktree
        || run_rec.summary.host != host
        || !run_rec.summary.status.is_final()
    {
        return ReceiptCheck::Invalid(
            "winning run summary differs from completion reference".into(),
        );
    }
    if let Some((latest_rev, latest_bytes)) = latest_run {
        if latest_rev < run_rev {
            return ReceiptCheck::Invalid(
                "latest run revision precedes referenced run revision".into(),
            );
        }
        if latest_rev > run_rev {
            let Ok(latest) = serde_json::from_slice::<RunRecord>(latest_bytes) else {
                return ReceiptCheck::Invalid("invalid latest run record".into());
            };
            if latest.handoff.is_some() || latest.completion.as_ref() != Some(prov) {
                return ReceiptCheck::Invalid(
                    "referenced run revision was superseded by a later run update".into(),
                );
            }
        }
    }
    let Some(comp_bytes) = completion_at_rev else {
        return ReceiptCheck::Invalid(
            "mutable run row alone cannot establish completion: builder evidence is absent".into(),
        );
    };
    if completion_digest(comp_bytes) != digest {
        return ReceiptCheck::Invalid("builder completion evidence digest mismatch".into());
    }
    let comp: BuildCompletion = match serde_json::from_slice(comp_bytes) {
        Ok(c) => c,
        Err(_) => return ReceiptCheck::Invalid("invalid builder completion evidence".into()),
    };
    if let Err(why) = comp.check() {
        return ReceiptCheck::Invalid(why);
    }
    if comp.delivery != delivery
        || comp.job != job
        || comp.summary.host != host
        || comp.summary.status != run_rec.summary.status
    {
        return ReceiptCheck::Invalid(
            "builder completion evidence differs from referenced job or winning run".into(),
        );
    }
    let build_id = job.id;
    ReceiptCheck::Valid(ResolvedReceipt {
        summary: comp.summary,
        trust: ReceiptTrust::RecoveryCompletion,
        dedup_key: Some(CompletionDedupKey {
            build_id,
            delivery,
            expired: false,
        }),
    })
}

fn parse_legacy_receipt_body(
    note: &Note,
    expected_id: Option<&str>,
) -> std::result::Result<Summary, String> {
    if note.kind != Kind::Receipt || !note.sender.as_str().starts_with("builder-") {
        return Err(format!(
            "a {} from {} is not a builder's receipt",
            note.kind, note.sender
        ));
    }
    let summary: Summary = serde_json::from_str(note.body.trim())
        .map_err(|_| "invalid build receipt summary".to_string())?;
    if let Some(id) = expected_id
        && summary.id != id
    {
        return Err("receipt build id mismatch".into());
    }
    Ok(summary)
}

/// Legacy compatibility check for ordinary `hgl.notes.<recipient>` receipts after handoff.
pub fn current_legacy_receipt(
    movement: &BuildMove,
    reply: &super::StreamNote,
    msg_id: Option<&str>,
    summary: &Summary,
) -> bool {
    let note = &reply.note;
    let job = &movement.job;
    if note.recipient != job.reply_to
        || job.check(note).is_err()
        || summary.id != job.id
        || summary.repo != job.repo
        || summary.head != note.head
        || summary.base != note.base
        || builder_inbox(&summary.host).ok().as_ref() != Some(&note.sender)
        || !is_builder_inbox(&note.sender)
    {
        return false;
    }
    let generation = msg_id.and_then(|id| ReceiptGeneration::from_message_id(id, &note.recipient));
    match (&movement.to, generation) {
        (Some(_), Some(ReceiptGeneration::Delivery(seq))) => {
            movement.owns_generation(&summary.host, seq) && seq < reply.seq
        }
        (None, Some(ReceiptGeneration::Expired(seq))) => {
            seq == movement.through
                && summary.status == BuildStatus::NotRun
                && movement
                    .from
                    .as_ref()
                    .is_none_or(|label| label == &summary.host)
        }
        _ => false,
    }
}

/// Legacy ordinary compatibility validation (`hgl.notes.<recipient>`). Never upgrades an
/// ordinary receipt to protected-subject trust.
pub fn validate_legacy_ordinary_receipt(
    reply: &super::StreamNote,
    msg_id: Option<&str>,
    expected_id: Option<&str>,
    movement: Option<&BuildMove>,
) -> ReceiptCheck {
    if reply.subject != reply.note.recipient.subject() {
        return ReceiptCheck::Invalid("not an ordinary receipt subject".into());
    }
    let summary = match parse_legacy_receipt_body(&reply.note, expected_id) {
        Ok(s) => s,
        Err(why) => return ReceiptCheck::Invalid(why),
    };
    if let Some(m) = movement
        && !current_legacy_receipt(m, reply, msg_id, &summary)
    {
        return ReceiptCheck::Invalid("legacy receipt does not match current handoff".into());
    }
    ReceiptCheck::Valid(ResolvedReceipt {
        summary,
        trust: ReceiptTrust::LegacyOrdinary,
        dedup_key: None,
    })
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::StreamNote;
    use hgl_ai_proto::Kind;
    use hgl_ai_proto::build::{
        BUILD_COMPLETION_VERSION, BUILD_RECOVERY_VERSION, BuildJob, BuildStatus,
        CompletionProvenance, builder_inbox,
    };

    #[test]
    fn updated_run_seen_across_batches_is_sampled_once() {
        let a = "run.20261201-230000-aaaaaa";
        let b = "run.20261201-230001-bbbbbb";
        assert_eq!(
            distinct_run_keys(vec![b.into(), a.into(), b.into()]),
            [a, b]
        );
    }

    fn sample_job(id: &str, notify: Option<&str>) -> BuildJob {
        crate::build_fixture::job(id, "hgl-ai", "w18", notify)
    }

    fn sample_summary(job: &BuildJob, host: &str, status: BuildStatus) -> Summary {
        crate::build_fixture::summary(job, host, status, 500)
    }

    #[test]
    fn protected_builder_receipt_delivery_checks_generation_and_handoff() {
        let id = "20261207-120000-abcdef";
        let job = sample_job(id, Some("w18"));
        let summary = sample_summary(&job, "lab1", BuildStatus::Pass);
        let mut note = Note::new(
            builder_inbox("lab1").unwrap(),
            job.reply_to.clone(),
            Kind::Receipt,
            serde_json::to_string(&summary).unwrap(),
        );
        note.repo = Some(job.repo.clone());
        note.head = Some(job.head.clone());
        note.base = job.base.clone();
        note.issue = job.issue;
        let msg_id = ReceiptGeneration::Delivery(10).message_id(&note.recipient);
        let reply = StreamNote::with_meta(
            12,
            note.recipient.builder_subject(),
            Some(msg_id.clone()),
            note.clone(),
        );

        let ReceiptCheck::Valid(res) =
            validate_protected_builder_receipt_delivery(&reply, Some(&msg_id), Some(id), None)
        else {
            panic!("expected valid protected builder receipt");
        };
        assert_eq!(res.trust, ReceiptTrust::Builder);
        assert_eq!(
            res.dedup_key,
            Some(CompletionDedupKey {
                build_id: id.into(),
                delivery: 10,
                expired: false,
            })
        );

        // Missing or mismatched message id rejected
        assert!(matches!(
            validate_protected_builder_receipt_delivery(&reply, None, Some(id), None),
            ReceiptCheck::Invalid(_)
        ));
        // Out-of-order delivery >= reply.seq rejected
        let ooo = StreamNote::with_meta(
            10,
            note.recipient.builder_subject(),
            Some(msg_id.clone()),
            note.clone(),
        );
        assert!(matches!(
            validate_protected_builder_receipt_delivery(&ooo, Some(&msg_id), Some(id), None),
            ReceiptCheck::Invalid(_)
        ));
        // Fenced by BuildMove rejected
        let fenced = BuildMove {
            through: 10,
            job: job.clone(),
            to: Some("lab2".into()),
            from: Some("lab1".into()),
        };
        assert!(matches!(
            validate_protected_builder_receipt_delivery(
                &reply,
                Some(&msg_id),
                Some(id),
                Some(&fenced),
            ),
            ReceiptCheck::Invalid(_)
        ));
        // Replacement generation accepted by BuildMove
        let replacement = BuildMove {
            through: 5,
            job: job.clone(),
            to: Some("lab1".into()),
            from: Some("lab0".into()),
        };
        assert!(matches!(
            validate_protected_builder_receipt_delivery(
                &reply,
                Some(&msg_id),
                Some(id),
                Some(&replacement),
            ),
            ReceiptCheck::Valid(_)
        ));
    }

    #[test]
    fn build_recovery_expired_requires_committed_not_run_fence() {
        let id = "20261207-120000-abcdef";
        let job = sample_job(id, Some("w18"));
        let coord = Seat::new("coord").unwrap();
        let not_run = sample_summary(&job, "lab1", BuildStatus::NotRun);
        let expired = BuildRecovery::Expired {
            v: BUILD_RECOVERY_VERSION,
            through: 10,
            from: "lab1".into(),
            job: job.clone(),
            summary: not_run,
        };
        let fence = BuildMove {
            through: 10,
            job: job.clone(),
            to: None,
            from: Some("lab1".into()),
        };

        for (recipient, expected) in [
            (job.reply_to.clone(), Some(id)),
            (Seat::new("w18").unwrap(), None),
        ] {
            let mut note = Note::new(
                coord.clone(),
                recipient.clone(),
                Kind::Receipt,
                serde_json::to_string(&expired).unwrap(),
            );
            note.repo = Some(job.repo.clone());
            note.head = Some(job.head.clone());
            note.base = job.base.clone();
            note.issue = job.issue;
            let msg_id = ReceiptGeneration::Expired(10).message_id(&recipient);
            let reply = StreamNote::with_meta(
                15,
                recipient.build_recovery_subject(),
                Some(msg_id.clone()),
                note,
            );
            let ReceiptCheck::Valid(res) = validate_build_recovery_expired(
                &reply,
                Some(&msg_id),
                &coord,
                expected,
                Some(&fence),
            ) else {
                panic!("expected valid expired recovery for {recipient}");
            };
            assert_eq!(res.trust, ReceiptTrust::RecoveryExpired);
            assert_eq!(res.summary.status, BuildStatus::NotRun);
            assert_eq!(
                res.dedup_key,
                Some(CompletionDedupKey {
                    build_id: id.into(),
                    delivery: 10,
                    expired: true,
                })
            );
            // Unfenced expiry rejected
            assert!(matches!(
                validate_build_recovery_expired(&reply, Some(&msg_id), &coord, expected, None),
                ReceiptCheck::Invalid(_)
            ));
            // Non-terminal handoff (to == Some) rejected
            let moved = BuildMove {
                to: Some("lab2".into()),
                ..fence.clone()
            };
            assert!(matches!(
                validate_build_recovery_expired(
                    &reply,
                    Some(&msg_id),
                    &coord,
                    expected,
                    Some(&moved),
                ),
                ReceiptCheck::Invalid(_)
            ));
            // Wrong msg_id (Recovery instead of Expired) rejected
            let wrong_id = ReceiptGeneration::Recovery(10).message_id(&recipient);
            assert!(matches!(
                validate_build_recovery_expired(
                    &reply,
                    Some(&wrong_id),
                    &coord,
                    expected,
                    Some(&fence),
                ),
                ReceiptCheck::Invalid(_)
            ));
        }
    }

    #[test]
    fn build_recovery_completion_ref_requires_run_provenance_and_builder_completion() {
        let id = "20261207-120000-abcdef";
        let job = sample_job(id, Some("w18"));
        let coord = Seat::new("coord").unwrap();
        let summary = sample_summary(&job, "lab1", BuildStatus::Pass);
        let comp = BuildCompletion {
            v: BUILD_COMPLETION_VERSION,
            delivery: 10,
            job: job.clone(),
            summary: summary.clone(),
        };
        let comp_bytes = serde_json::to_vec(&comp).unwrap();
        let digest = completion_digest(&comp_bytes);
        let run_rec = RunRecord {
            summary: summary.clone(),
            completion: Some(CompletionProvenance {
                delivery: 10,
                completion_rev: 2,
                digest: digest.clone(),
            }),
            handoff: None,
        };
        let run_bytes = serde_json::to_vec(&run_rec).unwrap();

        let cref = BuildRecovery::CompletionRef {
            v: BUILD_RECOVERY_VERSION,
            delivery: 10,
            run_rev: 4,
            completion_rev: 2,
            digest: digest.clone(),
            host: "lab1".into(),
            job: job.clone(),
        };
        for (recipient, expected) in [
            (job.reply_to.clone(), Some(id)),
            (Seat::new("w18").unwrap(), None),
        ] {
            let mut note = Note::new(
                coord.clone(),
                recipient.clone(),
                Kind::Receipt,
                serde_json::to_string(&cref).unwrap(),
            );
            note.repo = Some(job.repo.clone());
            note.head = Some(job.head.clone());
            note.base = job.base.clone();
            note.issue = job.issue;
            let msg_id = ReceiptGeneration::Recovery(10).message_id(&recipient);
            let reply = StreamNote::with_meta(
                18,
                recipient.build_recovery_subject(),
                Some(msg_id.clone()),
                note,
            );
            let ReceiptCheck::Valid(res) = validate_build_recovery_completion_ref(
                &reply,
                Some(&msg_id),
                &coord,
                expected,
                None,
                Some(&run_bytes),
                Some((4, &run_bytes)),
                Some(&comp_bytes),
            ) else {
                panic!("expected valid completion ref for {recipient}");
            };
            assert_eq!(res.trust, ReceiptTrust::RecoveryCompletion);
            assert_eq!(res.summary, summary);
            // Shares the exact same CompletionDedupKey as direct builder delivery!
            assert_eq!(
                res.dedup_key,
                Some(CompletionDedupKey {
                    build_id: id.into(),
                    delivery: 10,
                    expired: false,
                })
            );

            // Reject orphan completion.<delivery> without winning run.<id>
            assert!(matches!(
                validate_build_recovery_completion_ref(
                    &reply,
                    Some(&msg_id),
                    &coord,
                    expected,
                    None,
                    None,
                    None,
                    Some(&comp_bytes),
                ),
                ReceiptCheck::Invalid(_)
            ));
            // Reject mutable run.<id> without matching builder completion.<delivery>
            assert!(matches!(
                validate_build_recovery_completion_ref(
                    &reply,
                    Some(&msg_id),
                    &coord,
                    expected,
                    None,
                    Some(&run_bytes),
                    Some((4, &run_bytes)),
                    None,
                ),
                ReceiptCheck::Invalid(_)
            ));
            // Reject historical run.<id> row without provenance
            let historical = serde_json::to_vec(&summary).unwrap();
            assert!(matches!(
                validate_build_recovery_completion_ref(
                    &reply,
                    Some(&msg_id),
                    &coord,
                    expected,
                    None,
                    Some(&historical),
                    Some((4, &historical)),
                    Some(&comp_bytes),
                ),
                ReceiptCheck::Invalid(_)
            ));
            // Reject tampered completion bytes (digest mismatch)
            let mut tampered_comp = comp.clone();
            tampered_comp.summary.status = BuildStatus::Fail;
            let tampered_bytes = serde_json::to_vec(&tampered_comp).unwrap();
            assert!(matches!(
                validate_build_recovery_completion_ref(
                    &reply,
                    Some(&msg_id),
                    &coord,
                    expected,
                    None,
                    Some(&run_bytes),
                    Some((4, &run_bytes)),
                    Some(&tampered_bytes),
                ),
                ReceiptCheck::Invalid(_)
            ));
            // Reject superseded run revision
            let later_run = RunRecord {
                summary: summary.clone(),
                completion: Some(CompletionProvenance {
                    delivery: 11,
                    completion_rev: 5,
                    digest: "c".repeat(64),
                }),
                handoff: None,
            };
            let later_bytes = serde_json::to_vec(&later_run).unwrap();
            assert!(matches!(
                validate_build_recovery_completion_ref(
                    &reply,
                    Some(&msg_id),
                    &coord,
                    expected,
                    None,
                    Some(&run_bytes),
                    Some((5, &later_bytes)),
                    Some(&comp_bytes),
                ),
                ReceiptCheck::Invalid(_)
            ));
        }
    }

    #[test]
    fn legacy_ordinary_receipt_keeps_legacy_trust_only() {
        let id = "20261207-120000-abcdef";
        let job = sample_job(id, Some("w18"));
        let summary = sample_summary(&job, "lab1", BuildStatus::Pass);
        let note = Note::new(
            builder_inbox("lab1").unwrap(),
            job.reply_to.clone(),
            Kind::Receipt,
            serde_json::to_string(&summary).unwrap(),
        );
        let reply = StreamNote::new(12, note);
        let ReceiptCheck::Valid(res) =
            validate_legacy_ordinary_receipt(&reply, None, Some(id), None)
        else {
            panic!("expected legacy ordinary receipt to remain valid");
        };
        assert_eq!(res.trust, ReceiptTrust::LegacyOrdinary);
        assert_eq!(res.dedup_key, None);
    }
}
