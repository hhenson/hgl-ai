//! Hub store access for release-back records (`HGL_BUILD/release-back.<repo>`),
//! version bump bindings (`HGL_BUILD/bump.<repo>`), and intake records (FORGE-11).

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use hgl_ai_bus::{Bus, BusError, Lease, ReleaseFence};
use hgl_ai_proto::repo_key;
use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use super::ReleaseBackRecord;
use super::port::BoxFuture;
use crate::{Error, Result, invalid};

const MIN_LEASE_REFRESH: Duration = Duration::from_millis(25);
const MAX_LEASE_REFRESH: Duration = Duration::from_secs(60);

fn map_fence_error(err: BusError) -> Error {
    match err {
        BusError::LeaseLost { name } => Error::LeaseLost(format!(
            "release lease {name} is no longer ours (fenced by a newer ownership generation)"
        )),
        other => other.into(),
    }
}

/// `HGL_BUILD/release-back.<repo>` (§12.6, no age limit).
pub fn record_key(repo: &str) -> String {
    format!("release-back.{}", repo_key(repo))
}

/// `HGL_LOCKS/release-back.<repo>` per-repository release lease (§12.6, §12.8).
pub fn lease_key(repo: &str) -> String {
    hgl_ai_bus::release_lease_key(repo)
}

/// `HGL_BUILD/release-back.e.<repo>` per-repository release epoch key fencing `HGL_BUILD` writes.
pub fn epoch_key(repo: &str) -> String {
    hgl_ai_bus::release_epoch_key(repo)
}

/// `HGL_BUILD/bump.<repo>` (FORGE-17).
pub fn bump_key(repo: &str) -> String {
    format!("bump.{}", repo_key(repo))
}

/// Prefix of `HGL_BUILD/intake.<repo>.<public_number>` (FORGE-11).
pub fn intake_prefix(repo: &str) -> String {
    format!("intake.{}.", repo_key(repo))
}

/// Key of one FORGE-11 intake record in `HGL_BUILD`.
pub fn intake_key(repo: &str, public_number: u64) -> String {
    format!("intake.{}.{public_number}", repo_key(repo))
}

/// Fields of `HGL_BUILD/bump.<repo>` relevant to FORGE-17 commit binding.
///
/// Extra fields written by `bump::execute::Record` are ignored so this reader stays
/// compatible with both current and slice 4c bump journals.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BumpBinding {
    pub next: String,
    pub tag: String,
    #[serde(default)]
    pub landed: Option<String>,
    #[serde(default)]
    pub tree: Option<String>,
    #[serde(default)]
    pub release_commit: Option<String>,
    #[serde(default)]
    pub done: bool,
    #[serde(default)]
    pub superseded: bool,
}

impl BumpBinding {
    pub fn validate(&self) -> Result<()> {
        if self.next.trim().is_empty()
            || self
                .next
                .chars()
                .any(|c| c.is_control() || c.is_whitespace())
        {
            return Err(invalid("bump record has an invalid next version"));
        }
        if self.tag.trim().is_empty()
            || self
                .tag
                .chars()
                .any(|c| c.is_control() || c.is_whitespace())
        {
            return Err(invalid("bump record has an invalid tag"));
        }
        if let Some(sha) = &self.landed {
            hgl_ai_proto::check_head(sha)?;
        }
        if let Some(tree) = &self.tree {
            hgl_ai_proto::check_head(tree)?;
        }
        if let Some(release) = &self.release_commit {
            hgl_ai_proto::check_head(release)?;
        }
        Ok(())
    }
}

/// FORGE-11 intake record linking an outside public item to its forge issue or PR.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IntakeRecord {
    /// Origin marker (for example `gh:<repo>#<public_number>`).
    pub origin: String,
    pub repo: String,
    pub public_number: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forge_number: Option<u64>,
    #[serde(default = "default_true")]
    pub is_issue: bool,
}

fn default_true() -> bool {
    true
}

