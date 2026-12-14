//! Reconcile a run only on the host that can account for its execution.

use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{DateTime, Utc};
use futures::{StreamExt, stream};
use hgl_ai_bus::{Bus, BusError};
use hgl_ai_config::Config;
use hgl_ai_proto::build::{
    BuildStatus, Platform, RunRecord, StepStatus, Summary, check_build_id, run_key,
};
use hgl_ai_proto::{Seat, parse_stamp, utc_stamp};
use hgl_ai_tree::layout::{INBOX, parse_task_dir_name};

use crate::live::{Live, try_run_lock};
use crate::lock::FileLock;
use crate::store::{self, StoreError};

pub use crate::store::is_orphan_stop;
pub(crate) use crate::store::{RESTARTED, STALE, active};

/// Held by a foreground supervisor until its last hub write. A crash leaves the
/// start stamp behind even when its scratch or custom log directory is gone.
pub struct ForegroundRun {
    lock: FileLock,
    path: PathBuf,
}

impl ForegroundRun {
    pub fn register(config: &Config, id: &str) -> io::Result<Self> {
        let dir = registry(&config.data_dir().map_err(io::Error::other)?);
        let run = Self::try_idle(&dir, id)?
            .ok_or_else(|| io::Error::new(io::ErrorKind::AlreadyExists, "build id is in use"))?;
        run.lock.rewrite(b"")?;
        Ok(run)
    }

    pub fn record_start(&self, run: &Summary) -> io::Result<()> {
        self.lock.rewrite(run.started_at.as_bytes())
    }

    pub fn forget(&self) {
        if self.lock.is_at(&self.path) {
            let _ = std::fs::remove_file(&self.path);
        }
    }

    fn try_idle(dir: &Path, id: &str) -> io::Result<Option<Self>> {
        Ok(try_run_lock(dir, id)?.map(|lock| Self {
            lock,
            path: dir.join(id),
        }))
    }
}

fn registry(data: &Path) -> PathBuf {
    data.join("build-logs.live")
}

pub(crate) struct Foreground {
    host: String,
    data: PathBuf,
    work: PathBuf,
    seats: HashSet<Seat>,
}

impl Foreground {
    pub(crate) fn new(config: &Config) -> Result<Self, StoreError> {
        Ok(Self {
            host: config.host.clone(),
            data: config
                .data_dir()
                .map_err(|e| StoreError::Other(e.to_string()))?,
            work: config
                .work_root()
                .map_err(|e| StoreError::Other(e.to_string()))?,
            seats: config.seats.iter().map(|s| s.name.clone()).collect(),
        })
    }

    async fn idle(
        &self,
        bus: &Bus,
        run: &Summary,
        log_root: Option<&Path>,
    ) -> Result<Option<ForegroundRun>, StoreError> {
        if run.builder_job
            || run.host != self.host
            || run.proxy.is_some()
            || run.executor != "local"
            || Some(run.platform) != Platform::current()
        {
            return Ok(None);
        }
        let Ok(Some(guard)) = ForegroundRun::try_idle(&registry(&self.data), &run.id) else {
            return Ok(None);
        };
        let Ok(stamp) = guard.lock.read(17) else {
            return Ok(None);
        };
        if stamp == run.started_at && parse_stamp(&stamp).is_some() {
            return Ok(Some(guard));
        }
        if !stamp.is_empty() {
            return Ok(None);
        }
        let gone = match self.pid(run, log_root) {
            Some(pid) => process_gone(pid),
            None => {
                self.tree_and_logs_missing(run, log_root).unwrap_or(false)
                    && !was_queued(bus, run).await?
                    && !store::staged_for_run(bus, run, None, None).await?
            }
        };
        if gone {
            return Ok(Some(guard));
        }
        guard.forget();
        Ok(None)
    }

