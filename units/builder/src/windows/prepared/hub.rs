//! Serve trusted artifact builds through the kit, from one configured source.
use super::{BuilderRoot, Directory, HubRun, Inspect, Source, fetch, inspect, start};
use crate::windows_hub::{self, Backend};
use anyhow::{Context, Result, ensure};
use futures::future::Either;
use hgl_ai_kit::{
    UtcClock,
    hub::nats::NatsHub,
    service::scm,
    settings::{self, ConfigError, HubSettings},
    way,
    windows::job,
};
use serde::Deserialize;
use serde_json::Value;
use std::{
    ffi::OsStr,
    fs::File,
    io::{BufRead, ErrorKind, Read, Write},
    num::NonZeroU32,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, Once},
};

#[derive(Deserialize)]
struct Settings {
    host: String,
    root: PathBuf,
    repo: String,
    unit: String,
    source: String,
    #[serde(flatten)]
    width: StepWidth,
}

#[derive(Deserialize)]
struct StepWidth {
    step_jobs: Option<NonZeroU32>,
}

impl StepWidth {
    fn jobs(&self) -> usize {
        self.step_jobs
            .map_or(crate::powershell::DEFAULT_STEP_JOBS, |jobs| {
                jobs.get() as usize
            })
    }
}

/// The owner retains the last valid ceiling when a host-file read fails.
pub(in crate::windows) struct LiveStepWidth {
    path: Option<PathBuf>,
    explicit: bool,
    jobs: usize,
}

impl LiveStepWidth {
    pub(in crate::windows) fn new() -> Self {
        Self::seeded(crate::powershell::DEFAULT_STEP_JOBS)
    }

    pub(super) fn seeded(jobs: usize) -> Self {
        let explicit = std::env::var_os(settings::HOST_FILE_ENV).is_some_and(|v| !v.is_empty());
        Self {
            path: settings::process_path().ok(),
            explicit,
            jobs,
        }
    }

    pub(in crate::windows) fn reread(&mut self) -> usize {
        if let Some(path) = &self.path {
            match read_step_width(path) {
                Ok(width) => self.jobs = width.jobs(),
                Err(ConfigError::Read { source, .. })
                    if !self.explicit && source.kind() == ErrorKind::NotFound => {}
                Err(error) => {
                    tracing::warn!(%error, step_jobs = self.jobs, "keeping Windows step ceiling")
                }
            }
        }
        self.jobs
    }

    pub(super) fn jobs(&self) -> usize {
        self.jobs
    }
}

fn read_step_width(path: &Path) -> Result<StepWidth, ConfigError> {
    let text = std::fs::read_to_string(path).map_err(|source| ConfigError::Read {
        path: path.into(),
        source,
    })?;
    if text.trim().is_empty() {
        return Err(ConfigError::Invalid("empty host settings".into()));
    }
    settings::parse_at(&text, path, "builder")
}

const STEP_WIDTH_FILE: &str = "step-width";

// The hub worker holds builder.lock through owner completion, so the
// standby reads this file only after the active service has drained.
fn restore_step_width(root: &Directory, width: &mut LiveStepWidth) {
    match read_saved_step_width(root) {
        Ok(Some(jobs)) => width.jobs = jobs,
        Ok(None) => {}
        Err(error) => tracing::warn!(%error, "cannot read saved Windows step ceiling"),
    }
}

fn read_saved_step_width(root: &Directory) -> Result<Option<usize>> {
    let file = match root.read(STEP_WIDTH_FILE) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let mut text = String::new();
    file.take(32).read_to_string(&mut text)?;
    Ok(Some(text.trim().parse::<NonZeroU32>()?.get() as usize))
}

fn remember_step_width(root: &Directory, jobs: usize) {
    if let Err(error) = save_step_width(root, jobs) {
        tracing::warn!(%error, step_jobs = jobs, "cannot save Windows step ceiling");
    }
}

fn save_step_width(root: &Directory, jobs: usize) -> Result<()> {
    let mut file = tempfile::NamedTempFile::new_in(root.path())?;
    writeln!(file, "{jobs}")?;
    file.as_file().sync_all()?;
    file.persist(root.path().join(STEP_WIDTH_FILE))
        .map_err(|error| error.error)?;
    Ok(())
}

#[test]
fn step_width_reads_the_current_host_setting() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("host.toml");
    let mut width = LiveStepWidth {
        path: Some(path.clone()),
        explicit: false,
        jobs: 8,
    };
    assert_eq!(width.reread(), 8);
    std::fs::write(&path, "[builder]\nstep_jobs = 3\n")?;
    assert_eq!(width.reread(), 3);
    std::fs::write(&path, "[builder]\nstep_jobs =")?;
    assert_eq!(width.reread(), 3);
    std::fs::write(&path, "\n  ")?;
    assert_eq!(width.reread(), 3);
    let mut next_owner = LiveStepWidth {
        path: Some(path.clone()),
        explicit: false,
        jobs: width.jobs,
    };
    assert_eq!(next_owner.reread(), 3);
    std::fs::remove_file(&path)?;
    assert_eq!(width.reread(), 3);
    std::fs::write(&path, "[builder]\nstep_jobs = 5\n")?;
    assert_eq!(width.reread(), 5);
    Ok(())
}