/// Stable ownership generation carried by a [`ReleaseLease`] into both `HGL_BUILD` and
/// fork Git epoch fencing (`refs/release/epoch`). Unchanged across lease refreshes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseIdentity {
    pub holder: String,
    pub generation: u64,
    pub locks: String,
}

/// Held per-repository release lease (§12.6, §12.8).
///
/// Refreshed in the background while held so long Git reads cannot outlive the lock bucket's
/// `max_age`, and bound to an installed `HGL_BUILD` epoch so displaced writers are rejected
/// atomically even across a takeover between confirmation and commit.
pub struct ReleaseLease {
    inner: Option<Box<dyn ReleaseLeaseGuard>>,
}

trait ReleaseLeaseGuard: Send + Sync {
    fn identity(&self) -> LeaseIdentity;
    fn bus_fence(&self) -> Option<&ReleaseFence>;
    fn confirm<'a>(&'a self, step: &'a str) -> BoxFuture<'a, Result<()>>;
    fn release_boxed(self: Box<Self>) -> BoxFuture<'static, Result<()>>;
}

impl ReleaseLease {
    /// Ownership identity (`holder`, `generation`, `locks`) of this lease.
    pub fn identity(&self) -> Result<LeaseIdentity> {
        let Some(guard) = self.inner.as_ref() else {
            return Err(Error::LeaseLost("release lease already released".into()));
        };
        Ok(guard.identity())
    }

    /// Underlying `HGL_BUILD` epoch fence when backed by a live NATS JetStream bus.
    pub fn bus_fence(&self) -> Option<&ReleaseFence> {
        self.inner.as_ref().and_then(|g| g.bus_fence())
    }

    /// Confirm, via a live compare-and-set refresh on the hub (or token check in memory),
    /// that this lease is still ours right before `step`. Fails with [`Error::LeaseLost`] if
    /// expired or transferred to another holder.
    pub async fn confirm(&self, step: &str) -> Result<()> {
        let Some(guard) = self.inner.as_ref() else {
            return Err(Error::LeaseLost(format!(
                "release lease already released; stopped before {step}"
            )));
        };
        guard.confirm(step).await
    }

    /// Stop background renewal and delete the lease if it is still ours.
    pub async fn release(mut self) -> Result<()> {
        if let Some(guard) = self.inner.take() {
            guard.release_boxed().await?;
        }
        Ok(())
    }
}

struct BusSharedLease {
    name: String,
    lease: tokio::sync::Mutex<Option<Lease>>,
    lost: AtomicBool,
}

impl BusSharedLease {
    async fn refresh(&self) -> Result<bool> {
        if self.lost.load(Ordering::SeqCst) {
            return Ok(false);
        }
        let mut guard = self.lease.lock().await;
        let Some(lease) = guard.as_mut() else {
            return Ok(false);
        };
        match lease.refresh().await {
            Ok(()) => Ok(true),
            Err(BusError::LeaseLost { .. }) => {
                self.lost.store(true, Ordering::SeqCst);
                Ok(false)
            }
            Err(e) => Err(e.into()),
        }
    }
}

struct BusLeaseGuard {
    shared: Arc<BusSharedLease>,
    fence: ReleaseFence,
    stop: Option<oneshot::Sender<()>>,
    task: Option<JoinHandle<()>>,
}

impl BusLeaseGuard {
    fn new(lease: Lease, max_age: Duration, fence: ReleaseFence) -> Self {
        let name = lease.name().to_string();
        let every = if max_age.is_zero() {
            MAX_LEASE_REFRESH
        } else {
            (max_age / 3).clamp(MIN_LEASE_REFRESH, MAX_LEASE_REFRESH)
        };
        let shared = Arc::new(BusSharedLease {
            name,
            lease: tokio::sync::Mutex::new(Some(lease)),
            lost: AtomicBool::new(false),
        });
        let (stop, stopped) = oneshot::channel();
        let task = tokio::spawn(keep_release_lease(Arc::clone(&shared), every, stopped));
        Self {
            shared,
            fence,
            stop: Some(stop),
            task: Some(task),
        }
    }
}