    fn tree_and_logs_missing(&self, run: &Summary, log_root: Option<&Path>) -> io::Result<bool> {
        let Some(seat) = run.requester.as_deref().and_then(|s| Seat::new(s).ok()) else {
            return Ok(false);
        };
        // A separate builder account has different work and data roots on the same host.
        if !self.seats.contains(&seat)
            || seat.as_str() == self.host
            || run.queued_ms.is_some()
            || run.slot.is_some()
            || run.worktree
            || !self.work.is_dir()
        {
            return Ok(false);
        }
        if !missing(&self.data.join("build-logs").join(&run.id))?
            || match log_root {
                Some(root) => !missing(&root.join(&run.id))?,
                None => false,
            }
        {
            return Ok(false);
        }
        let root = self.work.join(seat.as_str());
        let entries = match std::fs::read_dir(&root) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return missing(&root),
            Err(e) => return Err(e),
        };
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name();
            // Legacy summaries do not identify the source task tree. Any task tree
            // for this seat may still hold evidence, even one for a different repo.
            if name.to_str().and_then(parse_task_dir_name).is_some()
                || name == INBOX && !missing(&entry.path().join("build-logs").join(&run.id))?
            {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn pid(&self, run: &Summary, log_root: Option<&Path>) -> Option<libc::pid_t> {
        let retained = |root: &Path, relative: &Path| crate::log::retained_pid(root, relative, run);
        let id = Path::new(&run.id);
        if let Some(pid) = log_root
            .and_then(|root| retained(root, id))
            .or_else(|| retained(&self.data.join("build-logs"), id))
        {
            return Some(pid);
        }
        let seat = Seat::new(run.requester.clone()?).ok()?;
        let root = self.work.join(seat.as_str());
        std::fs::read_dir(&root).ok()?.find_map(|entry| {
            let name = entry.ok()?.file_name();
            let task = name.to_str()?;
            if task != INBOX && parse_task_dir_name(task).is_none() {
                return None;
            }
            retained(
                &self.work,
                &Path::new(seat.as_str())
                    .join(task)
                    .join("build-logs")
                    .join(id),
            )
        })
    }
}

fn missing(path: &Path) -> io::Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(false),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(e) => Err(e),
    }
}

fn process_gone(pid: libc::pid_t) -> bool {
    // SAFETY: signal zero checks existence only. An inaccessible PID may be alive.
    (unsafe { libc::kill(pid, 0) == -1 })
        && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

pub(crate) struct Builder<'a> {
    pub label: &'a str,
    pub proxy: Option<&'a str>,
    pub logs: &'a Path,
    pub runs: &'a Live,
}

// Older jobs lack the builder_job field. Their queue entry can still identify them.
async fn was_queued(bus: &Bus, run: &Summary) -> Result<bool, StoreError> {
    Ok(bus
        .build_history(&run_key(&run.id))
        .await?
        .iter()
        .any(|entry| {
            serde_json::from_slice::<Summary>(&entry.value).is_ok_and(|queued| {
                queued.id == run.id
                    && queued.host == run.host
                    && queued.proxy == run.proxy
                    && queued.repo == run.repo
                    && queued.head == run.head
                    && queued.base == run.base
                    && queued.status == BuildStatus::Queued
            })
        }))
}

impl Builder<'_> {
    async fn owns(&self, bus: &Bus, run: &Summary) -> Result<bool, StoreError> {
        if run.host != self.label || run.proxy.as_deref() != self.proxy {
            return Ok(false);
        }
        if run.builder_job || crate::service::has_request(&self.logs.join(&run.id), run) {
            return Ok(true);
        }
        was_queued(bus, run).await
    }

    async fn idle(&self, bus: &Bus, run: &Summary) -> Result<Option<FileLock>, StoreError> {
        let Some(guard) = self.runs.try_idle(&run.id).ok().flatten() else {
            return Ok(None);
        };
        let movement = crate::request::movement(bus, &run.id).await?;
        if movement
            .as_ref()
            .is_some_and(|m| m.to.as_deref() != Some(self.label))
        {
            return Ok(None);
        }
        let dir = self.logs.join(&run.id);
        if let Some((_, delivery)) = store::saved_builder_generation(&dir, &run.id)
            && movement
                .as_ref()
                .is_none_or(|m| delivery.is_some_and(|seq| m.owns_generation(self.label, seq)))
        {
            // A redelivery can still publish its saved result.
            return Ok(None);
        }
        // A crash can leave only the hub backup, before the wake check
        // and seal. Keep the run active until redelivery applies any stop.
        if store::staged_for_run(
            bus,
            run,
            crate::service::saved_request(&dir).as_ref(),
            movement.as_ref(),
        )
        .await?
        {
            return Ok(None);
        }
        Ok(Some(guard))
    }
}

