//! Hub store access for release-back records (`HGL_BUILD/release-back.<repo>`),
//! version bump bindings (`HGL_BUILD/bump.<repo>`), and intake records (FORGE-11).
//!
//! Ownership acquisition and takeover use a serialized fence-before-transfer protocol:
//! 1. Acquire short-lived `HGL_LOCKS/release-back-claim.<repo>` to serialize claimants.
//! 2. Fence fork Git `refs/release/epoch` (when a fork endpoint is provided).
//! 3. Fence `HGL_BUILD/release-back-epoch.<repo>` via `Nats-Expected-Last-Sequence`.
//! 4. Commit ownership on `HGL_LOCKS/release-back.<repo>` (`lock_acquire` or `lock_take_over`)
//!    only AFTER both committing destinations are already fenced.

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use hgl_ai_bus::{
    Bus, BusError, Lease, ReleaseBackFence, release_back_claim_key, release_back_epoch_key,
    release_back_lease_key,
};
use hgl_ai_proto::repo_key;
use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use super::ReleaseBackRecord;
use super::git::{GitEndpoint, ReleaseWorkspace};
use super::port::BoxFuture;
use super::version::VersionRecord;
use crate::{Error, Result, invalid};

const MIN_LEASE_REFRESH: Duration = Duration::from_millis(25);
const MAX_LEASE_REFRESH: Duration = Duration::from_secs(60);

/// A transfer owns the lease only after both epoch reads succeed. On a
/// mismatch or a read error, give up this generation before returning.
pub(super) async fn verified_transfer(
    lease: Lease,
    verify: impl Future<Output = Result<()>>,
) -> Result<Lease> {
    if let Err(error) = verify.await {
        let _ = lease.release().await;
        return Err(error);
    }
    Ok(lease)
}

fn map_fence_error(err: BusError) -> Error {
    match err {
        BusError::LeaseLost { name } => Error::LeaseLost(format!(
            "release lease {name} is no longer ours (fenced by a newer ownership epoch)"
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
    release_back_lease_key(repo)
}

/// `HGL_LOCKS/release-back-claim.<repo>` short-lived fencing transition lock.
pub fn claim_key(repo: &str) -> String {
    release_back_claim_key(repo)
}

/// `HGL_BUILD/release-back-epoch.<repo>` per-repository durable release epoch key
/// (disjoint from `HGL_BUILD/release-back.<repo>` for every valid repository name).
pub fn epoch_key(repo: &str) -> String {
    release_back_epoch_key(repo)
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

/// Projection of a journalled forge identity for release-back. URLs, including
/// any local fixture paths, stay out of this record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitPin {
    #[serde(default)]
    git_digest: String,
}

pub(crate) fn git_digest(url: &str) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(url.as_bytes()))
}

/// Fields of `HGL_BUILD/bump.<repo>` relevant to FORGE-17 commit binding.
///
/// Extra fields written by `bump::execute::Record` are ignored so this reader stays
/// compatible with both current and slice 4c bump journals.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BumpBinding {
    /// Saved before delegating the landing. Until M is verified, release-back
    /// cannot distinguish a newly merged version from ordinary fork main.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<GitPin>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub public_target: Option<GitPin>,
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
    /// The watcher can read the owner's bump journal but cannot change it.
    /// Verify closure against this snapshot on every pass so reopening the
    /// same PR restores the reservation without losing the planned head.
    pub(super) async fn closed_unmerged(
        &self,
        fork: &dyn super::ReleaseForgePort,
        repo: &str,
    ) -> Result<bool> {
        if self.done || self.superseded || self.landed.is_some() {
            return Ok(false);
        }
        let (Some(number), Some(name), Some(base), Some(head)) =
            (self.pr, &self.name, &self.base, &self.head)
        else {
            return Ok(false);
        };
        let branch = format!("release-bump/{name}/{}/{base}", self.next);
        fork.closed_version_pull(repo, number, &branch, head).await
    }

    pub(super) fn check_git(&self, fork: &GitEndpoint, public: &GitEndpoint) -> Result<()> {
        if !self.done
            && !self.superseded
            && let Some(pin) = &self.public_target
            && (pin.git_digest != git_digest(&public.url)
                || self
                    .target
                    .as_ref()
                    .is_none_or(|t| t.git_digest != git_digest(&fork.url)))
        {
            return Err(invalid(
                "release Git destinations differ from the recorded bump",
            ));
        }
        Ok(())
    }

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

/// Stable ownership epoch carried by a [`ReleaseLease`] into both `HGL_BUILD` and
/// fork Git epoch fencing (`refs/release/epoch`). Unchanged across lease refreshes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseIdentity {
    pub holder: String,
    pub epoch: u64,
    pub locks: String,
    #[serde(default)]
    pub claim_generation: u64,
}

