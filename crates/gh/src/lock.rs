//! The landing lock: one landing (or release watch) per repository at a time, on any host.
//! A lease on the hub, `HGL_LOCKS/lock.land.<repo>` (docs/protocol.md §3, §8): taken by
//! create-if-absent, refreshed every [`REFRESH`] while held, released when the work is done.
//! A holder that dies stops refreshing, and the lease expires after the bucket's `max_age`.
//! Before each step the lock protects (the merge, `landed.log`, `main`) the holder confirms
//! the lease is still its own ([`LandLock::confirm`]) and stops when it is not.
//!
//! A landing lock is also the landing record's fence (hgl-ai#123, the fencing design,
//! section 1): once the lease is ours, `HGL_STATE/landing.<repo>.e` (the epoch) is written,
//! and the sequence of that write is the holder's token. Every write of a record under
//! `landing.<repo>.` asserts the token ([`LandLock::record_write`]) and takes the next one
//! from its answer. A later holder's epoch moves the sequence, so every write of a former
//! holder is refused by the store. The epoch itself is installed in lease order: it carries
//! the lease's generation (the revision that created it in `HGL_LOCKS`) and the identity of
//! that bucket (its creation time), and is replaced only by a compare-and-set at the
//! revision read, after the lease is confirmed ours in that same bucket; so a delayed former
//! holder cannot install its epoch over a later holder's, nor take the lease back in a
//! bucket made again whose revisions repeat. A record write is made only while `HGL_LOCKS`
//! is still the bucket the lease was taken in: a fresh store's sequences may repeat a token.
//! The lease is the queue; the fence is the safety.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use hgl_ai_bus::{Bus, BusError, LandingBuildFence, Lease};
use hgl_ai_proto::{check_state_key, land_lock_key};
use tokio::sync::{Mutex, oneshot};
use tokio::task::JoinHandle;
use tokio_util::task::TaskTracker;

use crate::{Error, Result, Settings};

/// How often a held lease is written again; well within the bucket's `max_age`.
pub const REFRESH: Duration = Duration::from_secs(60);
/// Between attempts while another holder has it.
const POLL: Duration = Duration::from_secs(2);

/// A held landing lock. Call [`LandLock::release`] when done; dropping it releases the
/// lease in the background, which a process about to exit may not finish.
pub struct LandLock {
    name: String,
    shared: Arc<Shared>,
    stop: Option<oneshot::Sender<()>>,
    task: Option<JoinHandle<LeaseRelease>>,
    /// The helper will wait for this worker after its operation has returned.
    tracked: bool,
    /// A landing lock's fence; `None` for another named lease.
    fence: Option<Fence>,
    /// The revision that created the lease in `HGL_LOCKS`: a later holder's is greater, in
    /// the same bucket.
    generation: u64,
    /// The identity of that `HGL_LOCKS` ([`Bus::locks_identity`]).
    identity: i128,
}

/// The holder's fence over `landing.<repo>.`.
struct Fence {
    /// The same ownership transition fences release writes in HGL_BUILD.
    build: LandingBuildFence,
    /// `landing.<repo>.`
    prefix: String,
    /// [`probe_key`]
    probe: String,
    /// The identity of the `HGL_LOCKS` the token's lease is in: under another, the token is
    /// never ours.
    identity: i128,
    /// [`Bus::state_filter`] of `prefix`.
    filter: String,
    /// The sequence of the holder's last write under the filter; `None` once a write got
    /// no answer, so it is unknown and nothing more is written (the design's retry rule 2).
    token: std::sync::Mutex<Option<u64>>,
}

/// The last token of [`epoch_key`]: one character, so the key fits wherever a record key
/// (`landing.<repo>.<pr>`, a pull request number of one digit or more) does.
const EPOCH: &str = "e";
/// The last token of [`probe_key`], as short.
const PROBE: &str = "p";
/// The last token of [`train_key`], as short.
const TRAIN: &str = "t";
/// Attempts at installing the epoch while other holders' installs conflict.
const EPOCH_ATTEMPTS: u32 = 8;