pub(crate) enum Idle {
    Builder { _guard: FileLock },
    Foreground(ForegroundRun),
}

pub(crate) async fn idle(
    bus: &Bus,
    run: &Summary,
    builder: Option<&Builder<'_>>,
    foreground: Option<&Foreground>,
    log_root: Option<&Path>,
) -> Result<Option<Idle>, StoreError> {
    if let Some(builder) = builder
        && builder.owns(bus, run).await?
    {
        return Ok(builder
            .idle(bus, run)
            .await?
            .map(|_guard| Idle::Builder { _guard }));
    }
    match foreground {
        Some(owner) => Ok(owner.idle(bus, run, log_root).await?.map(Idle::Foreground)),
        None => Ok(None),
    }
}

pub(crate) fn overdue(run: &Summary, now: DateTime<Utc>, timeout: Duration) -> bool {
    parse_stamp(&run.started_at)
        .and_then(|started| (now - started).to_std().ok())
        .is_some_and(|elapsed| elapsed > timeout)
}

pub(crate) async fn read(bus: &Bus, id: &str) -> Result<Option<(RunRecord, u64)>, StoreError> {
    let Some(entry) = bus.build_get(&run_key(id)).await? else {
        return Ok(None);
    };
    let record: RunRecord = serde_json::from_slice(&entry.value)
        .map_err(|e| StoreError::Other(format!("run.{id}: {e}")))?;
    if record.summary.id != id {
        return Err(StoreError::Other(
            "build summary id differs from its key".into(),
        ));
    }
    Ok(Some((record, entry.revision)))
}

pub(crate) async fn stop(
    bus: &Bus,
    mut record: RunRecord,
    revision: u64,
    idle: Idle,
    now: DateTime<Utc>,
    reason: &str,
) -> Result<Option<Summary>, StoreError> {
    let run = &mut record.summary;
    run.status = BuildStatus::Stopped;
    run.reason = Some(reason.into());
    run.not_run_cause = None;
    run.ended_at = Some(utc_stamp(now));
    for step in &mut run.steps {
        if step.status == StepStatus::Running {
            step.status = StepStatus::Stopped;
        }
    }
    *run = crate::summary::bounded(run);
    let key = run_key(&run.id);
    let value = serde_json::to_vec(&record).map_err(|e| StoreError::Other(e.to_string()))?;
    match bus.build_update_revision(&key, &value, revision).await {
        Ok(_) => {
            if let Idle::Foreground(guard) = idle {
                guard.forget();
            }
            Ok(Some(record.summary))
        }
        Err(BusError::Conflict { .. }) => Ok(None),
        Err(err) => Err(err.into()),
    }
}

/// Redelivery owns the accepted stop or sealed result and its receipts.
/// Neither a sweep nor an operator stale stop may replace that revision.
pub(crate) fn awaiting_publication(run: &Summary) -> bool {
    store::cancelling(run) || store::finishing(run)
}

/// Reconcile idle foreground runs before deleting seat trees and their logs.
pub async fn stop_seat_runs(bus: &Bus, config: &Config, seats: &[Seat]) -> Result<(), StoreError> {
    if seats.is_empty() {
        return Ok(());
    }
    let owner = Foreground::new(config)?;
    let keys = bus.build_keys("run.").await?;
    let mut reads = stream::iter(keys.into_iter().map(|key| async move {
        match key.strip_prefix("run.") {
            Some(id) if check_build_id(id).is_ok() => read(bus, id).await,
            _ => Ok(None),
        }
    }))
    .buffer_unordered(16);
    while let Some(result) = reads.next().await {
        let (record, revision) = match result {
            Ok(Some(entry)) => entry,
            Ok(None) | Err(StoreError::Other(_)) => continue,
            Err(e) => return Err(e),
        };
        let run = &record.summary;
        if !active(run.status)
            || record.completion.is_some()
            || awaiting_publication(run)
            || !seats
                .iter()
                .any(|seat| Some(seat.as_str()) == run.requester.as_deref())
        {
            continue;
        }
        if let Some(guard) = owner.idle(bus, run, None).await? {
            stop(
                bus,
                record,
                revision,
                Idle::Foreground(guard),
                Utc::now(),
                STALE,
            )
            .await?;
        }
    }
    Ok(())
}

