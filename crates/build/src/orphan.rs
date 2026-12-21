//! Reconcile a run only on the host that can account for its execution.

use std::collections::BTreeSet;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{DateTime, Utc};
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

#[derive(Debug, thiserror::Error)]
pub enum ForegroundRegistrationError {
    #[error("build id is in use")]
    Busy,
    #[error(transparent)]
    Io(#[from] io::Error),
}

impl ForegroundRun {
    pub fn register(config: &Config, id: &str) -> Result<Self, ForegroundRegistrationError> {
        Self::register_at(&registry(&config.data_dir().map_err(io::Error::other)?), id)
    }

    pub fn register_in_tree(tree: &Path, id: &str) -> Result<Self, ForegroundRegistrationError> {
        Self::register_at(&tree_registry(tree), id)
    }

    fn register_at(dir: &Path, id: &str) -> Result<Self, ForegroundRegistrationError> {
        let run = Self::try_idle(dir, id)?.ok_or(ForegroundRegistrationError::Busy)?;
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

fn tree_registry(tree: &Path) -> PathBuf {
    tree.join("build-logs/.live")
}

pub(crate) struct ForegroundIdle {
    guards: Vec<ForegroundRun>,
}

pub(crate) struct Foreground {
    host: String,
    data: PathBuf,
    work: PathBuf,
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
        })
    }

    fn owns(&self, run: &Summary) -> bool {
        !run.builder_job
            && run.host == self.host
            && run.proxy.is_none()
            && run.executor == "local"
            && Some(run.platform) == Platform::current()
    }

    fn idle(&self, run: &Summary, log_root: Option<&Path>) -> Option<ForegroundIdle> {
        if !self.owns(run) {
            return None;
        }
        let host = registry(&self.data);
        let mut guards = Vec::new();
        for root in std::iter::once(host.clone()).chain(
            self.seat_trees(run)
                .ok()?
                .into_iter()
                .map(|dir| tree_registry(&dir)),
        ) {
            if let Some(guard) = lock_marker(&root, &run.id).ok()? {
                guards.push(guard);
            }
        }
        // An existing marker can be checked in place, even if the seat cannot write the
        // host data directory. Use the host lock for a legacy PID without a marker.
        if guards.is_empty() {
            guards.push(ForegroundRun::try_idle(&host, &run.id).ok()??);
        }
        let mut proved = false;
        for guard in &guards {
            let evidence = guard.lock.read(crate::log::MAX_STATUS + 1).ok()?;
            if evidence.is_empty() {
                continue;
            }
            if evidence == run.started_at && parse_stamp(&evidence).is_some()
                || serde_json::from_str::<Summary>(&evidence)
                    .is_ok_and(|saved| crate::log::same_foreground(&saved, run))
            {
                proved = true;
            } else {
                return None;
            }
        }
        if proved || self.pid(run, log_root).is_some_and(process_gone) {
            return Some(ForegroundIdle { guards });
        }
        for guard in guards {
            guard.forget();
        }
        None
    }

    fn seat_trees(&self, run: &Summary) -> io::Result<Vec<PathBuf>> {
        let Some(seat) = run.requester.as_deref().and_then(|s| Seat::new(s).ok()) else {
            return Ok(Vec::new());
        };
        let entries = match std::fs::read_dir(self.work.join(seat.as_str())) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        let mut trees = Vec::new();
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name();
            if entry.file_type()?.is_dir()
                && name
                    .to_str()
                    .is_some_and(|task| task == INBOX || parse_task_dir_name(task).is_some())
            {
                trees.push(entry.path());
            }
        }
        Ok(trees)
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
        self.seat_trees(run).ok()?.into_iter().find_map(|tree| {
            retained(
                &self.work,
                &tree
                    .strip_prefix(&self.work)
                    .ok()?
                    .join("build-logs")
                    .join(id),
            )
        })
    }
}

fn io_error(e: io::Error) -> StoreError {
    StoreError::Other(e.to_string())
}