/// `landing.<repo>.e`: a landing lock's fence write, its epoch.
pub fn epoch_key(repo: &str) -> String {
    format!("landing.{repo}.{EPOCH}")
}

/// `landing.<repo>.p`: the scratch key of the hub's fence check ([`Bus::fence_check`]).
pub fn probe_key(repo: &str) -> String {
    format!("landing.{repo}.{PROBE}")
}

/// `landing.<repo>.t`: the repository's durable train state, under the landing fence.
pub fn train_key(repo: &str) -> String {
    format!("landing.{repo}.{TRAIN}")
}

/// The lease generation an epoch value names (0: none, or not an epoch this writes).
fn epoch_generation(value: &str) -> u64 {
    serde_json::from_str::<serde_json::Value>(value)
        .ok()
        .and_then(|v| v.get("generation").and_then(|g| g.as_u64()))
        .unwrap_or(0)
}

/// The `HGL_LOCKS` identity an epoch value names, if any.
fn epoch_identity(value: &str) -> Option<i128> {
    serde_json::from_str::<serde_json::Value>(value)
        .ok()?
        .get("locks")?
        .as_str()?
        .parse()
        .ok()
}

/// The lease, shared by the holder's checks and the background refresher.
struct Shared {
    lease: Mutex<Option<Lease>>,
    /// A refresh found the lease no longer ours.
    lost: AtomicBool,
}

impl Shared {
    /// Refresh at our revision; `Ok(false)` when the lease is no longer ours.
    async fn refresh(&self) -> Result<bool> {
        if self.lost.load(Ordering::SeqCst) {
            return Ok(false);
        }
        let mut lease = self.lease.lock().await;
        let Some(l) = lease.as_mut() else {
            return Ok(false);
        };
        match l.refresh().await {
            Ok(()) => Ok(true),
            Err(BusError::LeaseLost { .. }) => {
                self.lost.store(true, Ordering::SeqCst);
                Ok(false)
            }
            Err(e) => Err(e.into()),
        }
    }
}

/// `<host> pid <pid> (<what>)`: who holds a lock, as a refused acquirer is told.
pub fn holder(s: &Settings, what: &str) -> String {
    let holder = format!("{} pid {} ({what})", s.host, std::process::id());
    match &s.landing_host_id {
        Some(id) => format!("{holder} id {id}"),
        None => holder,
    }
}

/// What the hub confirmed when a lock was released. For a helper with several
/// locks, an unconfirmed release takes precedence over a superseded lease.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LeaseRelease {
    Released,
    Superseded,
    Unconfirmed,
}

#[derive(Default)]
struct HelperLocks {
    tasks: TaskTracker,
    outstanding: AtomicUsize,
    superseded: AtomicBool,
    #[cfg(all(test, feature = "integration-tests"))]
    purge: std::sync::Mutex<Option<PurgeAck>>,
}

#[cfg(all(test, feature = "integration-tests"))]
pub(crate) struct PurgeAck {
    pub holder: String,
    pub purged: oneshot::Sender<()>,
    pub ack: oneshot::Receiver<LeaseRelease>,
}

#[cfg(all(test, feature = "integration-tests"))]
pub(crate) fn delay_purge_ack(purge: PurgeAck) {
    HELPER_LOCKS.with(|(_, locks)| *locks.purge.lock().unwrap() = Some(purge));
}

impl HelperLocks {
    fn spawn_acquire(
        self: &Arc<Self>,
        worker: impl Future<Output = hgl_ai_bus::Result<LandLock>> + Send + 'static,
    ) -> JoinHandle<hgl_ai_bus::Result<LandLock>> {
        // A create can commit before its reply or the identity check fails.
        // Only a definite refusal or transfer to a tracked lock settles it,
        // even if a stop has already dropped the caller's join handle.
        self.outstanding.fetch_add(1, Ordering::SeqCst);
        let locks = self.clone();
        self.tasks.spawn(async move {
            let result = worker.await;
            if matches!(result, Ok(_) | Err(BusError::Held { .. })) {
                locks.outstanding.fetch_sub(1, Ordering::SeqCst);
            }
            result
        })
    }