/// Held per-repository release lease (§12.6, §12.8).
///
/// Refreshed in the background while held so long Git reads cannot outlive the lock bucket's
/// `max_age`, and bound to pre-installed `HGL_BUILD` and fork Git epochs so displaced writers
/// cannot commit to either destination once ownership transfers.
pub struct ReleaseLease {
    inner: Option<Box<dyn ReleaseLeaseGuard>>,
}

trait ReleaseLeaseGuard: Send + Sync {
    fn identity(&self) -> LeaseIdentity;
    fn bus_fence(&self) -> Option<&ReleaseBackFence>;
    fn fork_epoch(&self) -> Option<String>;
    fn set_fork_epoch(&self, sha: String);
    fn confirm<'a>(&'a self, step: &'a str) -> BoxFuture<'a, Result<()>>;
    fn release_boxed(self: Box<Self>) -> BoxFuture<'static, Result<()>>;
}

impl ReleaseLease {
    /// Ownership identity (`holder`, `epoch`, `locks`) of this lease.
    pub fn identity(&self) -> Result<LeaseIdentity> {
        let Some(guard) = self.inner.as_ref() else {
            return Err(Error::LeaseLost("release lease already released".into()));
        };
        Ok(guard.identity())
    }

    /// Underlying `HGL_BUILD` epoch fence when backed by a live NATS JetStream bus.
    pub fn bus_fence(&self) -> Option<&ReleaseBackFence> {
        self.inner.as_ref().and_then(|g| g.bus_fence())
    }

    /// Pre-installed fork `refs/release/epoch` commit SHA when acquired with a fork endpoint.
    pub fn fork_epoch(&self) -> Option<String> {
        self.inner.as_ref().and_then(|g| g.fork_epoch())
    }

    /// Update the tracked fork `refs/release/epoch` commit SHA after an atomic fenced push.
    pub fn set_fork_epoch(&self, sha: String) {
        if let Some(guard) = self.inner.as_ref() {
            guard.set_fork_epoch(sha);
        }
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
    fence: ReleaseBackFence,
    fork_epoch: Mutex<Option<String>>,
    stop: Option<oneshot::Sender<()>>,
    task: Option<JoinHandle<()>>,
}

impl BusLeaseGuard {
    fn new(
        lease: Lease,
        max_age: Duration,
        fence: ReleaseBackFence,
        fork_epoch: Option<String>,
    ) -> Self {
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
            fork_epoch: Mutex::new(fork_epoch),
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
            epoch: self.fence.epoch_number(),
            locks: self.fence.locks().to_string(),
            claim_generation: self.fence.claim_generation(),
        }
    }

    fn bus_fence(&self) -> Option<&ReleaseBackFence> {
        Some(&self.fence)
    }

    fn fork_epoch(&self) -> Option<String> {
        self.fork_epoch.lock().ok().and_then(|g| g.clone())
    }

