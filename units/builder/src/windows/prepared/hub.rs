//! Serve trusted artifact builds through the kit, from one configured source.
use super::{BuilderRoot, Directory, Inspect, Source, fetch, inspect, start};
use crate::windows_hub::{self, Backend};
use anyhow::{Context, Result, ensure};
use hgl_ai_kit::{
    UtcClock,
    hub::nats::NatsHub,
    settings::{self, HubSettings},
    way,
};
use serde::Deserialize;
use serde_json::Value;
use std::{
    ffi::OsStr,
    fs::File,
    path::{Path, PathBuf},
    sync::Arc,
};

#[derive(Deserialize)]
struct Settings {
    host: String,
    root: PathBuf,
    repo: String,
    unit: String,
    source: String,
}

pub struct Native {
    program: PathBuf,
    root: Arc<BuilderRoot>,
    source: Source,
}

impl Native {
    pub fn new(program: PathBuf, root: Arc<BuilderRoot>, source: &OsStr) -> Result<Self> {
        Ok(Self {
            program,
            root,
            source: Source::Fetch(fetch::source(source)?),
        })
    }
}

impl Backend for Native {
    fn build(&self, id: &str, head: &str, repo: &str, unit: &str) -> Result<Value> {
        crate::build::check_build_id(id)?;
        crate::revision::check_head(head)?;
        // A previous owner can still be draining. Its admission marker
        // commits the ID, so never repeat the checkout or any of its steps.
        if !self.root.live.path().join(id).try_exists()? {
            let (mut owner, _) = start(
                &self.program,
                self.root.root.path(),
                &self.source,
                id,
                None,
                Some(head.into()),
                Some((repo, unit)),
            )?;
            ensure!(owner.wait()?.success(), "owner failed");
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

pub fn serve() -> Result<()> {
    let path = settings::process_path()?;
    let cfg: Settings = settings::load_from(&path, "builder")?;
    let server: HubSettings = settings::load_from(&path, "hub")?;
    let root = Arc::new(BuilderRoot::open(&cfg.root)?);
    let backend = Native::new(std::env::current_exe()?, root.clone(), cfg.source.as_ref())?;
    tokio::runtime::Runtime::new()?.block_on(async {
        let mut handover = tokio::signal::windows::ctrl_break()?;
        let mut interrupt = tokio::signal::windows::ctrl_c()?;
        let hub =
            NatsHub::connect(&server.url, &server.credential_path()?, Arc::new(UtcClock)).await?;
        let (mut service, worker) = windows_hub::start(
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
        let _lead = tokio::select! {
            held=lead=>held??.context("missing builder lock")?,
            _=handover.recv()=>return Ok(service.stop().await?),
            _=interrupt.recv()=>return Ok(service.stop().await?),
            _=service.wait(|_|false)=>return Ok(service.join().await?),
        };
        let drain = worker.handover();
        let mut jobs = tokio::spawn(worker.run());
        let joined = tokio::select! {
            _=handover.recv()=>false,
            _=interrupt.recv()=>false,
            _=service.wait(|_|false)=>true,
            result=&mut jobs=>{ service.stop().await?; return result?; }
        };
        drain();
        jobs.await??;
        if joined {
            service.join().await?;
        } else {
            service.stop().await?;
        }
        Ok(())
    })
}