    fn spawn_release(
        self: &Arc<Self>,
        worker: impl Future<Output = LeaseRelease> + Send + 'static,
    ) -> JoinHandle<LeaseRelease> {
        // Count before spawning. A lost worker (including a panic) leaves its
        // release unconfirmed even when no one awaits the join handle.
        self.outstanding.fetch_add(1, Ordering::SeqCst);
        let locks = self.clone();
        self.tasks.spawn(async move {
            let outcome = worker.await;
            if outcome == LeaseRelease::Superseded {
                locks.superseded.store(true, Ordering::SeqCst);
            }
            if outcome != LeaseRelease::Unconfirmed {
                locks.outstanding.fetch_sub(1, Ordering::SeqCst);
            }
            outcome
        })
    }

    async fn drain(&self, grace: Duration) -> LeaseRelease {
        self.tasks.close();
        if tokio::time::timeout(grace, self.tasks.wait())
            .await
            .is_err()
            || self.outstanding.load(Ordering::SeqCst) != 0
        {
            LeaseRelease::Unconfirmed
        } else if self.superseded.load(Ordering::SeqCst) {
            LeaseRelease::Superseded
        } else {
            LeaseRelease::Released
        }
    }
}

tokio::task_local! {
    static HELPER_LOCKS: (Arc<Bus>, Arc<HelperLocks>);
}

/// Keep the helper runtime alive until every in-flight lease create and release has
/// an answer, including locks dropped by a signal or deadline during a landing.
pub async fn drain_on_exit<F: Future>(
    bus: Arc<Bus>,
    grace: Duration,
    work: F,
) -> (F::Output, LeaseRelease) {
    let locks = Arc::new(HelperLocks::default());
    let result = HELPER_LOCKS.scope((bus, locks.clone()), work).await;
    (result, locks.drain(grace).await)
}

impl LandLock {
    /// Take `lock.land.<repo>`, waiting at most `wait` while another holder has it.
    pub async fn acquire(bus: &Bus, repo: &str, holder: &str, wait: Duration) -> Result<LandLock> {
        Self::acquire_every(bus, &land_lock_key(repo), holder, wait, REFRESH).await
    }

    /// Take a named hub lease with the same renewal and ownership checks.
    pub async fn acquire_named(
        bus: &Bus,
        name: &str,
        holder: &str,
        wait: Duration,
    ) -> Result<LandLock> {
        Self::acquire_every(bus, name, holder, wait, REFRESH).await
    }

    /// [`LandLock::acquire_named`] every `refresh`; a landing lock (`lock.land.<repo>`)
    /// also writes its epoch and checks the hub fences, failing closed when it does not.
    pub(crate) async fn acquire_every(
        bus: &Bus,
        name: &str,
        holder: &str,
        wait: Duration,
        refresh: Duration,
    ) -> Result<LandLock> {
        let repo = name.strip_prefix("lock.land.");
        if let Some(repo) = repo {
            // Both acquisition paths must agree with the lowercase build
            // epoch. Train and landing records also use the caller's spelling,
            // so refuse an alias before taking a lease or moving either fence.
            let canonical = hgl_ai_proto::repo_key(repo);
            if repo != canonical {
                return Err(crate::invalid(format!(
                    "landing locks require a lowercase repository name. Use {canonical}"
                )));
            }
            // Every internal key fits before the lease is taken.
            check_state_key(&epoch_key(repo))?;
            check_state_key(&probe_key(repo))?;
        }
        let mut lock = Self::lease_every(bus, name, holder, wait, refresh).await?;
        let Some(repo) = repo else {
            return Ok(lock);
        };
        match lock.fence(bus, repo, holder).await {
            Ok(f) => {
                lock.fence = Some(f);
                Ok(lock)
            }
            Err(e) => {
                lock.release_on_exit().await;
                Err(e)
            }
        }
    }