    fn set_fork_epoch(&self, sha: String) {
        if let Ok(mut guard) = self.fork_epoch.lock() {
            *guard = Some(sha);
        }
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
    lease_clock: Arc<VirtualLeaseClock>,
    key: String,
    holder: String,
    token: u64,
    locks_id: String,
    fork_epoch: Mutex<Option<String>>,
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
        {
            if let Ok(mut guard) = self.leases.lock()
                && guard
                    .get(&self.key)
                    .is_some_and(|(h, t)| h == &self.holder && *t == self.token)
            {
                guard.remove(&self.key);
            }
        }
        self.lease_clock.notify();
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
            epoch: self.token,
            locks: self.locks_id.clone(),
            claim_generation: self.token,
        }
    }

    fn bus_fence(&self) -> Option<&ReleaseBackFence> {
        None
    }

    fn fork_epoch(&self) -> Option<String> {
        self.fork_epoch.lock().ok().and_then(|g| g.clone())
    }

    fn set_fork_epoch(&self, sha: String) {
        if let Ok(mut guard) = self.fork_epoch.lock() {
            *guard = Some(sha);
        }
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
    /// Binds the commit to `lease`'s ownership epoch (`HGL_BUILD/release-back-epoch.<repo>` with
    /// `Nats-Expected-Last-Sequence` on JetStream; atomic lease+record lock in memory) so a
    /// displaced holder's write is rejected even on an empty or matching-revision destination.
    fn save_record_fenced<'a>(
        &'a self,
        repo: &'a str,
        record: &'a ReleaseBackRecord,
        expected_revision: u64,
        lease: &'a ReleaseLease,
    ) -> BoxFuture<'a, Result<u64>>;

    /// Fence committing destinations (fork `refs/release/epoch` when `fork_ep` is `Some`,
    /// followed by `HGL_BUILD/release-back-epoch.<repo>`) BEFORE taking `HGL_LOCKS/release-back.<repo>`.
    /// Returns `Error::Bus(BusError::Held { .. })` when held by another caller.
    fn acquire_release_lease<'a>(
        &'a self,
        repo: &'a str,
        holder: &'a str,
        fork_ep: Option<&'a GitEndpoint>,
    ) -> BoxFuture<'a, Result<ReleaseLease>>;

    fn load_bump<'a>(&'a self, repo: &'a str) -> BoxFuture<'a, Result<Option<BumpBinding>>>;

    fn load_intake<'a>(&'a self, repo: &'a str) -> BoxFuture<'a, Result<Vec<IntakeRecord>>>;

    /// Virtual lease clock when the store uses virtual lease time instead of wall-clock sleeps.
    #[doc(hidden)]
    fn lease_clock(&self) -> Option<&VirtualLeaseClock> {
        None
    }

    /// `HGL_BUILD/bump.<repo>` as FORGE-17's version record, with its revision (#837).
    fn load_version<'a>(
        &'a self,
        _repo: &'a str,
    ) -> BoxFuture<'a, Result<Option<(VersionRecord, u64)>>> {
        Box::pin(async { Err(Error::Unsupported("version records".into())) })
    }

    /// For release-lease decisions, require the ownership epoch and bump revision
    /// to match atomically at commit, even if promotion left the bump unchanged.
    fn save_version_fenced<'a>(
        &'a self,
        _repo: &'a str,
        _record: &'a VersionRecord,
        _expected_revision: u64,
        _lease: &'a ReleaseLease,
    ) -> BoxFuture<'a, Result<u64>> {
        Box::pin(async { Err(Error::Unsupported("fenced version records".into())) })
    }

    /// Compare-and-set write of `HGL_BUILD/bump.<repo>`; fields it does not name are kept.
    fn save_version<'a>(
        &'a self,
        _repo: &'a str,
        _record: &'a VersionRecord,
        _expected_revision: u64,
    ) -> BoxFuture<'a, Result<u64>> {
        Box::pin(async { Err(Error::Unsupported("version records".into())) })
    }
}

/// Virtual lease clock for deterministic `acquire_release_lease_waiting` in `MemoryReleaseStore`.
///
/// Advances only on explicit `advance` calls rather than wall-clock time, so in-memory lease
/// contention waits on active holders running real `git` subprocesses never spuriously time out
/// under host load (hgl-ai#1281).
#[derive(Default)]
pub struct VirtualLeaseClock {
    now: Mutex<Duration>,
    changed: tokio::sync::Notify,
}

impl VirtualLeaseClock {
    pub fn now(&self) -> Duration {
        *self.now.lock().expect("lock poisoned")
    }

    pub fn advance(&self, delta: Duration) {
        {
            let mut guard = self.now.lock().expect("lock poisoned");
            *guard = guard.saturating_add(delta);
        }
        self.changed.notify_waiters();
    }

    fn notify(&self) {
        self.changed.notify_waiters();
    }

    fn notified(&self) -> tokio::sync::futures::Notified<'_> {
        self.changed.notified()
    }
}

