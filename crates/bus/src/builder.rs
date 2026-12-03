//! Builder storage ownership: one lease-bound epoch per bucket, and optimistic writes
//! fenced by the bucket stream's last sequence (docs/build.md §2b, BUILD-16 and BUILD-17).

use async_nats::jetstream::context::{Publish, PublishErrorKind, RequestErrorKind};
use async_nats::jetstream::kv;
use hgl_ai_proto::build::{KV_BUILD, KV_VERDICTS, builder_key};
use serde::{Deserialize, Serialize};

use super::{Bus, BusError, Lease, Result, check_kv_key, check_value_size, nats, utc_now_stamp};

const STEP_ATTEMPTS: u32 = 16;

/// A bucket whose writes a builder epoch fences.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuilderBucket {
    Build,
    Verdicts,
}

impl BuilderBucket {
    fn name(self) -> &'static str {
        match self {
            Self::Build => KV_BUILD,
            Self::Verdicts => KV_VERDICTS,
        }
    }

    fn epoch_key(self, label: &str) -> String {
        match self {
            Self::Build => format!("run.e.{label}"),
            Self::Verdicts => format!("epoch.{label}"),
        }
    }

    async fn store(self, bus: &Bus) -> Result<&kv::Store> {
        match self {
            Self::Build => bus.store(&bus.build, KV_BUILD).await,
            Self::Verdicts => bus.store(&bus.verdicts, KV_VERDICTS).await,
        }
    }
}

/// The identity one builder lease carries into both bucket epochs. Refreshes do not change
/// its generation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuilderOwner {
    holder: String,
    generation: u64,
    locks: String,
}

impl BuilderOwner {
    pub fn new(lease: &Lease) -> Self {
        Self {
            holder: lease.record().holder.clone(),
            generation: lease.generation(),
            locks: lease.identity().to_string(),
        }
    }

    fn owns(&self, epoch: &BuilderEpoch) -> bool {
        self.holder == epoch.holder
            && self.generation == epoch.generation
            && self.locks == epoch.locks
    }

    fn matches_lease(&self, lease: &Lease) -> bool {
        self.holder == lease.record().holder
            && self.generation == lease.generation()
            && self.locks == lease.identity().to_string()
    }
}

/// The generation and lock-bucket identity an epoch replaced.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuilderPrev {
    pub generation: u64,
    pub locks: String,
}

/// The durable ownership record at `run.e.<label>` or `epoch.<label>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuilderEpoch {
    pub holder: String,
    pub at: String,
    pub generation: u64,
    pub locks: String,
    pub prev: Option<BuilderPrev>,
}

impl BuilderEpoch {
    fn predecessor(&self) -> BuilderPrev {
        BuilderPrev {
            generation: self.generation,
            locks: self.locks.clone(),
        }
    }
}

/// A key's newest message. `value: None` is a delete or purge marker; `entry: None` in
/// [`BuilderSnapshot`] means the key has no message at all.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuilderEntry {
    pub value: Option<Vec<u8>>,
    pub revision: u64,
}

/// The bucket sequence and key read for one fenced attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuilderSnapshot {
    pub sequence: u64,
    pub entry: Option<BuilderEntry>,
}

/// What a fenced attempt decided from its fresh snapshot.
pub enum BuilderDecision<T> {
    /// Nothing needs writing. Also the answer when a retry finds an unanswered write landed.
    Done(T),
    Put(Vec<u8>, T),
    /// Purge the key and its history.
    Delete(T),
}

/// One installed bucket epoch, used for every fenced write under that ownership.
#[derive(Debug, Clone)]
pub struct BuilderStore {
    bucket: BuilderBucket,
    label: String,
    epoch: BuilderEpoch,
    sequence: u64,
}

impl BuilderStore {
    pub fn epoch(&self) -> &BuilderEpoch {
        &self.epoch
    }

    /// The accepted stream sequence of this epoch.
    pub fn sequence(&self) -> u64 {
        self.sequence
    }

    fn lost(&self) -> BusError {
        BusError::LeaseLost {
            name: format!("builder.{}", self.label),
        }
    }