    /// The epoch of a landing lock just taken, installed in lease order, then the hub's
    /// fence checked (nats-server 2.11.7 or later, and a stale fenced write refused), before
    /// any record is read or written.
    ///
    /// Each attempt reads the epoch (its revision, a delete marker included), then confirms
    /// the lease ours ([`Lease::refresh`](hgl_ai_bus::Lease::refresh): a compare-and-set in
    /// the bucket the lease was taken in, so never in one made again), then writes by a
    /// compare-and-set at that revision; a conflict reads again. An epoch of a later
    /// generation in the same bucket stops it too. An epoch from another bucket is older
    /// than the lease confirmed ours, and is replaced.
    async fn fence(&self, bus: &Bus, repo: &str, holder: &str) -> Result<Fence> {
        let prefix = format!("landing.{repo}.");
        let filter = Bus::state_filter(&prefix);
        let key = epoch_key(repo);
        let epoch = serde_json::json!({
            "holder": holder,
            "at": hgl_ai_proto::utc_now_stamp(),
            "generation": self.generation,
            "locks": self.identity.to_string(),
        })
        .to_string();
        let mut installed = None;
        for _ in 0..EPOCH_ATTEMPTS {
            let (cur, rev) = bus.state_last(&key).await?;
            let build_rev = bus.build_revision(&LandingBuildFence::key(repo)).await?;
            // After the read: the lease, in its own bucket, confirmed ours.
            if !self.shared.refresh().await? {
                return Err(Error::LeaseLost(format!(
                    "{}: the lease is no longer ours (it expired, was taken, or {} was made again); the epoch is not installed",
                    self.name,
                    hgl_ai_proto::KV_LOCKS
                )));
            }
            let value = cur.as_ref().map(|e| e.value.as_str()).unwrap_or("");
            let theirs = epoch_generation(value);
            if epoch_identity(value) == Some(self.identity) && theirs > self.generation {
                return Err(Error::LeaseLost(format!(
                    "{}: {key} is a later holder's (lease generation {theirs}, ours {}); the epoch is not installed",
                    self.name, self.generation
                )));
            }
            // Install the build fence first. Even an ordinary landing must
            // displace a paused importer or bump before it can advance main.
            let build = match LandingBuildFence::install(bus, repo, &epoch, build_rev).await {
                Ok(build) => build,
                Err(BusError::Conflict { .. }) => continue,
                Err(e) => return Err(e.into()),
            };
            match bus.state_replace(&key, &epoch, rev).await {
                Ok(seq) => {
                    installed = Some((seq, build));
                    break;
                }
                Err(BusError::Conflict { .. }) => continue,
                Err(e) => return Err(e.into()),
            }
        }
        let Some((token, build)) = installed else {
            return Err(Error::LeaseLost(format!(
                "{}: {key} kept changing while the epoch was installed; not installed",
                self.name
            )));
        };
        let probe = probe_key(repo);
        bus.fence_check(&filter, &probe).await?;
        Ok(Fence {
            build,
            prefix,
            probe,
            identity: self.identity,
            filter,
            token: std::sync::Mutex::new(Some(token)),
        })
    }

    /// The lease alone, its epoch installed later by [`LandLock::install_fence`]: a test's
    /// holder delayed between the two.
    #[cfg(all(test, feature = "integration-tests"))]
    pub(crate) async fn lease_only(
        bus: &Bus,
        name: &str,
        holder: &str,
        refresh: Duration,
    ) -> Result<LandLock> {
        Self::lease_every(bus, name, holder, Duration::ZERO, refresh).await
    }