impl Drop for BusLeaseGuard {
    fn drop(&mut self) {
        // Dropping the sender wakes the refresher task so it releases the lease cleanly.
        self.stop.take();
    }
}

async fn keep_release_lease(
    shared: Arc<BusSharedLease>,
    every: Duration,
    mut stopped: oneshot::Receiver<()>,
) {
    let mut lost = false;
    loop {
        tokio::select! {
            _ = &mut stopped => break,
            _ = tokio::time::sleep(every), if !lost => match shared.refresh().await {
                Ok(true) => {}
                Ok(false) => {
                    lost = true;
                }
                Err(_) => {}
            },
        }
    }
    let lease = shared.lease.lock().await.take();
    if let Some(l) = lease {
        let _ = l.release().await;
    }
}

impl ReleaseLeaseGuard for BusLeaseGuard {
    fn identity(&self) -> LeaseIdentity {
        LeaseIdentity {
            holder: self.fence.holder().to_string(),
            generation: self.fence.generation(),
            locks: self.fence.locks().to_string(),
        }
    }

    fn bus_fence(&self) -> Option<&ReleaseFence> {
        Some(&self.fence)
    }

    fn confirm<'a>(&'a self, step: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            if self.shared.refresh().await? {
                return Ok(());
            }
            Err(Error::LeaseLost(format!(
                "release lease {} is no longer ours (expired or transferred); stopped before {step}",
                self.shared.name
            )))
        })
    }

    fn release_boxed(mut self: Box<Self>) -> BoxFuture<'static, Result<()>> {
        Box::pin(async move {
            if let Some(stop) = self.stop.take() {
                let _ = stop.send(());
            }
            if let Some(task) = self.task.take() {
                let _ = task.await;
            }
            Ok(())
        })
    }
}

struct MemoryLeaseGuard {
    leases: Arc<Mutex<BTreeMap<String, (String, u64)>>>,
    key: String,
    holder: String,
    token: u64,
    released: AtomicBool,
}

impl MemoryLeaseGuard {
    fn is_ours(&self) -> bool {
        if self.released.load(Ordering::SeqCst) {
            return false;
        }
        self.leases
            .lock()
            .ok()
            .and_then(|g| g.get(&self.key).cloned())
            .is_some_and(|(h, t)| h == self.holder && t == self.token)
    }

    fn clear(&self) {
        if self.released.swap(true, Ordering::SeqCst) {
            return;
        }
        if let Ok(mut guard) = self.leases.lock()
            && guard
                .get(&self.key)
                .is_some_and(|(h, t)| h == &self.holder && *t == self.token)
        {
            guard.remove(&self.key);
        }
    }
}

impl Drop for MemoryLeaseGuard {
    fn drop(&mut self) {
        self.clear();
    }
}

impl ReleaseLeaseGuard for MemoryLeaseGuard {
    fn identity(&self) -> LeaseIdentity {
        LeaseIdentity {
            holder: self.holder.clone(),
            generation: self.token,
            locks: "memory".to_string(),
        }
    }

    fn bus_fence(&self) -> Option<&ReleaseFence> {
        None
    }

    fn confirm<'a>(&'a self, step: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            if self.is_ours() {
                return Ok(());
            }
            Err(Error::LeaseLost(format!(
                "release lease {} is no longer ours (expired or transferred); stopped before {step}",
                self.key
            )))
        })
    }

    fn release_boxed(self: Box<Self>) -> BoxFuture<'static, Result<()>> {
        self.clear();
        Box::pin(async { Ok(()) })
    }
}