    /// Read the bucket tip, this epoch and `key`, let `decide` read anything else and choose
    /// a write, then publish with `Nats-Expected-Last-Sequence`. A refusal or an unanswered
    /// publish starts the whole step again, at most 16 times. A missing, deleted or foreign
    /// epoch is [`BusError::LeaseLost`].
    pub async fn step<T, F>(&self, bus: &Bus, key: &str, mut decide: F) -> Result<T>
    where
        F: AsyncFnMut(BuilderSnapshot) -> Result<BuilderDecision<T>>,
    {
        check_kv_key(key)?;
        let store = self.bucket.store(bus).await?;
        let epoch_key = self.bucket.epoch_key(&self.label);
        let mut last = None;
        for _ in 0..STEP_ATTEMPTS {
            let sequence = bucket_sequence(bus, store).await?;
            let current = read_entry(bus, store, &epoch_key).await?;
            if current.as_ref().is_some_and(|e| e.revision > sequence) {
                last = Some(sequence_conflict(self.bucket, &epoch_key, sequence));
                continue;
            }
            let current = current.and_then(|e| e.value).ok_or_else(|| self.lost())?;
            let Ok(current) = serde_json::from_slice::<BuilderEpoch>(&current) else {
                return Err(self.lost());
            };
            if !same_epoch(&self.epoch, &current) {
                return Err(self.lost());
            }
            let entry = read_entry(bus, store, key).await?;
            if entry.as_ref().is_some_and(|e| e.revision > sequence) {
                last = Some(sequence_conflict(self.bucket, key, sequence));
                continue;
            }
            let decision = decide(BuilderSnapshot { sequence, entry }).await?;
            let (value, result) = match decision {
                BuilderDecision::Done(result) => return Ok(result),
                BuilderDecision::Put(value, result) => (Some(value), result),
                BuilderDecision::Delete(result) => (None, result),
            };
            match publish_fenced(bus, self.bucket, key, value.as_deref(), sequence).await {
                Ok(_) => return Ok(result),
                Err(e @ BusError::Conflict { .. }) | Err(e @ BusError::Unreachable { .. }) => {
                    last = Some(e);
                }
                Err(e) => return Err(e),
            }
        }
        Err(last.expect("a fenced step makes at least one attempt"))
    }
}

impl Bus {
    /// Install `label`'s epoch in `bucket`, bound to `owner` and confirmed against `lease`.
    /// The same [`BuilderOwner`] must be used for both buckets. A later generation in the
    /// same `HGL_LOCKS` bucket stops a delayed install with [`BusError::LeaseLost`]. After
    /// installation, a deliberately stale write must be refused or this returns an error.
    pub async fn builder_epoch_install(
        &self,
        owner: &BuilderOwner,
        lease: &mut Lease,
        label: &str,
        bucket: BuilderBucket,
    ) -> Result<BuilderStore> {
        let lease_name = builder_key(label);
        if lease.name() != lease_name {
            return Err(BusError::Nats(format!(
                "builder label {label} requires lease {lease_name}, not {}",
                lease.name()
            )));
        }
        if !owner.matches_lease(lease) {
            return Err(BusError::Nats(
                "builder owner does not match the lease being confirmed".into(),
            ));
        }
        let key = bucket.epoch_key(label);
        check_kv_key(&key)?;
        let store = bucket.store(self).await?;
        let at = utc_now_stamp();
        let mut last = None;
        for _ in 0..STEP_ATTEMPTS {
            let sequence = bucket_sequence(self, store).await?;
            let current = read_entry(self, store, &key).await?;
            if current.as_ref().is_some_and(|e| e.revision > sequence) {
                last = Some(sequence_conflict(bucket, &key, sequence));
                continue;
            }
            let current_revision = current.as_ref().map(|e| e.revision);
            let previous = match current.and_then(|e| e.value) {
                Some(value) => {
                    let epoch: BuilderEpoch = serde_json::from_slice(&value)
                        .map_err(|e| nats(&format!("reading builder epoch {key}"), e))?;
                    if owner.owns(&epoch) {
                        lease.refresh().await?;
                        let installed = BuilderStore {
                            bucket,
                            label: label.to_string(),
                            sequence: current_revision.expect("an existing epoch has a revision"),
                            epoch,
                        };
                        installed.check_stale_write(self).await?;
                        return Ok(installed);
                    }
                    if epoch.locks == owner.locks && epoch.generation > owner.generation {
                        return Err(BusError::LeaseLost {
                            name: format!("builder.{label}"),
                        });
                    }
                    Some(epoch.predecessor())
                }
                None => None,
            };
            lease.refresh().await?;
            let epoch = BuilderEpoch {
                holder: owner.holder.clone(),
                at: at.clone(),
                generation: owner.generation,
                locks: owner.locks.clone(),
                prev: previous,
            };
            let value = serde_json::to_vec(&epoch)
                .map_err(|e| nats(&format!("encoding builder epoch {key}"), e))?;
            match publish_fenced(self, bucket, &key, Some(&value), sequence).await {
                Ok(sequence) => {
                    let installed = BuilderStore {
                        bucket,
                        label: label.to_string(),
                        epoch,
                        sequence,
                    };
                    installed.check_stale_write(self).await?;
                    return Ok(installed);
                }
                Err(e @ BusError::Conflict { .. }) | Err(e @ BusError::Unreachable { .. }) => {
                    last = Some(e);
                }
                Err(e) => return Err(e),
            }
        }
        Err(last.expect("an epoch install makes at least one attempt"))
    }
}