    /// The lease's generation, for a test.
    #[cfg(all(test, feature = "integration-tests"))]
    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }

    /// The second half of [`LandLock::acquire_every`] for a lease from
    /// [`LandLock::lease_only`].
    #[cfg(all(test, feature = "integration-tests"))]
    pub(crate) async fn install_fence(
        &mut self,
        bus: &Bus,
        repo: &str,
        holder: &str,
    ) -> Result<()> {
        self.fence = Some(self.fence(bus, repo, holder).await?);
        Ok(())
    }

    async fn lease_every(
        bus: &Bus,
        name: &str,
        holder: &str,
        wait: Duration,
        refresh: Duration,
    ) -> Result<LandLock> {
        let start = Instant::now();
        let mut told = false;
        loop {
            // An interrupted create may already be committed. Let this one attempt
            // finish and construct its guard even if the waiter drops the handle.
            let scope = HELPER_LOCKS
                .try_with(Clone::clone)
                .ok()
                .filter(|(scoped, _)| std::ptr::eq(scoped.as_ref(), bus));
            let attempt = if let Some((bus, locks)) = scope {
                let (name, holder) = (name.to_owned(), holder.to_owned());
                let scope = locks.clone();
                locks
                    .spawn_acquire(async move {
                        Self::try_lease(&bus, &name, &holder, refresh, Some(&scope)).await
                    })
                    .await
                    .expect("landing lease worker")
            } else {
                Self::try_lease(bus, name, holder, refresh, None).await
            };
            match attempt {
                Ok(lock) => return Ok(lock),
                Err(e @ BusError::Held { .. }) => {
                    if start.elapsed() + POLL > wait {
                        return Err(Error::Locked(format!("{e} (waited {wait:?})")));
                    }
                    if !told {
                        eprintln!(
                            "{}; waiting up to {wait:?}",
                            crate::land::status_line(&e.to_string())
                        );
                        told = true;
                    }
                    tokio::time::sleep(POLL).await;
                }
                Err(e) => return Err(e.into()),
            }
        }
    }

    async fn try_lease(
        bus: &Bus,
        name: &str,
        holder: &str,
        refresh: Duration,
        locks: Option<&Arc<HelperLocks>>,
    ) -> hgl_ai_bus::Result<Self> {
        let lease = bus.lock_acquire(name, holder).await?;
        let generation = lease.revision();
        let identity = lease.identity();
        let shared = Arc::new(Shared {
            lease: Mutex::new(Some(lease)),
            lost: AtomicBool::new(false),
        });
        let (stop, stopped) = oneshot::channel();
        let worker = keep(shared.clone(), refresh, stopped);
        #[cfg(all(test, feature = "integration-tests"))]
        let worker = {
            let purge =
                locks.and_then(|locks| locks.purge.lock().unwrap().take_if(|p| p.holder == holder));
            async move {
                let result = worker.await;
                let Some(purge) = purge else { return result };
                assert_eq!(result, LeaseRelease::Released);
                let _ = purge.purged.send(());
                purge.ack.await.unwrap()
            }
        };
        let task = match locks {
            Some(locks) => locks.spawn_release(worker),
            None => tokio::spawn(worker),
        };
        Ok(LandLock {
            name: name.to_string(),
            shared,
            stop: Some(stop),
            task: Some(task),
            tracked: locks.is_some(),
            fence: None,
            generation,
            identity,
        })
    }

    /// Write `value` to the landing record `key` (`None`: delete it), fenced: only while no
    /// other write under `landing.<repo>.` came since this holder's last. A refusal is
    /// [`Error::LeaseLost`]: a later holder's epoch (or a manual write) moved the fence, and
    /// nothing was written. Never retried; a write that got no answer leaves the token
    /// unknown, so it is the error (the hub unreachable, exit 10) and every later write is
    /// refused too. The hub's fence is checked again first when the connection is on
    /// another server than the one it passed on.
    pub async fn record_write(&self, bus: &Bus, key: &str, value: Option<&str>) -> Result<()> {
        self.record_write_seq(bus, key, value).await.map(|_| ())
    }

    /// [`LandLock::record_write`], returning the committed stream sequence (the key's new
    /// KV revision and this holder's next fence token).
    pub async fn record_write_seq(&self, bus: &Bus, key: &str, value: Option<&str>) -> Result<u64> {
        let Some(f) = &self.fence else {
            return Err(Error::Invalid(format!(
                "{key}: {} is not a landing lock; a landing record is written only under one",
                self.name
            )));
        };
        // One token after the prefix: `landing.alpha.docs.7` is repository `alpha.docs`'s.
        let own = key
            .strip_prefix(&f.prefix)
            .is_some_and(|rest| !rest.is_empty() && !rest.contains('.'));
        if !own || key == epoch_key_of(&f.prefix) || key == f.probe {
            return Err(Error::Invalid(format!(
                "{key} is not a landing record under {}",
                self.name
            )));
        }
        self.fenced_put(bus, f, key, value, true).await
    }

    /// Write `value` to `key` outside `landing.<repo>.`, asserting this holder's current
    /// landing fence token (`Nats-Expected-Last-Subject-Sequence-Subject` over
    /// `landing.<repo>.*`) without advancing the token. Used for the `train.<repo>` console
    /// mirror after committing `landing.<repo>.t`, so a superseded holder cannot overwrite
    /// the mirror either.
    pub async fn write_under_fence(&self, bus: &Bus, key: &str, value: &str) -> Result<()> {
        self.write_under_fence_seq(bus, key, value)
            .await
            .map(|_| ())
    }

    /// As write_under_fence, returning the new revision of the external key.
    pub(crate) async fn write_under_fence_seq(
        &self,
        bus: &Bus,
        key: &str,
        value: &str,
    ) -> Result<u64> {
        let Some(f) = &self.fence else {
            return Err(Error::Invalid(format!(
                "{key}: {} is not a landing lock; a fenced write runs only under one",
                self.name
            )));
        };
        let under_filter = key
            .strip_prefix(&f.prefix)
            .is_some_and(|rest| !rest.is_empty() && !rest.contains('.'));
        if under_filter {
            return Err(Error::Invalid(format!(
                "{key} is under {}; use record_write so the fence token advances",
                f.prefix
            )));
        }
        self.fenced_put(bus, f, key, Some(value), false).await
    }

    async fn fenced_put(
        &self,
        bus: &Bus,
        f: &Fence,
        key: &str,
        value: Option<&str>,
        advance_token: bool,
    ) -> Result<u64> {
        // On the server the check passed on (a refused probe writes nothing), before the
        // token is taken: a failed check leaves it.
        bus.fence_check(&f.filter, &f.probe).await?;
        let token = f.token.lock().expect("the token lock").take();
        let Some(token) = token else {
            return Err(Error::LeaseLost(format!(
                "{}: an earlier fenced write got no answer or was refused, so the fence is unknown; stopped before writing {key}",
                self.name
            )));
        };
        // The token is the store's that issued it only while `HGL_LOCKS` is the bucket the
        // lease is in: a fresh store's sequences start again (r6 at a29ab713 on #254). Read
        // before the write and after it; another, and the token stays unknown.
        let other = |when: &str| {
            Error::LeaseLost(format!(
                "{}: {} is not the bucket the lease was taken in {when}; the token is not ours, and nothing more is written",
                self.name,
                hgl_ai_proto::KV_LOCKS
            ))
        };
        if bus.locks_identity().await? != f.identity {
            return Err(other(&format!("(before writing {key}, not written)")));
        }
        match bus.fenced_write(key, value, &f.filter, token).await {
            Ok(next) => {
                if bus.locks_identity().await? != f.identity {
                    return Err(other(&format!("(after writing {key})")));
                }
                *f.token.lock().expect("the token lock") =
                    Some(if advance_token { next } else { token });
                Ok(next)
            }
            Err(e @ BusError::Fenced { .. }) => {
                // The fence moved for good: leave the token unknown, nothing more written.
                Err(Error::LeaseLost(format!(
                    "{e}; the landing lock {} is another holder's (or the record was changed by hand)",
                    self.name
                )))
            }
            Err(e) => Err(e.into()),
        }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// Confirm, by a compare-and-set refresh on the hub, that the lease is still ours;
    /// called right before each step the lock protects. Fails with [`Error::LeaseLost`],
    /// saying the step was not taken, when it expired or another holder took it.
    pub async fn confirm(&self, step: &str) -> Result<()> {
        if self.shared.refresh().await? {
            return Ok(());
        }
        Err(Error::LeaseLost(format!(
            "the landing lock {} is no longer ours (it expired or another holder took it); stopped before {step}",
            self.name
        )))
    }

    /// Whether the helper will wait for this worker on exit.
    pub(crate) fn tracked(&self) -> bool {
        self.tracked
    }

    /// Start the final release without putting an already completed helper result
    /// at risk of cancellation. Direct callers still wait for the worker here.
    pub(crate) async fn release_on_exit(self) {
        if !self.tracked {
            self.release().await;
        }
        // Drop signals the tracked worker. drain_on_exit awaits its answer.
    }

    /// Stop refreshing and report whether the hub confirmed release of our lease.
    pub async fn release(mut self) -> LeaseRelease {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        self.task
            .take()
            .expect("lease worker")
            .await
            .unwrap_or(LeaseRelease::Unconfirmed)
    }
}