/// Acquire the per-repository release lease, waiting briefly when another caller holds it (§12.8).
pub async fn acquire_release_lease_waiting(
    store: &dyn ReleaseStore,
    repo: &str,
    holder: &str,
    fork_ep: Option<&GitEndpoint>,
    timeout: Duration,
) -> Result<ReleaseLease> {
    if let Some(clock) = store.lease_clock() {
        let deadline = clock.now().saturating_add(timeout);
        loop {
            let notified = clock.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            match store.acquire_release_lease(repo, holder, fork_ep).await {
                Ok(lease) => return Ok(lease),
                Err(err @ Error::Bus(BusError::Held { .. })) if clock.now() < deadline => {
                    drop(err);
                    notified.await;
                }
                Err(e) => return Err(e),
            }
        }
    }
    let deadline = Instant::now() + timeout;
    loop {
        match store.acquire_release_lease(repo, holder, fork_ep).await {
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

    async fn put_fenced(
        &self,
        repo: &str,
        key: &str,
        bytes: &[u8],
        expected_revision: u64,
        lease: &ReleaseLease,
    ) -> Result<u64> {
        lease.confirm("writing fenced release-back record").await?;
        let repo_k = repo_key(repo);
        let fence = lease
            .bus_fence()
            .filter(|f| f.repo() == repo_k)
            .ok_or_else(|| {
                Error::LeaseLost(format!(
                    "release lease for {repo_k} lacks a matching hub epoch fence"
                ))
            })?;
        let seq = self
            .bus
            .release_back_build_fenced_put(fence, key, bytes, expected_revision)
            .await
            .map_err(map_fence_error)?;
        lease
            .confirm("confirming fenced release-back record write")
            .await?;
        Ok(seq)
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

    /// Take over a stale release lease using the fence-before-transfer protocol:
    /// fences fork `refs/release/epoch` (when `fork_ep` is provided) AND
    /// `HGL_BUILD/release-back-epoch.<repo>` BEFORE committing ownership transfer on
    /// `HGL_LOCKS/release-back.<repo>`.
    ///
    /// Once a repository has a fork-bound lease, every successor MUST pass the bound fork
    /// endpoint (`None` or a different fork URL is rejected before mutating `HGL_BUILD` or
    /// `HGL_LOCKS`).
    pub async fn take_over_release_lease(
        &self,
        repo: &str,
        holder: &str,
        stale: &str,
        fork_ep: Option<&GitEndpoint>,
    ) -> Result<ReleaseLease> {
        self.claim_release_lease_fenced(
            repo,
            holder,
            Some(stale),
            fork_ep,
            || async {},
            || async {},
            || async {},
        )
        .await
    }

    /// Testable takeover variant with async hooks after fork fencing and after `HGL_BUILD`
    /// fencing (both running BEFORE `HGL_LOCKS` transfers) so tests can verify ordering.
    #[doc(hidden)]
    pub async fn take_over_release_lease_with_hooks<F1, Fut1, F2, Fut2>(
        &self,
        repo: &str,
        holder: &str,
        stale: &str,
        fork_ep: Option<&GitEndpoint>,
        after_fork_fence: F1,
        after_build_fence: F2,
    ) -> Result<ReleaseLease>
    where
        F1: FnMut() -> Fut1,
        Fut1: Future<Output = ()>,
        F2: FnMut() -> Fut2,
        Fut2: Future<Output = ()>,
    {
        self.claim_release_lease_fenced(
            repo,
            holder,
            Some(stale),
            fork_ep,
            || async {},
            after_fork_fence,
            after_build_fence,
        )
        .await
    }

    /// Testable takeover variant with a hook immediately before each fork-epoch Git push so
    /// tests can pause a pending fork-epoch push past the claim TTL while a successor completes
    /// takeover on the same fork endpoint.
    #[doc(hidden)]
    pub async fn take_over_release_lease_with_push_hook<F0, Fut0>(
        &self,
        repo: &str,
        holder: &str,
        stale: &str,
        fork_ep: Option<&GitEndpoint>,
        before_fork_push: F0,
    ) -> Result<ReleaseLease>
    where
        F0: FnMut() -> Fut0,
        Fut0: Future<Output = ()>,
    {
        self.claim_release_lease_fenced(
            repo,
            holder,
            Some(stale),
            fork_ep,
            before_fork_push,
            || async {},
            || async {},
        )
        .await
    }

    /// Serialized fence-before-transfer acquisition/takeover:
    /// 1. Pre-check `HGL_LOCKS/release-back.<repo>` eligibility and bound fork without mutating
    ///    any epoch.
    /// 2. Acquire short-lived `HGL_LOCKS/release-back-claim.<repo>` (`claim_gen = claim.generation()`).
    /// 3. Fence fork `refs/release/epoch` bound to `claim_gen` (if `fork_ep` is `Some`), refusing
    ///    retries against an expired claim or a successor's claim generation.
    /// 4. Fence `HGL_BUILD/release-back-epoch.<repo>` bound to `&mut claim` and `fork_url`.
    /// 5. Confirm `claim` is still held, then commit `HGL_LOCKS/release-back.<repo>` LAST.
    /// 6. Post-verify both epochs still match before releasing the transition claim lock.
    #[allow(clippy::too_many_arguments)]
    async fn claim_release_lease_fenced<F0, Fut0, F1, Fut1, F2, Fut2>(
        &self,
        repo: &str,
        holder: &str,
        expected_stale: Option<&str>,
        fork_ep: Option<&GitEndpoint>,
        mut before_fork_push: F0,
        mut after_fork_fence: F1,
        mut after_build_fence: F2,
    ) -> Result<ReleaseLease>
    where
        F0: FnMut() -> Fut0,
        Fut0: Future<Output = ()>,
        F1: FnMut() -> Fut1,
        Fut1: Future<Output = ()>,
        F2: FnMut() -> Fut2,
        Fut2: Future<Output = ()>,
    {
        let repo_k = repo_key(repo);
        let lkey = lease_key(&repo_k);
        let ckey = claim_key(&repo_k);
        let supplied_fork = fork_ep
            .map(|ep| super::canonical_fork_identity(&ep.url))
            .transpose()?;

        // Fast eligibility & fork-binding check before touching the claim lock or any epoch.
        if let Some(held) = self.bus.lock_get(&lkey).await?
            && expected_stale != Some(held.holder.as_str())
        {
            return Err(Error::Bus(BusError::Held {
                name: lkey,
                holder: held.holder,
                since: held.acquired_at,
            }));
        }
        if let Some(existing_epoch) = self.bus.release_back_epoch_current(&repo_k).await?
            && let Some(bound) = existing_epoch.fork_url.as_deref()
            && supplied_fork.as_deref() != Some(bound)
        {
            return Err(invalid(format!(
                "FORGE-16: release lease for {repo_k} is bound to a fork endpoint; successor must fence the matching bound fork"
            )));
        }

        let max_age = self.bus.locks_max_age().await?;
        let claim = tokio::sync::Mutex::new(self.bus.lock_acquire(&ckey, holder).await?);

        let result = async {
            let (locks_id, claim_gen) = {
                let guard = claim.lock().await;
                (guard.identity().to_string(), guard.generation())
            };

            for _ in 0..4 {
                {
                    let mut guard = claim.lock().await;
                    guard.refresh().await.map_err(map_fence_error)?;
                }
                if let Some(held) = self.bus.lock_get(&lkey).await?
                    && expected_stale != Some(held.holder.as_str())
                {
                    return Err(Error::Bus(BusError::Held {
                        name: lkey.clone(),
                        holder: held.holder,
                        since: held.acquired_at,
                    }));
                }

                let existing_epoch = self.bus.release_back_epoch_current(&repo_k).await?;
                if let Some(ref prev) = existing_epoch {
                    if prev.locks == locks_id && prev.claim_generation >= claim_gen {
                        return Err(Error::LeaseLost(format!(
                            "release lease {lkey} transition claim {claim_gen} superseded by claim {}",
                            prev.claim_generation
                        )));
                    }
                    if let Some(bound) = prev.fork_url.as_deref()
                        && supplied_fork.as_deref() != Some(bound)
                    {
                        return Err(invalid(format!(
                            "FORGE-16: release lease for {repo_k} is bound to a fork endpoint; successor must fence the matching bound fork"
                        )));
                    }
                }
                let current_build_epoch = existing_epoch.as_ref().map_or(0, |e| e.epoch);
                let mut min_epoch = current_build_epoch.saturating_add(1);

                // Step 1: Fence fork Git `refs/release/epoch` FIRST, bound to `claim_gen` and
                // confirming `&claim` before every push attempt while `HGL_LOCKS` still belongs
                // to the previous holder (or is free).
                let mut ws_opt = None;
                let mut fork_epoch_sha = None;
                let mut fork_epoch_num = 0u64;
                if let Some(ep) = fork_ep {
                    let ws = ReleaseWorkspace::new().await?;
                    let (sha, num) = ws
                        .advance_fork_epoch_with_hook(
                            ep,
                            holder,
                            &locks_id,
                            claim_gen,
                            min_epoch,
                            || async {
                                let mut guard = claim.lock().await;
                                guard.refresh().await.map_err(map_fence_error)
                            },
                            &mut before_fork_push,
                        )
                        .await?;
                    min_epoch = min_epoch.max(num);
                    fork_epoch_sha = Some(sha);
                    fork_epoch_num = num;
                    ws_opt = Some(ws);
                    after_fork_fence().await;
                }

                // Step 2: Fence `HGL_BUILD/release-back-epoch.<repo>` SECOND under `&mut claim`
                // while `HGL_LOCKS` STILL has not transferred.
                let fence = {
                    let mut guard = claim.lock().await;
                    self.bus
                        .release_back_epoch_advance(
                            &mut guard,
                            &repo_k,
                            holder,
                            min_epoch,
                            expected_stale,
                            supplied_fork.as_deref(),
                        )
                        .await
                        .map_err(map_fence_error)?
                };

                // Keep fork Git epoch number >= `HGL_BUILD` epoch if `HGL_BUILD` jumped ahead.
                if let (Some(ep), Some(ws)) = (fork_ep, ws_opt.as_ref())
                    && fence.epoch_number() > fork_epoch_num
                {
                    let (sha, num) = ws
                        .advance_fork_epoch(
                            ep,
                            holder,
                            &locks_id,
                            claim_gen,
                            fence.epoch_number(),
                            || async {
                                let mut guard = claim.lock().await;
                                guard.refresh().await.map_err(map_fence_error)
                            },
                        )
                        .await?;
                    fork_epoch_sha = Some(sha);
                    fork_epoch_num = num;
                }
                if fork_ep.is_some() && fork_epoch_num > fence.epoch_number() {
                    continue;
                }
                after_build_fence().await;

                // Confirm transition claim is still ours right before committing ownership.
                {
                    let mut guard = claim.lock().await;
                    guard.refresh().await.map_err(map_fence_error)?;
                }

                // Step 3: Commit ownership transfer on `HGL_LOCKS/release-back.<repo>` LAST,
                // only after BOTH committing destinations are already fenced.
                let lease = match expected_stale {
                    Some(stale) => self.bus.lock_take_over(&lkey, holder, stale).await?,
                    None => self.bus.lock_acquire(&lkey, holder).await?,
                };

                // Post-verify no concurrent contender advanced either epoch while Step 3 ran.
                let lease = verified_transfer(lease, async {
                    let build_ok = self.bus.release_back_epoch_matches(&fence).await?;
                    let fork_ok = match (fork_ep, ws_opt.as_ref(), fork_epoch_sha.as_deref()) {
                        (Some(ep), Some(ws), Some(expected_sha)) => ws
                            .read_fork_epoch(ep)
                            .await?
                            .is_some_and(|(cur_sha, _)| cur_sha == expected_sha),
                        _ => true,
                    };
                    if !build_ok || !fork_ok {
                        return Err(Error::LeaseLost(format!(
                            "release lease {lkey} epoch moved concurrently during ownership transfer"
                        )));
                    }
                    Ok(())
                })
                .await?;

                return Ok(ReleaseLease {
                    inner: Some(Box::new(BusLeaseGuard::new(
                        lease,
                        max_age,
                        fence,
                        fork_epoch_sha,
                    ))),
                });
            }
            Err(Error::LeaseLost(format!(
                "release lease {lkey} contended concurrently while fencing ownership epoch"
            )))
        }
        .await;

        let _ = claim.into_inner().release().await;
        result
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
            let bytes = serde_json::to_vec(record)
                .map_err(|_| invalid("cannot encode release-back record"))?;
            self.put_fenced(repo, &record_key(repo), &bytes, expected_revision, lease)
                .await
        })
    }

    fn save_version_fenced<'a>(
        &'a self,
        repo: &'a str,
        record: &'a VersionRecord,
        expected_revision: u64,
        lease: &'a ReleaseLease,
    ) -> BoxFuture<'a, Result<u64>> {
        Box::pin(async move {
            record.validate()?;
            let bytes = serde_json::to_vec(record)
                .map_err(|_| invalid("cannot encode the version record"))?;
            self.put_fenced(repo, &bump_key(repo), &bytes, expected_revision, lease)
                .await
        })
    }

    fn acquire_release_lease<'a>(
        &'a self,
        repo: &'a str,
        holder: &'a str,
        fork_ep: Option<&'a GitEndpoint>,
    ) -> BoxFuture<'a, Result<ReleaseLease>> {
        Box::pin(async move {
            self.claim_release_lease_fenced(
                repo,
                holder,
                None,
                fork_ep,
                || async {},
                || async {},
                || async {},
            )
            .await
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

    fn load_version<'a>(
        &'a self,
        repo: &'a str,
    ) -> BoxFuture<'a, Result<Option<(VersionRecord, u64)>>> {
        Box::pin(async move {
            let key = bump_key(repo);
            let Some(entry) = self.bus.build_get(&key).await? else {
                return Ok(None);
            };
            let rec: VersionRecord = serde_json::from_slice(&entry.value)
                .map_err(|_| invalid(format!("invalid version record at {key}")))?;
            rec.validate()?;
            Ok(Some((rec, entry.revision)))
        })
    }

    fn save_version<'a>(
        &'a self,
        repo: &'a str,
        record: &'a VersionRecord,
        expected_revision: u64,
    ) -> BoxFuture<'a, Result<u64>> {
        Box::pin(async move {
            record.validate()?;
            let bytes = serde_json::to_vec(record)
                .map_err(|_| invalid("cannot encode the version record"))?;
            Ok(self
                .bus
                .build_update(&bump_key(repo), &bytes, expected_revision)
                .await?)
        })
    }
}