impl BuilderStore {
    async fn check_stale_write(&self, bus: &Bus) -> Result<()> {
        let key = self.bucket.epoch_key(&self.label);
        let value = serde_json::to_vec(&self.epoch)
            .map_err(|e| nats(&format!("encoding builder epoch {key}"), e))?;
        match publish_fenced(
            bus,
            self.bucket,
            &key,
            Some(&value),
            self.sequence.saturating_sub(1),
        )
        .await
        {
            Err(BusError::Conflict { .. }) => Ok(()),
            Ok(_) => Err(BusError::FenceUnsupported(format!(
                "a deliberately stale write to {key} was accepted"
            ))),
            Err(e) => Err(e),
        }
    }
}

fn same_epoch(expected: &BuilderEpoch, current: &BuilderEpoch) -> bool {
    expected.holder == current.holder
        && expected.generation == current.generation
        && expected.locks == current.locks
}

async fn bucket_sequence(bus: &Bus, store: &kv::Store) -> Result<u64> {
    let mut stream = store.stream.clone();
    let info = stream.info().await.map_err(|e| match e.kind() {
        RequestErrorKind::TimedOut | RequestErrorKind::NoResponders => BusError::Unreachable {
            url: bus.url.clone(),
            reason: format!("reading bucket {}: {e}", store.name),
        },
        _ => nats(&format!("reading bucket {}", store.name), e),
    })?;
    Ok(info.state.last_sequence)
}

async fn read_entry(bus: &Bus, store: &kv::Store, key: &str) -> Result<Option<BuilderEntry>> {
    let entry = store.entry(key).await.map_err(|e| match e.kind() {
        kv::EntryErrorKind::TimedOut => BusError::Unreachable {
            url: bus.url.clone(),
            reason: format!("reading {key}: {e}"),
        },
        _ => nats(&format!("reading {key}"), e),
    })?;
    let Some(entry) = entry else { return Ok(None) };
    if entry.operation == kv::Operation::Put {
        check_value_size(key, entry.value.len())?;
    }
    Ok(Some(BuilderEntry {
        value: (entry.operation == kv::Operation::Put).then(|| entry.value.to_vec()),
        revision: entry.revision,
    }))
}

fn sequence_conflict(bucket: BuilderBucket, key: &str, sequence: u64) -> BusError {
    BusError::Conflict {
        key: format!("{}.{key}", bucket.name()),
        expected: sequence,
    }
}

async fn publish_fenced(
    bus: &Bus,
    bucket: BuilderBucket,
    key: &str,
    value: Option<&[u8]>,
    sequence: u64,
) -> Result<u64> {
    let payload = value.unwrap_or_default();
    check_value_size(key, payload.len())?;
    let mut publish = Publish::build()
        .payload(payload.to_vec().into())
        .expected_last_sequence(sequence);
    if value.is_none() {
        publish = publish
            .header("KV-Operation", "PURGE")
            .header("Nats-Rollup", "sub");
    }
    let subject = bus.kv_subject(bucket.name(), key);
    bus.guarded(&subject, async {
        let ack = bus
            .js
            .send_publish(subject.clone(), publish)
            .await
            .map_err(|e| fenced_publish_error(bus, bucket, key, sequence, e))?;
        ack.await
            .map(|a| a.sequence)
            .map_err(|e| fenced_publish_error(bus, bucket, key, sequence, e))
    })
    .await
}

fn fenced_publish_error(
    bus: &Bus,
    bucket: BuilderBucket,
    key: &str,
    sequence: u64,
    e: async_nats::jetstream::context::PublishError,
) -> BusError {
    match e.kind() {
        PublishErrorKind::WrongLastSequence => sequence_conflict(bucket, key, sequence),
        PublishErrorKind::TimedOut | PublishErrorKind::BrokenPipe => BusError::Unreachable {
            url: bus.url.clone(),
            reason: format!(
                "writing {}.{key} at bucket sequence {sequence}: {e}; whether it was written is unknown",
                bucket.name()
            ),
        },
        _ => super::publish_error(&bus.kv_subject(bucket.name(), key), e),
    }
}