impl crate::guard::LeaseCheck for LandLock {
    fn confirm<'a>(
        &'a self,
        before: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'a>> {
        Box::pin(LandLock::confirm(self, before))
    }
}

impl crate::release::ReleaseLock for LandLock {
    fn build_fence(&self) -> Result<&LandingBuildFence> {
        self.fence
            .as_ref()
            .map(|f| &f.build)
            .ok_or_else(|| crate::invalid(format!("{} is not a landing lock", self.name)))
    }

    async fn release(self) {
        LandLock::release(self).await;
    }
}

/// Hub lock acquirer backed by [`LandLock`].
#[derive(Debug, Clone, Copy, Default)]
pub struct HubLocks;

impl crate::release::LockAcquire for HubLocks {
    type Lock = LandLock;

    async fn acquire_landing(
        &self,
        bus: &Bus,
        s: &Settings,
        repo: &str,
        what: &str,
        wait: Duration,
    ) -> Result<LandLock> {
        let who = holder(s, what);
        LandLock::acquire(bus, repo, &who, wait).await
    }

    async fn acquire_named(
        &self,
        bus: &Bus,
        s: &Settings,
        name: &str,
        what: &str,
        wait: Duration,
    ) -> Result<LandLock> {
        let who = holder(s, what);
        LandLock::acquire_named(bus, name, &who, wait).await
    }
}