static NEXT_MEMORY_STORE_ID: AtomicU64 = AtomicU64::new(1);

/// Deterministic in-memory `ReleaseStore` for unit tests.
pub struct MemoryReleaseStore {
    locks_id: String,
    records: Mutex<BTreeMap<String, (ReleaseBackRecord, u64)>>,
    write_counts: Mutex<BTreeMap<String, usize>>,
    leases: Arc<Mutex<BTreeMap<String, (String, u64)>>>,
    lease_clock: Arc<VirtualLeaseClock>,
    bound_forks: Mutex<BTreeMap<String, String>>,
    claim_mu: tokio::sync::Mutex<()>,
    next_lease_token: AtomicU64,
    /// `bump.<repo>` as stored JSON with its revision, so FORGE-17's fields survive.
    bumps: Mutex<BTreeMap<String, (serde_json::Value, u64)>>,
    intake: Mutex<BTreeMap<String, Vec<IntakeRecord>>>,
}

impl Default for MemoryReleaseStore {
    fn default() -> Self {
        let id = NEXT_MEMORY_STORE_ID.fetch_add(1, Ordering::Relaxed);
        Self {
            locks_id: format!("memory-{id}"),
            records: Mutex::default(),
            write_counts: Mutex::default(),
            leases: Arc::default(),
            lease_clock: Arc::default(),
            bound_forks: Mutex::default(),
            claim_mu: tokio::sync::Mutex::new(()),
            next_lease_token: AtomicU64::new(0),
            bumps: Mutex::default(),
            intake: Mutex::default(),
        }
    }
}