/// Hub store abstraction for release-back reads, fenced CAS record writes, and per-repo leases
/// (backed by `HGL_BUILD` + `HGL_LOCKS` or deterministic in-memory test state).
pub trait ReleaseStore: Send + Sync {
    fn load_record<'a>(
        &'a self,
        repo: &'a str,
    ) -> BoxFuture<'a, Result<Option<(ReleaseBackRecord, u64)>>>;

    /// Compare-and-set write of `HGL_BUILD/release-back.<repo>`.
    /// `expected_revision == 0` requires the record to be absent (create-only).
    fn save_record<'a>(
        &'a self,
        repo: &'a str,
        record: &'a ReleaseBackRecord,
        expected_revision: u64,
    ) -> BoxFuture<'a, Result<u64>>;

    /// Lease-fenced compare-and-set write of `HGL_BUILD/release-back.<repo>`.
    ///
    /// Binds the commit to `lease`'s ownership epoch (`HGL_BUILD/release-back.e.<repo>` with
    /// `Nats-Expected-Last-Sequence` on JetStream; atomic lease+record lock in memory) so a
    /// displaced holder's write is rejected even on an empty destination.
    fn save_record_fenced<'a>(
        &'a self,
        repo: &'a str,
        record: &'a ReleaseBackRecord,
        expected_revision: u64,
        lease: &'a ReleaseLease,
    ) -> BoxFuture<'a, Result<u64>>;

    /// Take the per-repository release lease (`HGL_LOCKS/release-back.<repo>`) and install its
    /// `HGL_BUILD` ownership epoch. Returns `Error::Bus(BusError::Held { .. })` when held.
    fn acquire_release_lease<'a>(
        &'a self,
        repo: &'a str,
        holder: &'a str,
    ) -> BoxFuture<'a, Result<ReleaseLease>>;

    fn load_bump<'a>(&'a self, repo: &'a str) -> BoxFuture<'a, Result<Option<BumpBinding>>>;

    fn load_intake<'a>(&'a self, repo: &'a str) -> BoxFuture<'a, Result<Vec<IntakeRecord>>>;
}

/// Acquire the per-repository release lease, waiting briefly when another caller holds it (§12.8).
pub async fn acquire_release_lease_waiting(
    store: &dyn ReleaseStore,
    repo: &str,
    holder: &str,
    timeout: Duration,
) -> Result<ReleaseLease> {
    let deadline = Instant::now() + timeout;
    loop {
        match store.acquire_release_lease(repo, holder).await {
            Ok(lease) => return Ok(lease),
            Err(Error::Bus(BusError::Held { .. })) if Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
            Err(e) => return Err(e),
        }
    }
}

/// Live NATS JetStream `HGL_BUILD` store implementation.
pub struct BusReleaseStore<'a> {
    bus: &'a Bus,
}

impl<'a> BusReleaseStore<'a> {
    pub fn new(bus: &'a Bus) -> Self {
        Self { bus }
    }

    /// Compare-and-set write of `HGL_BUILD/release-back.<repo>` (used by slice 4b and tests).
    pub async fn save_record(
        &self,
        repo: &str,
        record: &ReleaseBackRecord,
        expected_revision: u64,
    ) -> Result<u64> {
        record.validate()?;
        let bytes =
            serde_json::to_vec(record).map_err(|_| invalid("cannot encode release-back record"))?;
        Ok(self
            .bus
            .build_update(&record_key(repo), &bytes, expected_revision)
            .await?)
    }

    /// Take over a stale release lease and immediately install the successor's `HGL_BUILD`
    /// epoch so any in-flight record write from the displaced holder is atomically fenced.
    pub async fn take_over_release_lease(
        &self,
        repo: &str,
        holder: &str,
        stale: &str,
    ) -> Result<ReleaseLease> {
        let max_age = self.bus.locks_max_age().await?;
        let mut lease = self
            .bus
            .lock_take_over(&lease_key(repo), holder, stale)
            .await?;
        let fence = match self.bus.release_epoch_install(&mut lease, repo).await {
            Ok(f) => f,
            Err(e) => {
                let _ = lease.release().await;
                return Err(map_fence_error(e));
            }
        };
        Ok(ReleaseLease {
            inner: Some(Box::new(BusLeaseGuard::new(lease, max_age, fence))),
        })
    }

