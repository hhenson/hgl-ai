//! Release-back storage ownership: one lease-bound epoch per repository in `HGL_BUILD`,
//! and compare-and-set writes fenced by the bucket stream's last sequence (mirroring
//! `builder.rs` / hgl-ai#774 for `HGL_BUILD/release-back.<repo>`).

use async_nats::jetstream::context::{Publish, PublishErrorKind, RequestErrorKind};
use async_nats::jetstream::kv;
use hgl_ai_proto::build::KV_BUILD;
use hgl_ai_proto::repo_key;
use serde::{Deserialize, Serialize};

use super::{Bus, BusError, Lease, Result, check_kv_key, check_value_size, nats, utc_now_stamp};

const STEP_ATTEMPTS: u32 = 16;

/// `HGL_LOCKS/release-back.<repo>` lease key.
pub fn release_lease_key(repo: &str) -> String {
    format!("release-back.{}", repo_key(repo))
}

/// `HGL_BUILD/release-back.e.<repo>` durable epoch key fencing release-back record writes.
pub fn release_epoch_key(repo: &str) -> String {
    format!("release-back.e.{}", repo_key(repo))
}

/// Durable ownership record at `HGL_BUILD/release-back.e.<repo>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseEpoch {
    pub holder: String,
    pub at: String,
    pub generation: u64,
    pub locks: String,
}

impl ReleaseEpoch {
    fn same_owner(&self, other: &Self) -> bool {
        self.holder == other.holder
            && self.generation == other.generation
            && self.locks == other.locks
    }

    fn matches_lease(&self, lease: &Lease) -> bool {
        self.holder == lease.record().holder
            && self.generation == lease.generation()
            && self.locks == lease.identity().to_string()
    }
}

/// Installed `HGL_BUILD` epoch fencing release-back record writes for one repository.
#[derive(Debug, Clone)]
pub struct ReleaseFence {
    repo: String,
    epoch: ReleaseEpoch,
    sequence: u64,
}

impl ReleaseFence {
    pub fn repo(&self) -> &str {
        &self.repo
    }

    pub fn epoch(&self) -> &ReleaseEpoch {
        &self.epoch
    }

    pub fn generation(&self) -> u64 {
        self.epoch.generation
    }

    pub fn locks(&self) -> &str {
        &self.epoch.locks
    }

    pub fn holder(&self) -> &str {
        &self.epoch.holder
    }

    pub fn sequence(&self) -> u64 {
        self.sequence
    }

    fn lost(&self) -> BusError {
        BusError::LeaseLost {
            name: release_lease_key(&self.repo),
        }
    }
}