impl MemoryReleaseStore {
    pub fn new() -> Self {
        Self::default()
    }

    fn check_and_record_bound_fork(&self, repo: &str, fork_ep: Option<&GitEndpoint>) -> Result<()> {
        let rkey = repo_key(repo);
        let supplied = fork_ep
            .map(|ep| super::canonical_fork_identity(&ep.url))
            .transpose()?;
        let mut guard = self.bound_forks.lock().expect("lock poisoned");
        if let Some(bound) = guard.get(&rkey) {
            if supplied.as_deref() != Some(bound.as_str()) {
                return Err(invalid(format!(
                    "FORGE-16: release lease for {rkey} is bound to a fork endpoint; successor must fence the matching bound fork"
                )));
            }
        } else if let Some(url) = supplied {
            guard.insert(rkey, url);
        }
        Ok(())
    }

    /// Advance the virtual lease clock used by `acquire_release_lease_waiting`.
    pub fn advance_lease_time(&self, delta: Duration) {
        self.lease_clock.advance(delta);
    }

    /// Test helper: simulate lease expiration and transfer to `new_holder` while an earlier
    /// guard is still in scope.
    pub fn transfer_lease(&self, repo: &str, new_holder: &str) {
        let token = self.next_lease_token.fetch_add(1, Ordering::SeqCst) + 1;
        {
            self.leases
                .lock()
                .expect("lock poisoned")
                .insert(lease_key(repo), (new_holder.to_string(), token));
        }
        self.lease_clock.notify();
    }