    /// Delete `HGL_BUILD/release-back.<repo>` (used by recovery drills and tests).
    pub async fn delete_record(&self, repo: &str) -> Result<()> {
        Ok(self.bus.build_del(&record_key(repo)).await?)
    }

    /// Store a FORGE-11 intake record in `HGL_BUILD` (used by tests and slice 7).
    pub async fn save_intake(&self, record: &IntakeRecord) -> Result<u64> {
        let bytes =
            serde_json::to_vec(record).map_err(|_| invalid("cannot encode intake record"))?;
        Ok(self
            .bus
            .build_put(&intake_key(&record.repo, record.public_number), &bytes)
            .await?)
    }
}

impl ReleaseStore for BusReleaseStore<'_> {
    fn load_record<'a>(
        &'a self,
        repo: &'a str,
    ) -> BoxFuture<'a, Result<Option<(ReleaseBackRecord, u64)>>> {
        Box::pin(async move {
            let key = record_key(repo);
            let Some(entry) = self.bus.build_get(&key).await? else {
                return Ok(None);
            };
            let record: ReleaseBackRecord = serde_json::from_slice(&entry.value)
                .map_err(|_| invalid(format!("invalid release-back record at {key}")))?;
            record.validate()?;
            Ok(Some((record, entry.revision)))
        })
    }

    fn save_record<'a>(
        &'a self,
        repo: &'a str,
        record: &'a ReleaseBackRecord,
        expected_revision: u64,
    ) -> BoxFuture<'a, Result<u64>> {
        Box::pin(async move {
            BusReleaseStore::save_record(self, repo, record, expected_revision).await
        })
    }

    fn save_record_fenced<'a>(
        &'a self,
        repo: &'a str,
        record: &'a ReleaseBackRecord,
        expected_revision: u64,
        lease: &'a ReleaseLease,
    ) -> BoxFuture<'a, Result<u64>> {
        Box::pin(async move {
            record.validate()?;
            lease.confirm("writing fenced release-back record").await?;
            let repo_k = repo_key(repo);
            let Some(fence) = lease.bus_fence() else {
                return Err(Error::LeaseLost(format!(
                    "release lease for {repo_k} lacks an installed hub epoch fence"
                )));
            };
            if fence.repo() != repo_k {
                return Err(Error::LeaseLost(format!(
                    "release lease epoch belongs to {}, not {repo_k}",
                    fence.repo()
                )));
            }
            let bytes = serde_json::to_vec(record)
                .map_err(|_| invalid("cannot encode release-back record"))?;
            let seq = self
                .bus
                .release_build_fenced_put(fence, &record_key(&repo_k), &bytes, expected_revision)
                .await
                .map_err(map_fence_error)?;
            lease
                .confirm("confirming fenced release-back record write")
                .await?;
            Ok(seq)
        })
    }

    fn acquire_release_lease<'a>(
        &'a self,
        repo: &'a str,
        holder: &'a str,
    ) -> BoxFuture<'a, Result<ReleaseLease>> {
        Box::pin(async move {
            let max_age = self.bus.locks_max_age().await?;
            let mut lease = self.bus.lock_acquire(&lease_key(repo), holder).await?;
            let fence = match self.bus.release_epoch_install(&mut lease, repo).await {
                Ok(f) => f,
                Err(e) => {
                    let _ = lease.release().await;
                    return Err(map_fence_error(e));
                }
            };
            Ok(ReleaseLease {
                inner: Some(Box::new(BusLeaseGuard::new(lease, max_age, fence))),
            })
        })
    }

    fn load_bump<'a>(&'a self, repo: &'a str) -> BoxFuture<'a, Result<Option<BumpBinding>>> {
        Box::pin(async move {
            let key = bump_key(repo);
            let Some(entry) = self.bus.build_get(&key).await? else {
                return Ok(None);
            };
            let bump: BumpBinding = serde_json::from_slice(&entry.value)
                .map_err(|_| invalid(format!("invalid bump record at {key}")))?;
            bump.validate()?;
            Ok(Some(bump))
        })
    }

    fn load_intake<'a>(&'a self, repo: &'a str) -> BoxFuture<'a, Result<Vec<IntakeRecord>>> {
        Box::pin(async move {
            let prefix = intake_prefix(repo);
            let keys = self.bus.build_keys(&prefix).await?;
            let mut out = Vec::new();
            for key in keys {
                let Some(entry) = self.bus.build_get(&key).await? else {
                    continue;
                };
                let rec: IntakeRecord = serde_json::from_slice(&entry.value)
                    .map_err(|_| invalid(format!("invalid intake record at {key}")))?;
                out.push(rec);
            }
            Ok(out)
        })
    }
}