impl Bus {
    /// Install `repo`'s release epoch in `HGL_BUILD`, bound to `lease`'s generation and lock
    /// bucket identity. A later generation in the same `HGL_LOCKS` bucket stops a delayed install
    /// with [`BusError::LeaseLost`]. After installation, verifies that a deliberately stale
    /// `Nats-Expected-Last-Sequence` publish is rejected by the server.
    pub async fn release_epoch_install(
        &self,
        lease: &mut Lease,
        repo: &str,
    ) -> Result<ReleaseFence> {
        let repo_k = repo_key(repo);
        let expected_lease = release_lease_key(&repo_k);
        if lease.name() != expected_lease {
            return Err(BusError::Nats(format!(
                "release repo {repo_k} requires lease {expected_lease}, not {}",
                lease.name()
            )));
        }
        let key = release_epoch_key(&repo_k);
        check_kv_key(&key)?;
        let store = self.store(&self.build, KV_BUILD).await?;
        let at = utc_now_stamp();
        let locks_id = lease.identity().to_string();
        let mut last = None;

        for _ in 0..STEP_ATTEMPTS {
            let sequence = bucket_sequence(self, store).await?;
            let current = read_entry(self, store, &key).await?;
            if current.as_ref().is_some_and(|e| e.revision > sequence) {
                last = Some(sequence_conflict(&key, sequence));
                continue;
            }
            let current_rev = current.as_ref().map(|e| e.revision);
            if let Some(value) = current.and_then(|e| e.value) {
                let epoch: ReleaseEpoch = serde_json::from_slice(&value)
                    .map_err(|e| nats(&format!("reading release epoch {key}"), e))?;
                if epoch.matches_lease(lease) {
                    lease.refresh().await?;
                    let installed = ReleaseFence {
                        repo: repo_k,
                        epoch,
                        sequence: current_rev.expect("existing epoch has a revision"),
                    };
                    installed.check_stale_write(self).await?;
                    return Ok(installed);
                }
                if epoch.locks == locks_id && epoch.generation > lease.generation() {
                    return Err(BusError::LeaseLost {
                        name: expected_lease,
                    });
                }
            }

            lease.refresh().await?;
            let epoch = ReleaseEpoch {
                holder: lease.record().holder.clone(),
                at: at.clone(),
                generation: lease.generation(),
                locks: locks_id.clone(),
            };
            let value = serde_json::to_vec(&epoch)
                .map_err(|e| nats(&format!("encoding release epoch {key}"), e))?;
            match publish_build_fenced(self, &key, &value, sequence).await {
                Ok(seq) => {
                    let installed = ReleaseFence {
                        repo: repo_k,
                        epoch,
                        sequence: seq,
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
        Err(last.expect("release epoch install makes at least one attempt"))
    }

    /// Write `value` to `HGL_BUILD/<key>` asserting both `expected_revision` (0 = create-only)
    /// AND that `fence`'s epoch is still the active epoch in `HGL_BUILD/release-back.e.<repo>`
    /// at the exact bucket stream sequence (`Nats-Expected-Last-Sequence`).
    ///
    /// If another holder installed a newer epoch before or during the publish, JetStream rejects
    /// the write atomically and this returns [`BusError::LeaseLost`] without mutating `key`.
    pub async fn release_build_fenced_put(
        &self,
        fence: &ReleaseFence,
        key: &str,
        value: &[u8],
        expected_revision: u64,
    ) -> Result<u64> {
        self.release_build_fenced_put_with_hook(fence, key, value, expected_revision, || async {})
            .await
    }

    /// Internal/testable variant allowing a hook between the epoch/key snapshot and the
    /// `Nats-Expected-Last-Sequence` publish so tests can pause an already-dispatched write
    /// across a live takeover.
    #[doc(hidden)]
    pub async fn release_build_fenced_put_with_hook<F, Fut>(
        &self,
        fence: &ReleaseFence,
        key: &str,
        value: &[u8],
        expected_revision: u64,
        mut before_publish: F,
    ) -> Result<u64>
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        check_kv_key(key)?;
        check_value_size(key, value.len())?;
        let store = self.store(&self.build, KV_BUILD).await?;
        let epoch_key = release_epoch_key(&fence.repo);
        let mut last = None;

        for _ in 0..STEP_ATTEMPTS {
            let sequence = bucket_sequence(self, store).await?;
            let current_epoch = read_entry(self, store, &epoch_key).await?;
            if current_epoch
                .as_ref()
                .is_some_and(|e| e.revision > sequence)
            {
                last = Some(sequence_conflict(&epoch_key, sequence));
                continue;
            }
            let current_epoch = current_epoch
                .and_then(|e| e.value)
                .ok_or_else(|| fence.lost())?;
            let Ok(current_epoch) = serde_json::from_slice::<ReleaseEpoch>(&current_epoch) else {
                return Err(fence.lost());
            };
            if !fence.epoch.same_owner(&current_epoch) {
                return Err(fence.lost());
            }

            let entry = read_entry(self, store, key).await?;
            if entry.as_ref().is_some_and(|e| e.revision > sequence) {
                last = Some(sequence_conflict(key, sequence));
                continue;
            }
            let actual_rev = entry
                .as_ref()
                .and_then(|e| e.value.as_ref().map(|_| e.revision))
                .unwrap_or(0);
            if actual_rev != expected_revision {
                return Err(BusError::Conflict {
                    key: key.to_string(),
                    expected: expected_revision,
                });
            }

            before_publish().await;

            match publish_build_fenced(self, key, value, sequence).await {
                Ok(new_seq) => return Ok(new_seq),
                Err(e @ BusError::Conflict { .. }) | Err(e @ BusError::Unreachable { .. }) => {
                    last = Some(e);
                }
                Err(e) => return Err(e),
            }
        }
        Err(last.expect("fenced release write makes at least one attempt"))
    }
}

impl ReleaseFence {
    async fn check_stale_write(&self, bus: &Bus) -> Result<()> {
        let key = release_epoch_key(&self.repo);
        let value = serde_json::to_vec(&self.epoch)
            .map_err(|e| nats(&format!("encoding release epoch {key}"), e))?;
        match publish_build_fenced(bus, &key, &value, self.sequence.saturating_sub(1)).await {
            Err(BusError::Conflict { .. }) => Ok(()),
            Ok(_) => Err(BusError::FenceUnsupported(format!(
                "a deliberately stale write to {key} was accepted"
            ))),
            Err(e) => Err(e),
        }
    }
}

struct Entry {
    value: Option<Vec<u8>>,
    revision: u64,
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

async fn read_entry(bus: &Bus, store: &kv::Store, key: &str) -> Result<Option<Entry>> {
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
    Ok(Some(Entry {
        value: (entry.operation == kv::Operation::Put).then(|| entry.value.to_vec()),
        revision: entry.revision,
    }))
}

fn sequence_conflict(key: &str, sequence: u64) -> BusError {
    BusError::Conflict {
        key: format!("{KV_BUILD}.{key}"),
        expected: sequence,
    }
}

async fn publish_build_fenced(bus: &Bus, key: &str, value: &[u8], sequence: u64) -> Result<u64> {
    check_value_size(key, value.len())?;
    let publish = Publish::build()
        .payload(value.to_vec().into())
        .expected_last_sequence(sequence);
    let subject = bus.kv_subject(KV_BUILD, key);
    bus.guarded(&subject, async {
        let ack = bus
            .js
            .send_publish(subject.clone(), publish)
            .await
            .map_err(|e| fenced_publish_error(bus, key, sequence, e))?;
        ack.await
            .map(|a| a.sequence)
            .map_err(|e| fenced_publish_error(bus, key, sequence, e))
    })
    .await
}

fn fenced_publish_error(
    bus: &Bus,
    key: &str,
    sequence: u64,
    e: async_nats::jetstream::context::PublishError,
) -> BusError {
    match e.kind() {
        PublishErrorKind::WrongLastSequence => sequence_conflict(key, sequence),
        PublishErrorKind::TimedOut | PublishErrorKind::BrokenPipe => BusError::Unreachable {
            url: bus.url.clone(),
            reason: format!(
                "writing {KV_BUILD}.{key} at bucket sequence {sequence}: {e}; whether it was written is unknown"
            ),
        },
        _ => super::publish_error(&bus.kv_subject(KV_BUILD, key), e),
    }
}