/// [`epoch_key`] of a `landing.<repo>.` prefix.
fn epoch_key_of(prefix: &str) -> String {
    format!("{prefix}{EPOCH}")
}

impl Drop for LandLock {
    fn drop(&mut self) {
        // Dropping the sender wakes the refresher, which then releases the lease.
        self.stop.take();
    }
}

/// Refresh the lease every `every` until told to stop (or the guard is dropped), then
/// release it. A lost lease is reported and no longer refreshed; the holder's next
/// [`LandLock::confirm`] stops the landing.
async fn keep(
    shared: Arc<Shared>,
    every: Duration,
    mut stopped: oneshot::Receiver<()>,
) -> LeaseRelease {
    let mut lost = false;
    loop {
        tokio::select! {
            _ = &mut stopped => break,
            _ = tokio::time::sleep(every), if !lost => match shared.refresh().await {
                Ok(true) => {}
                Ok(false) => {
                    eprintln!("warning: the landing lease is no longer ours; the landing stops before its next step");
                    lost = true;
                }
                Err(e) => eprintln!("warning: refreshing the landing lease: {}; trying again", crate::land::status_line(&e.to_string())),
            },
        }
    }
    let Some(lease) = shared.lease.lock().await.take() else {
        return LeaseRelease::Unconfirmed;
    };
    if lost || shared.lost.load(Ordering::SeqCst) {
        return LeaseRelease::Superseded;
    }
    let name = lease.name().to_string();
    release_outcome(&name, lease.release().await)
}