/// Deterministic in-memory `ReleaseStore` for unit tests.
#[derive(Default)]
pub struct MemoryReleaseStore {
    records: Mutex<BTreeMap<String, (ReleaseBackRecord, u64)>>,
    write_counts: Mutex<BTreeMap<String, usize>>,
    leases: Arc<Mutex<BTreeMap<String, (String, u64)>>>,
    next_lease_token: AtomicU64,
    bumps: Mutex<BTreeMap<String, BumpBinding>>,
    intake: Mutex<BTreeMap<String, Vec<IntakeRecord>>>,
}

impl MemoryReleaseStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Test helper: simulate lease expiration and transfer to `new_holder` while an earlier
    /// guard is still in scope.
    pub fn transfer_lease(&self, repo: &str, new_holder: &str) {
        let token = self.next_lease_token.fetch_add(1, Ordering::SeqCst) + 1;
        self.leases
            .lock()
            .expect("lock poisoned")
            .insert(lease_key(repo), (new_holder.to_string(), token));
    }

    /// Test helper: the current holder's lease expires with no guard to release it (a
    /// successor that stopped), so the next caller can acquire it.
    pub fn expire_lease(&self, repo: &str) {
        self.leases
            .lock()
            .expect("lock poisoned")
            .remove(&lease_key(repo));
    }

    pub fn set_record(&self, repo: &str, record: ReleaseBackRecord) {
        let mut guard = self.records.lock().expect("lock poisoned");
        let next_rev = guard.get(&repo_key(repo)).map_or(1, |(_, r)| *r + 1);
        guard.insert(repo_key(repo), (record, next_rev));
    }

    pub fn write_count(&self, repo: &str) -> usize {
        self.write_counts
            .lock()
            .expect("lock poisoned")
            .get(&repo_key(repo))
            .copied()
            .unwrap_or(0)
    }

    pub fn remove_record(&self, repo: &str) {
        self.records
            .lock()
            .expect("lock poisoned")
            .remove(&repo_key(repo));
    }

    pub fn set_bump(&self, repo: &str, bump: BumpBinding) {
        self.bumps
            .lock()
            .expect("lock poisoned")
            .insert(repo_key(repo), bump);
    }

    pub fn remove_bump(&self, repo: &str) {
        self.bumps
            .lock()
            .expect("lock poisoned")
            .remove(&repo_key(repo));
    }

    pub fn add_intake(&self, record: IntakeRecord) {
        self.intake
            .lock()
            .expect("lock poisoned")
            .entry(repo_key(&record.repo))
            .or_default()
            .push(record);
    }
}