/// Stop a stale record on its owning machine. A remote lane needs its service's
/// successful takeover and connectivity check, supplied by the scheduled sweep.
pub async fn stop_stale(
    bus: &Bus,
    config: &Config,
    id: &str,
    log_root: Option<&Path>,
) -> Result<Summary, StoreError> {
    check_build_id(id).map_err(|e| StoreError::Other(e.to_string()))?;
    let (record, revision) = read(bus, id)
        .await?
        .ok_or_else(|| StoreError::Other(format!("no build {id}")))?;
    let run = &record.summary;
    if is_orphan_stop(run) {
        return Ok(record.summary);
    }
    if !active(run.status) {
        return Err(StoreError::Other(format!("build {id} is {}", run.status)));
    }
    if awaiting_publication(run) {
        return Err(StoreError::Other(format!(
            "build {id} is awaiting publication"
        )));
    }
    if record.completion.is_some() {
        return Err(StoreError::Other(format!(
            "build {id} has completion evidence"
        )));
    }
    let owner = Foreground::new(config)?;
    let logs = owner.work.join("builder/logs").join(&config.host);
    let runs = Live::new(&logs);
    let builder = Builder {
        label: &config.host,
        proxy: None,
        logs: &logs,
        runs: &runs,
    };
    let mut builder = (config.builder.local
        && run.host == config.host
        && run.proxy.is_none()
        && logs.with_extension("lock").is_file())
    .then_some(&builder);
    if builder.is_some() {
        let lease = bus
            .lock_get(&crate::service::lease_key(&config.host))
            .await?;
        if let Some(lease) = lease {
            let host_id = hgl_ai_bus::holder::host_id(&owner.data);
            if !crate::service::same_host(&lease.holder, &config.host, &host_id) {
                return Err(StoreError::Other(format!(
                    "build {id} belongs to another host"
                )));
            }
        } else if !crate::service::has_request(&logs.join(id), run) {
            builder = None;
        }
    }
    let guard = idle(bus, run, builder, Some(&owner), log_root)
        .await?
        .ok_or_else(|| {
            StoreError::Other(format!(
                "cannot confirm build {id} is gone on its owning host"
            ))
        })?;
    stop(bus, record, revision, guard, Utc::now(), STALE)
        .await?
        .ok_or_else(|| StoreError::Other(format!("build {id} changed during the check; retry")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run() -> Summary {
        serde_json::from_value(serde_json::json!({
            "v": 1, "id": "20261207-180001-aaaaaa", "repo": "demo", "host": "lab1",
            "platform": Platform::current().unwrap(), "executor": "local",
            "status": "running", "started_at": "20261207T180001Z", "log_dir": "", "steps": []
        }))
        .unwrap()
    }

    #[test]
    fn a_sweep_only_considers_runs_past_the_turn_timeout() {
        let run = run();
        let now = |at| parse_stamp(at).unwrap();
        let timeout = Duration::from_secs(7200);
        assert!(!overdue(&run, now("20261207T170001Z"), timeout));
        assert!(!overdue(&run, now("20261207T200001Z"), timeout));
        assert!(overdue(&run, now("20261207T200002Z"), timeout));
    }

    #[cfg(feature = "integration-tests")]
    #[tokio::test]
    async fn a_concurrent_run_update_wins_over_an_orphan_stop() {
        let hub = hgl_ai_test_hub::TestHub::start();
        let bus = Bus::connect_url(hub.url(), None).await.unwrap();
        bus.provision().await.unwrap();
        let run = run();
        store::run_put(&bus, &run).await.unwrap();
        let (record, revision) = read(&bus, &run.id).await.unwrap().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let registry = Live::new(&dir.path().join("logs"));
        let _guard = registry.try_idle(&run.id).unwrap().unwrap();
        assert!(registry.try_idle(&run.id).unwrap().is_none());
        let mut replacement = run.clone();
        replacement.status = BuildStatus::Queued;
        store::run_update(&bus, &replacement, revision)
            .await
            .unwrap();
        let now = parse_stamp("20261207T210001Z").unwrap();
        let outcome = stop(&bus, record, revision, Idle::Builder { _guard }, now, STALE)
            .await
            .unwrap();
        assert!(outcome.is_none());
        assert_eq!(
            store::run_get(&bus, &replacement.id).await.unwrap(),
            Some(replacement)
        );
    }
}