    /// Test helper: the current holder's lease expires with no guard to release it (a
    /// successor that stopped), so the next caller can acquire it.
    pub fn expire_lease(&self, repo: &str) {
        {
            self.leases
                .lock()
                .expect("lock poisoned")
                .remove(&lease_key(repo));
        }
        self.lease_clock.notify();
    }

    /// Take over an in-memory lease using the same fence-before-transfer order as
    /// `BusReleaseStore::take_over_release_lease` (fencing `fork_ep` BEFORE mutating `leases`).
    pub async fn take_over_release_lease(
        &self,
        repo: &str,
        holder: &str,
        stale: &str,
        fork_ep: Option<&GitEndpoint>,
    ) -> Result<ReleaseLease> {
        let _claim = self.claim_mu.lock().await;
        let key = lease_key(repo);
        if let Some((existing, _)) = self
            .leases
            .lock()
            .expect("lock poisoned")
            .get(&key)
            .cloned()
            && existing != stale
        {
            return Err(Error::Bus(BusError::Held {
                name: key,
                holder: existing,
                since: "active".into(),
            }));
        }
        self.check_and_record_bound_fork(repo, fork_ep)?;
        let next_epoch = self.next_lease_token.fetch_add(1, Ordering::SeqCst) + 1;
        let fork_epoch = if let Some(ep) = fork_ep {
            let ws = ReleaseWorkspace::new().await?;
            let (sha, _) = ws
                .advance_fork_epoch(
                    ep,
                    holder,
                    &self.locks_id,
                    next_epoch,
                    next_epoch,
                    || async { Ok(()) },
                )
                .await?;
            Some(sha)
        } else {
            None
        };
        {
            self.leases
                .lock()
                .expect("lock poisoned")
                .insert(key.clone(), (holder.to_string(), next_epoch));
        }
        self.lease_clock.notify();
        Ok(ReleaseLease {
            inner: Some(Box::new(MemoryLeaseGuard {
                leases: Arc::clone(&self.leases),
                lease_clock: Arc::clone(&self.lease_clock),
                key,
                holder: holder.to_string(),
                token: next_epoch,
                locks_id: self.locks_id.clone(),
                fork_epoch: Mutex::new(fork_epoch),
                released: AtomicBool::new(false),
            })),
        })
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
        let value = serde_json::to_value(bump).expect("bump binding encodes");
        let mut bumps = self.bumps.lock().expect("lock poisoned");
        let rev = bumps.get(&repo_key(repo)).map_or(0, |(_, r)| *r) + 1;
        bumps.insert(repo_key(repo), (value, rev));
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
    fn lease_clock(&self) -> Option<&VirtualLeaseClock> {
        Some(&self.lease_clock)
    }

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
                .is_some_and(|(h, t)| h == &id.holder && *t == id.epoch);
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
        fork_ep: Option<&'a GitEndpoint>,
    ) -> BoxFuture<'a, Result<ReleaseLease>> {
        Box::pin(async move {
            let _claim = self.claim_mu.lock().await;
            let key = lease_key(repo);
            if let Some((existing, _)) = self
                .leases
                .lock()
                .expect("lock poisoned")
                .get(&key)
                .cloned()
            {
                return Err(Error::Bus(BusError::Held {
                    name: key,
                    holder: existing,
                    since: "active".into(),
                }));
            }
            self.check_and_record_bound_fork(repo, fork_ep)?;
            let token = self.next_lease_token.fetch_add(1, Ordering::SeqCst) + 1;
            let fork_epoch = if let Some(ep) = fork_ep {
                let ws = ReleaseWorkspace::new().await?;
                let (sha, _) = ws
                    .advance_fork_epoch(ep, holder, &self.locks_id, token, token, || async {
                        Ok(())
                    })
                    .await?;
                Some(sha)
            } else {
                None
            };
            self.leases
                .lock()
                .expect("lock poisoned")
                .insert(key.clone(), (holder.to_string(), token));
            Ok(ReleaseLease {
                inner: Some(Box::new(MemoryLeaseGuard {
                    leases: Arc::clone(&self.leases),
                    lease_clock: Arc::clone(&self.lease_clock),
                    key,
                    holder: holder.to_string(),
                    token,
                    locks_id: self.locks_id.clone(),
                    fork_epoch: Mutex::new(fork_epoch),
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
            let Some((value, _)) = found else {
                return Ok(None);
            };
            let bump: BumpBinding =
                serde_json::from_value(value).map_err(|_| invalid("invalid bump record"))?;
            bump.validate()?;
            Ok(Some(bump))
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

    fn load_version<'a>(
        &'a self,
        repo: &'a str,
    ) -> BoxFuture<'a, Result<Option<(VersionRecord, u64)>>> {
        Box::pin(async move {
            let found = self
                .bumps
                .lock()
                .expect("lock poisoned")
                .get(&repo_key(repo))
                .cloned();
            let Some((value, rev)) = found else {
                return Ok(None);
            };
            let rec: VersionRecord =
                serde_json::from_value(value).map_err(|_| invalid("invalid version record"))?;
            rec.validate()?;
            Ok(Some((rec, rev)))
        })
    }

    fn save_version<'a>(
        &'a self,
        repo: &'a str,
        record: &'a VersionRecord,
        expected_revision: u64,
    ) -> BoxFuture<'a, Result<u64>> {
        Box::pin(async move { self.write_version(repo, record, expected_revision) })
    }

    fn save_version_fenced<'a>(
        &'a self,
        repo: &'a str,
        record: &'a VersionRecord,
        expected_revision: u64,
        lease: &'a ReleaseLease,
    ) -> BoxFuture<'a, Result<u64>> {
        Box::pin(async move {
            let id = lease.identity()?;
            let leases = self.leases.lock().expect("lock poisoned");
            if id.locks != self.locks_id
                || !leases
                    .get(&lease_key(repo))
                    .is_some_and(|(h, t)| h == &id.holder && *t == id.epoch)
            {
                return Err(Error::LeaseLost(
                    "version write lost its release lease".into(),
                ));
            }
            // Keep ownership locked until the bump revision has been compared and advanced.
            let result = self.write_version(repo, record, expected_revision);
            drop(leases);
            result
        })
    }
}

impl MemoryReleaseStore {
    fn write_version(
        &self,
        repo: &str,
        record: &VersionRecord,
        expected_revision: u64,
    ) -> Result<u64> {
        record.validate()?;
        let value = serde_json::to_value(record)
            .map_err(|_| invalid("cannot encode the version record"))?;
        let mut bumps = self.bumps.lock().expect("lock poisoned");
        let current = bumps.get(&repo_key(repo)).map_or(0, |(_, r)| *r);
        if current != expected_revision {
            return Err(Error::Bus(BusError::Conflict {
                key: bump_key(repo),
                expected: expected_revision,
            }));
        }
        bumps.insert(repo_key(repo), (value, current + 1));
        Ok(current + 1)
    }
}