fn release_outcome(name: &str, result: hgl_ai_bus::Result<bool>) -> LeaseRelease {
    match result {
        Ok(true) => LeaseRelease::Released,
        Ok(false) => {
            eprintln!("warning: {name} was no longer ours at release");
            LeaseRelease::Superseded
        }
        Err(e) => {
            eprintln!(
                "warning: releasing {name}: {}; check the lease before retrying",
                crate::land::status_line(&e.to_string())
            );
            LeaseRelease::Unconfirmed
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn detached_create_with_no_identity_answer_is_unconfirmed() {
        let locks = Arc::new(HelperLocks::default());
        let (send, identity) = oneshot::channel();
        drop(locks.spawn_acquire(async move { identity.await.unwrap() }));
        assert!(
            send.send(Err(BusError::Nats("identity unreadable".into())))
                .is_ok()
        );
        assert_eq!(locks.drain(REFRESH).await, LeaseRelease::Unconfirmed);

        let locks = Arc::new(HelperLocks::default());
        drop(locks.spawn_acquire(async {
            Err(BusError::Held {
                name: "lock.land.alpha".into(),
                holder: "other".into(),
                since: "earlier".into(),
            })
        }));
        assert_eq!(locks.drain(REFRESH).await, LeaseRelease::Released);
    }

    #[tokio::test(start_paused = true)]
    async fn stop_between_landing_and_purge_ack_keeps_the_result() {
        let locks = Arc::new(HelperLocks::default());
        let (stop, stopped) = oneshot::channel();
        let (term, mut signal) = oneshot::channel();
        let (ack, purged) = oneshot::channel();
        let task = locks.spawn_release(async move {
            let _ = stopped.await;
            term.send(()).unwrap();
            purged.await.unwrap()
        });
        let lock = LandLock {
            name: "lock.land.alpha".into(),
            shared: Arc::new(Shared {
                lease: Mutex::new(None),
                lost: AtomicBool::new(false),
            }),
            stop: Some(stop),
            task: Some(task),
            tracked: true,
            fence: None,
            generation: 1,
            identity: 1,
        };
        let result = tokio::select! {
            biased;
            _ = &mut signal => "interrupted",
            result = async {
                let result = "merged";
                lock.release_on_exit().await;
                result
            } => result,
        };
        assert_eq!(result, "merged");
        signal.await.unwrap();
        ack.send(LeaseRelease::Released).unwrap();
        assert_eq!(locks.drain(REFRESH).await, LeaseRelease::Released);
    }

    #[tokio::test(start_paused = true)]
    async fn drain_keeps_a_purge_error_even_if_other_workers_finish_cleanly() {
        let locks = Arc::new(HelperLocks::default());
        let task = locks.spawn_release(async {
            release_outcome(
                "lock.land.alpha",
                Err(BusError::Nats("purge refused".into())),
            )
        });
        assert_eq!(task.await.unwrap(), LeaseRelease::Unconfirmed);
        drop(locks.spawn_release(async { LeaseRelease::Superseded }));
        drop(locks.spawn_release(async { LeaseRelease::Released }));
        assert_eq!(locks.drain(REFRESH).await, LeaseRelease::Unconfirmed);
    }

    #[tokio::test(start_paused = true)]
    async fn drain_waits_for_detached_workers_and_bounds_the_grace_period() {
        let locks = Arc::new(HelperLocks::default());
        drop(locks.spawn_release(async { LeaseRelease::Superseded }));
        assert_eq!(locks.drain(REFRESH).await, LeaseRelease::Superseded);

        let locks = Arc::new(HelperLocks::default());
        let worker = locks.spawn_release(std::future::pending());
        assert_eq!(locks.drain(REFRESH).await, LeaseRelease::Unconfirmed);
        worker.abort();
    }

    /// r6's finding 5 on #254: wherever a record key fits (a pull request of one digit),
    /// so do the epoch and the probe; the longest such repository has 54 characters.
    #[test]
    fn internal_keys_fit_wherever_a_record_key_does() {
        let mut longest = 0;
        for n in 1..=100 {
            let repo = "r".repeat(n);
            if check_state_key(&crate::progress::key(&repo, 1)).is_ok() {
                longest = n;
                check_state_key(&epoch_key(&repo)).unwrap();
                check_state_key(&probe_key(&repo)).unwrap();
                check_state_key(&train_key(&repo)).unwrap();
            }
        }
        assert_eq!(longest, 54);
        assert_eq!(epoch_generation("{\"generation\":7,\"holder\":\"x\"}"), 7);
        assert_eq!(epoch_generation("{\"holder\":\"x\"}"), 0);
        assert_eq!(epoch_generation("not json"), 0);
        assert_eq!(
            epoch_identity("{\"locks\":\"1764400000123456789\"}"),
            Some(1764400000123456789)
        );
        assert_eq!(epoch_identity("{\"generation\":7}"), None);
    }
}