#[test]
fn standby_uses_the_ceiling_saved_by_the_active_service() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = Directory::open(dir.path(), false)?;
    let path = dir.path().join("host.toml");
    let mut standby = LiveStepWidth {
        path: Some(path.clone()),
        explicit: true,
        jobs: 8,
    };
    save_step_width(&root, 3)?;
    std::fs::write(&path, "")?;
    restore_step_width(&root, &mut standby);
    assert_eq!(standby.reread(), 3);
    std::fs::write(&path, "[builder]\n")?;
    assert_eq!(standby.reread(), 8);
    Ok(())
}

#[test]
fn unusable_saved_ceiling_preserves_live_settings() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = Directory::open(dir.path(), false)?;
    let path = dir.path().join("host.toml");
    let record = dir.path().join(STEP_WIDTH_FILE);
    std::fs::write(&record, "invalid")?;
    std::fs::write(&path, "[builder]\nstep_jobs = 3\n")?;
    let mut width = LiveStepWidth {
        path: Some(path),
        explicit: true,
        jobs: 8,
    };
    restore_step_width(&root, &mut width);
    assert_eq!(width.reread(), 3);
    // A directory at the record path prevents both reading and replacement.
    std::fs::remove_file(&record)?;
    std::fs::create_dir(&record)?;
    restore_step_width(&root, &mut width);
    remember_step_width(&root, width.jobs());
    assert_eq!(width.jobs(), 3);
    Ok(())
}

pub struct Native {
    program: PathBuf,
    root: Arc<BuilderRoot>,
    source: Source,
    width: Mutex<LiveStepWidth>,
    restore_width: Once,
}

impl Native {
    pub fn new(program: PathBuf, root: Arc<BuilderRoot>, source: &OsStr) -> Result<Self> {
        Ok(Self {
            program,
            root,
            source: Source::Fetch(fetch::source(source)?),
            width: Mutex::new(LiveStepWidth::new()),
            restore_width: Once::new(),
        })
    }
}

impl Backend for Native {
    fn build(&self, id: &str, head: &str, repo: &str, unit: &str) -> Result<Value> {
        crate::build::check_build_id(id)?;
        crate::revision::check_head(head)?;
        let mut width = self
            .width
            .lock()
            .map_err(|_| anyhow::anyhow!("step ceiling lock poisoned"))?;
        // A previous owner can still be draining. Its admission marker
        // commits the ID, so never repeat the checkout or any of its steps.
        if !self.root.live.path().join(id).try_exists()? {
            self.restore_width
                .call_once(|| restore_step_width(&self.root.root, &mut width));
            let seed = width.reread();
            remember_step_width(&self.root.root, seed);
            let (mut owner, _, mut output) = start(
                &self.program,
                self.root.root.path(),
                &self.source,
                id,
                None,
                Some(head.into()),
                Some(HubRun {
                    repo,
                    unit,
                    step_jobs: seed,
                    drain: job::resolve_drain_interval(),
                }),
            )?;
            ensure!(owner.wait()?.success(), "owner failed");
            // The owner sends one small completion record after publication.
            let mut line = String::new();
            output.read_line(&mut line)?;
            width.jobs = serde_json::from_str::<NonZeroU32>(&line)
                .context("invalid owner step ceiling")?
                .get() as usize;
            if width.jobs != seed {
                remember_step_width(&self.root.root, width.jobs);
            }
        }
        inspect(&self.root, id, Inspect::Hub)
    }

    fn read(&self, row: &Value, path: &str) -> Result<File> {
        let id = row["id"].as_str().context("missing build ID")?;
        crate::build::check_build_id(id)?;
        let file = Path::new(path);
        hgl_ai_kit::windows::validate(file)?;
        let step_log = path
            .strip_prefix("step-")
            .and_then(|s| s.strip_suffix(".log"))
            .is_some_and(|s| s.parse::<usize>().is_ok());
        ensure!(
            file.is_relative()
                && (step_log || path == "build.log" || path.starts_with("artifacts/")),
            "invalid result path"
        );
        let root = self.root.root.path().join("results").join(id);
        // Keep the exact publication pinned through the child open. A root
        // change must never supply a different build under a reused ID.
        let publication = Directory::open(&root, false)?;
        let mut manifest = publication.read("result.json")?;
        let local = crate::pieces::read_hub_result(&mut manifest)?;
        ensure!(
            local["verified"] == true
                && local["id"] == id
                && local["head"] == row["head"]
                && local["recipe"]["repo"] == row["repo"]
                && local["recipe"]["unit"] == row["unit"]
                && local["recipe"]["rev"] == row["recipe_rev"]
                && local["version"] == row["version"]
                && same_published_steps(&local["steps"], &row["steps"]),
            "wrong build publication"
        );
        ensure!(
            (local["status"] == "pass" && path == crate::build::ARTIFACT_INVENTORY)
                || local["steps"]
                    .as_array()
                    .is_some_and(|steps| steps.iter().any(|step| step["log"] == path
                        || (local["status"] == "pass"
                            && step["status"] == "pass"
                            && step["artifacts"]
                                .as_array()
                                .is_some_and(|a| a.iter().any(|v| v == path))))),
            "unknown output"
        );
        let dir = Directory::open(&root.join(file.parent().context("invalid file")?), false)?;
        ensure!(dir.path().starts_with(root), "outside build");
        Ok(dir.read(
            file.file_name()
                .and_then(OsStr::to_str)
                .context("invalid name")?,
        )?)
    }
}