impl ReleaseStore for MemoryReleaseStore {
    fn load_record<'a>(
        &'a self,
        repo: &'a str,
    ) -> BoxFuture<'a, Result<Option<(ReleaseBackRecord, u64)>>> {
        Box::pin(async move {
            let found = self
                .records
                .lock()
                .expect("lock poisoned")
                .get(&repo_key(repo))
                .cloned();
            if let Some((ref rec, _)) = found {
                rec.validate()?;
            }
            Ok(found)
        })
    }

    fn save_record<'a>(
        &'a self,
        repo: &'a str,
        record: &'a ReleaseBackRecord,
        expected_revision: u64,
    ) -> BoxFuture<'a, Result<u64>> {
        Box::pin(async move {
            record.validate()?;
            let key = repo_key(repo);
            let mut guard = self.records.lock().expect("lock poisoned");
            let current = guard.get(&key).map_or(0, |(_, r)| *r);
            if current != expected_revision {
                return Err(Error::Bus(BusError::Conflict {
                    key: record_key(repo),
                    expected: expected_revision,
                }));
            }
            let next_rev = current + 1;
            guard.insert(key.clone(), (record.clone(), next_rev));
            drop(guard);
            *self
                .write_counts
                .lock()
                .expect("lock poisoned")
                .entry(key)
                .or_insert(0) += 1;
            Ok(next_rev)
        })
    }

    fn save_record_fenced<'a>(
        &'a self,
        repo: &'a str,
        record: &'a ReleaseBackRecord,
        expected_revision: u64,
        lease: &'a ReleaseLease,
    ) -> BoxFuture<'a, Result<u64>> {
        Box::pin(async move {
            record.validate()?;
            let id = lease.identity()?;
            let lkey = lease_key(repo);
            let rkey = repo_key(repo);
            // Atomic ownership check + record CAS under a single lock order (`leases` -> `records`).
            let leases_guard = self.leases.lock().expect("lock poisoned");
            let owns = leases_guard
                .get(&lkey)
                .is_some_and(|(h, t)| h == &id.holder && *t == id.generation);
            if !owns {
                return Err(Error::LeaseLost(format!(
                    "release lease {lkey} is no longer ours (expired or transferred); stopped before writing record"
                )));
            }
            let mut rec_guard = self.records.lock().expect("lock poisoned");
            let current = rec_guard.get(&rkey).map_or(0, |(_, r)| *r);
            if current != expected_revision {
                return Err(Error::Bus(BusError::Conflict {
                    key: record_key(repo),
                    expected: expected_revision,
                }));
            }
            let next_rev = current + 1;
            rec_guard.insert(rkey.clone(), (record.clone(), next_rev));
            drop(rec_guard);
            drop(leases_guard);
            *self
                .write_counts
                .lock()
                .expect("lock poisoned")
                .entry(rkey)
                .or_insert(0) += 1;
            Ok(next_rev)
        })
    }

    fn acquire_release_lease<'a>(
        &'a self,
        repo: &'a str,
        holder: &'a str,
    ) -> BoxFuture<'a, Result<ReleaseLease>> {
        Box::pin(async move {
            let key = lease_key(repo);
            let mut guard = self.leases.lock().expect("lock poisoned");
            if let Some((existing, _)) = guard.get(&key) {
                return Err(Error::Bus(BusError::Held {
                    name: key,
                    holder: existing.clone(),
                    since: "active".into(),
                }));
            }
            let token = self.next_lease_token.fetch_add(1, Ordering::SeqCst) + 1;
            guard.insert(key.clone(), (holder.to_string(), token));
            Ok(ReleaseLease {
                inner: Some(Box::new(MemoryLeaseGuard {
                    leases: Arc::clone(&self.leases),
                    key,
                    holder: holder.to_string(),
                    token,
                    released: AtomicBool::new(false),
                })),
            })
        })
    }

    fn load_bump<'a>(&'a self, repo: &'a str) -> BoxFuture<'a, Result<Option<BumpBinding>>> {
        Box::pin(async move {
            let found = self
                .bumps
                .lock()
                .expect("lock poisoned")
                .get(&repo_key(repo))
                .cloned();
            if let Some(ref b) = found {
                b.validate()?;
            }
            Ok(found)
        })
    }

    fn load_intake<'a>(&'a self, repo: &'a str) -> BoxFuture<'a, Result<Vec<IntakeRecord>>> {
        Box::pin(async move {
            Ok(self
                .intake
                .lock()
                .expect("lock poisoned")
                .get(&repo_key(repo))
                .cloned()
                .unwrap_or_default())
        })
    }
}