/// Absence is distinct from a marker that is locked or inaccessible.
fn lock_marker(root: &Path, id: &str) -> Result<Option<ForegroundRun>, StoreError> {
    let path = root.join(id);
    match FileLock::try_lock_existing(&path).map_err(io_error)? {
        Some(lock) if lock.is_at(&path) => Ok(Some(ForegroundRun { lock, path })),
        _ if matches!(std::fs::symlink_metadata(&path), Err(e) if e.kind() == io::ErrorKind::NotFound) => {
            Ok(None)
        }
        _ => Err(StoreError::Other(format!(
            "foreground marker for {id} is held or changed"
        ))),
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

impl Builder<'_> {
    async fn owns(&self, bus: &Bus, run: &Summary) -> Result<bool, StoreError> {
        if run.host != self.label || run.proxy.as_deref() != self.proxy {
            return Ok(false);
        }
        if run.builder_job || crate::service::has_request(&self.logs.join(&run.id), run) {
            return Ok(true);
        }
        for entry in bus.build_history(&run_key(&run.id)).await? {
            if serde_json::from_slice::<Summary>(&entry.value).is_ok_and(|queued| {
                queued.id == run.id
                    && queued.host == run.host
                    && queued.proxy == run.proxy
                    && queued.repo == run.repo
                    && queued.head == run.head
                    && queued.base == run.base
                    && queued.status == BuildStatus::Queued
            }) {
                return Ok(true);
            }
        }
        Ok(false)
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
    Foreground(ForegroundIdle),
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
    Ok(foreground
        .and_then(|owner| owner.idle(run, log_root))
        .map(Idle::Foreground))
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
    // Its process is gone, and any step pool wait with it (hgl-ai#2904).
    run.admission = None;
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
            if let Idle::Foreground(idle) = idle {
                for guard in idle.guards {
                    guard.forget();
                }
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

fn local_ids(root: &Path) -> io::Result<Vec<String>> {
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut ids = Vec::new();
    for entry in entries {
        if let Ok(id) = entry?.file_name().into_string()
            && check_build_id(&id).is_ok()
        {
            ids.push(id);
        }
    }
    Ok(ids)
}

fn retire_empty_marker(root: &Path, id: &str) -> Result<bool, StoreError> {
    let path = root.join(id);
    let Some(lock) = FileLock::try_lock_existing(&path).map_err(io_error)? else {
        return Ok(false);
    };
    // A supervisor records its start under this lock before any active hub write.
    // Keep nonempty stamps even when the write has yet to reach JetStream.
    if lock.is_at(&path) && lock.read(1).map_err(io_error)?.is_empty() {
        ForegroundRun { lock, path }.forget();
        return Ok(true);
    }
    Ok(false)
}

/// Reconcile foreground runs recorded by the host, including runs with custom log roots.
pub async fn stop_registered_runs(bus: &Bus, config: &Config) -> Result<(), StoreError> {
    let owner = Foreground::new(config)?;
    let root = registry(&owner.data);
    for id in local_ids(&root).map_err(io_error)? {
        if !retire_empty_marker(&root, &id)? {
            reconcile(bus, &owner, None, &id, None).await?;
        }
    }
    Ok(())
}

/// Reconcile a tree's registered runs and legacy logs under its turn lock.
pub async fn stop_tree_runs(
    bus: &Bus,
    config: &Config,
    seat: &Seat,
    tree: &Path,
) -> Result<(), StoreError> {
    let owner = Foreground::new(config)?;
    let logs = tree.join("build-logs");
    let root = tree_registry(tree);
    let mut ids: BTreeSet<_> = local_ids(&logs).map_err(io_error)?.into_iter().collect();
    let mut failure = None;
    let mut record_failure = |err| {
        // The CLI can fall back to offline retention for hub errors. A local
        // failure must still prevent removal when the scan encounters both.
        if failure.is_none()
            || matches!(failure, Some(StoreError::Bus(_))) && !matches!(err, StoreError::Bus(_))
        {
            failure = Some(err);
        }
    };
    match local_ids(&root) {
        Ok(markers) => {
            for id in markers {
                match retire_empty_marker(&root, &id) {
                    Ok(true) => {}
                    Ok(false) => {
                        ids.insert(id);
                    }
                    Err(e) => record_failure(e),
                }
            }
        }
        Err(e) => record_failure(io_error(e)),
    }
    for id in ids {
        if let Err(e) = reconcile(bus, &owner, Some(seat), &id, Some(&logs)).await {
            record_failure(e);
        }
    }
    failure.map_or(Ok(()), Err)
}

async fn reconcile(
    bus: &Bus,
    owner: &Foreground,
    seat: Option<&Seat>,
    id: &str,
    logs: Option<&Path>,
) -> Result<(), StoreError> {
    // One in-flight progress write may arrive after the process died. Check that
    // newer revision as well. Keep the evidence if a second writer races us.
    for _ in 0..2 {
        let Some((record, revision)) = read(bus, id).await? else {
            if let Some(logs) = logs {
                retain_marker(&logs.join(".live"), &registry(&owner.data), id)?;
            }
            return Ok(());
        };
        let run = &record.summary;
        if !owner.owns(run)
            || seat.is_some_and(|seat| run.requester.as_deref() != Some(seat.as_str()))
            || record.completion.is_some()
            || awaiting_publication(run)
        {
            return Ok(());
        }
        if !active(run.status) {
            if run.status.is_final()
                && let Some(idle) = owner.idle(run, logs)
            {
                for guard in idle.guards {
                    guard.forget();
                }
            }
            return Ok(());
        }
        let Some(guard) = owner.idle(run, logs) else {
            return if logs.is_some() {
                Err(StoreError::Other(format!(
                    "cannot confirm local build {id} is gone"
                )))
            } else {
                Ok(())
            };
        };
        if stop(
            bus,
            record,
            revision,
            Idle::Foreground(guard),
            Utc::now(),
            STALE,
        )
        .await?
        .is_some()
        {
            return Ok(());
        }
    }
    Err(StoreError::Other(format!(
        "build {id} changed during cleanup; retry"
    )))
}

/// Keep evidence from a local tree when the operator salvages it during a hub outage.
/// A persisted observation of a dead PID remains valid if the PID is later reused.
pub fn retain_tree_runs(config: &Config, seat: &Seat, tree: &Path) -> Result<(), StoreError> {
    let owner = Foreground::new(config)?;
    let logs = tree.join("build-logs");
    let root = tree_registry(tree);
    let host = registry(&owner.data);
    for id in local_ids(&root).map_err(io_error)? {
        retain_marker(&root, &host, &id)?;
    }
    for id in local_ids(&logs).map_err(io_error)? {
        if let Some((saved, pid)) =
            crate::log::retained_foreground(&logs, Path::new(&id)).map_err(io_error)?
            && saved.id == id
            && owner.owns(&saved)
            && saved.requester.as_deref() == Some(seat.as_str())
            && parse_stamp(&saved.started_at).is_some()
            && process_gone(pid)
        {
            let guard = ForegroundRun::try_idle(&host, &id)
                .map_err(io_error)?
                .ok_or_else(|| {
                    StoreError::Other(format!(
                        "cannot retain legacy evidence for build {id}: marker is held"
                    ))
                })?;
            let previous = guard
                .lock
                .read(crate::log::MAX_STATUS + 1)
                .map_err(io_error)?;
            if previous.is_empty() {
                let evidence = serde_json::to_vec(&crate::summary::bounded(&saved))
                    .map_err(|e| StoreError::Other(e.to_string()))?;
                guard.lock.rewrite(&evidence).map_err(io_error)?;
            } else if previous != saved.started_at
                && !serde_json::from_str::<Summary>(&previous)
                    .is_ok_and(|record| crate::log::same_foreground(&record, &saved))
            {
                return Err(StoreError::Other(format!(
                    "different recorded invocation for build {id}"
                )));
            }
        }
    }
    Ok(())
}

fn retain_marker(root: &Path, host: &Path, id: &str) -> Result<(), StoreError> {
    let Some(source) = lock_marker(root, id)? else {
        return Ok(());
    };
    let stamp = source.lock.read(17).map_err(io_error)?;
    if stamp.is_empty() {
        source.forget();
        return Ok(());
    }
    if parse_stamp(&stamp).is_none() {
        return Err(StoreError::Other(format!(
            "invalid foreground marker for {id}"
        )));
    }
    let dest = ForegroundRun::try_idle(host, id)
        .map_err(io_error)?
        .ok_or_else(|| StoreError::Other(format!("cannot retain foreground marker for {id}")))?;
    let previous = dest.lock.read(17).map_err(io_error)?;
    if previous.is_empty() {
        dest.lock.rewrite(stamp.as_bytes()).map_err(io_error)?;
    } else if previous != stamp {
        return Err(StoreError::Other(format!(
            "different recorded invocation for build {id}"
        )));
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

    #[cfg(feature = "integration-tests")]
    #[tokio::test]
    async fn tree_cleanup_rechecks_a_run_after_losing_its_stop_revision() {
        let hub = hgl_ai_test_hub::TestHub::start();
        let bus = Bus::connect_url(hub.url(), None).await.unwrap();
        bus.provision().await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let cfg = &mut Config::new("lab1");
        cfg.paths.data_dir = dir.path().join("data").display().to_string();
        cfg.paths.work_root = dir.path().join("work").display().to_string();
        let seat = Seat::new("w1").unwrap();
        let tree = dir.path().join("work/w1/demo-1");
        let mut run = run();
        run.requester = Some(seat.to_string());
        let logs = tree.join("build-logs").join(&run.id);
        store::write_status(&logs, &run).unwrap();
        std::fs::write(logs.join("pid"), i32::MAX.to_string()).unwrap();
        store::run_put(&bus, &run).await.unwrap();

        let paused = bus.pause_write_fixture(&run_key(&run.id), 0);
        let race = async {
            paused.wait().await;
            run.wall_ms = 21;
            store::run_put(&bus, &run).await.unwrap();
            paused.wait().await;
        };
        let (result, ()) = tokio::join!(stop_tree_runs(&bus, cfg, &seat, &tree), race);
        result.unwrap();
        let saved = store::run_get(&bus, &run.id).await.unwrap().unwrap();
        assert!(is_orphan_stop(&saved));
        assert_eq!(saved.wall_ms, 21);
        store::run_put_foreground_progress(&bus, &run)
            .await
            .unwrap();
        assert_eq!(store::run_get(&bus, &run.id).await.unwrap(), Some(saved));
    }

    #[cfg(feature = "integration-tests")]
    #[tokio::test]
    async fn tree_cleanup_retires_unstarted_markers_and_keeps_stamps_without_rows() {
        let hub = hgl_ai_test_hub::TestHub::start();
        let bus = Bus::connect_url(hub.url(), None).await.unwrap();
        bus.provision().await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = Config::new("lab1");
        cfg.paths.data_dir = dir.path().join("data").display().to_string();
        cfg.paths.work_root = dir.path().join("work").display().to_string();
        let seat = Seat::new("w1").unwrap();
        let tree = dir.path().join("work/w1/demo-1");
        let mut run = run();
        run.requester = Some(seat.to_string());
        let empty = "20261207-180002-bbbbbb";
        ForegroundRun::register_in_tree(&tree, empty).unwrap();
        ForegroundRun::register_in_tree(&tree, &run.id)
            .unwrap()
            .record_start(&run)
            .unwrap();

        stop_tree_runs(&bus, &cfg, &seat, &tree).await.unwrap();
        assert!(!tree_registry(&tree).join(empty).exists());
        assert!(tree_registry(&tree).join(&run.id).is_file());

        store::run_put_foreground_progress(&bus, &run)
            .await
            .unwrap();
        stop_tree_runs(&bus, &cfg, &seat, &tree).await.unwrap();
        assert!(!tree_registry(&tree).join(&run.id).exists());
        assert!(is_orphan_stop(
            &store::run_get(&bus, &run.id).await.unwrap().unwrap()
        ));
    }
}