fn same_published_steps(local: &Value, published: &Value) -> bool {
    let (Some(local), Some(published)) = (local.as_array(), published.as_array()) else {
        return false;
    };
    if local.len() != published.len() {
        return false;
    }
    local.iter().zip(published).all(|(l, p)| {
        let (Some(lo), Some(po)) = (l.as_object(), p.as_object()) else {
            return false;
        };
        let same_other_fields = lo
            .iter()
            .all(|(k, v)| k == "artifacts" || k == "artifacts_total" || po.get(k) == Some(v))
            && po
                .iter()
                .all(|(k, v)| k == "artifacts" || k == "artifacts_total" || lo.get(k) == Some(v));
        if !same_other_fields {
            return false;
        }
        let (Some(la), Some(pa)) = (
            lo.get("artifacts").and_then(Value::as_array),
            po.get("artifacts").and_then(Value::as_array),
        ) else {
            return false;
        };
        match po.get("artifacts_total") {
            None => lo.get("artifacts_total").is_none() && la == pa,
            Some(total) => {
                total.as_u64() == Some(la.len() as u64)
                    && pa.len() < la.len()
                    && la[..pa.len()] == pa[..]
            }
        }
    })
}

fn progress() {
    if let Err(error) = scm::progress() {
        tracing::warn!(%error, "cannot report builder progress to SCM");
    }
}

/// Fence admission while invalidating the checkpoint for an older writer.
pub fn prepare_rollback() -> Result<()> {
    let path = settings::process_path()?;
    let cfg: Settings = settings::load_from(&path, "builder")?;
    let server: HubSettings = settings::load_from(&path, "hub")?;
    let root = BuilderRoot::open(&cfg.root)?;
    let _lead = root
        .try_lead()?
        .context("stop both services before rollback")?;
    tokio::runtime::Runtime::new()?.block_on(async {
        let hub =
            NatsHub::connect(&server.url, &server.credential_path()?, Arc::new(UtcClock)).await?;
        windows_hub::prepare_rollback(&hub, &cfg.host).await
    })
}

pub fn serve(stop: Option<scm::Stop>) -> Result<()> {
    let path = settings::process_path()?;
    let cfg: Settings = settings::load_from(&path, "builder")?;
    let server: HubSettings = settings::load_from(&path, "hub")?;
    let root = Arc::new(BuilderRoot::open(&cfg.root)?);
    let mut backend = Native::new(std::env::current_exe()?, root.clone(), cfg.source.as_ref())?;
    backend.width = Mutex::new(LiveStepWidth::seeded(cfg.width.jobs()));
    tokio::runtime::Runtime::new()?.block_on(async {
        let stop = match stop {
            Some(stop) => Either::Left(async move { stop.recv().await }),
            None => {
                let mut handover = tokio::signal::windows::ctrl_break()?;
                let mut interrupt = tokio::signal::windows::ctrl_c()?;
                Either::Right(async move {
                    tokio::select! {
                        _ = handover.recv() => (),
                        _ = interrupt.recv() => (),
                    }
                })
            }
        };
        progress();
        let hub =
            NatsHub::connect(&server.url, &server.credential_path()?, Arc::new(UtcClock)).await?;
        progress();
        let (service, worker) = windows_hub::start(
            Arc::new(hub),
            &cfg.host,
            &cfg.repo,
            &cfg.unit,
            backend,
            way::boot().context("cannot read boot")?,
            crate::waits::Live::of(path),
        )
        .await?;
        // Waiting must not block the runtime or prevent a standby from
        // stopping. The hub remains available while either owner drains.
        let (send, lead) = tokio::sync::oneshot::channel();
        std::thread::Builder::new().spawn(move || {
            let lock = root.root.lock("builder.lock", true);
            drop(send.send(lock));
        })?;
        let lock = async { lead.await??.context("missing builder lock") };
        worker.serve(service, lock, stop, progress).await
    })
}
