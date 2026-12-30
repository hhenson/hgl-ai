//! Serve trusted artifact builds through the kit, from one configured source.
use super::{BuilderRoot, Directory, Inspect, Source, fetch, inspect, start};
use crate::windows_hub::{self, Backend};
use anyhow::{Context, Result, ensure};
use futures::future::Either;
use hgl_ai_kit::{
    UtcClock,
    hub::nats::NatsHub,
    service::scm,
    settings::{self, ConfigError, HubSettings},
    way,
};
use serde::Deserialize;
use serde_json::Value;
use std::{
    ffi::OsStr,
    fs::File,
    io::{BufRead, ErrorKind},
    num::NonZeroU32,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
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
            match settings::load_from::<StepWidth>(path, "builder") {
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

pub struct Native {
    program: PathBuf,
    root: Arc<BuilderRoot>,
    source: Source,
    width: Mutex<LiveStepWidth>,
}

impl Native {
    pub fn new(program: PathBuf, root: Arc<BuilderRoot>, source: &OsStr) -> Result<Self> {
        Ok(Self {
            program,
            root,
            source: Source::Fetch(fetch::source(source)?),
            width: Mutex::new(LiveStepWidth::new()),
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
            let seed = width.reread();
            let (mut owner, _, mut output) = start(
                &self.program,
                self.root.root.path(),
                &self.source,
                id,
                None,
                Some(head.into()),
                Some((repo, unit, seed)),
            )?;
            ensure!(owner.wait()?.success(), "owner failed");
            // The owner sends one small completion record after publication.
            let mut line = String::new();
            output.read_line(&mut line)?;
            width.jobs = serde_json::from_str::<NonZeroU32>(&line)
                .context("invalid owner step ceiling")?
                .get() as usize;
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
                && local["steps"] == row["steps"],
            "wrong build publication"
        );
        ensure!(
            local["steps"]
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

fn progress() {
    if let Err(error) = scm::progress() {
        tracing::warn!(%error, "cannot report builder progress to SCM");
    }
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
