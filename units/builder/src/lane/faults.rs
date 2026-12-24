//! What a build met in main, until the sender has told it (hgl-ai#4453). It is a file of
//! this builder, as the log and the final summary beside which it is written are: whole,
//! however long, and there after a restart, whatever the hub does meanwhile.
use super::{Landed, Lane, Prepared};
use crate::driver::known::Fault;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs,
    io::{ErrorKind, Write as _},
    path::PathBuf,
};

/// The longest message of a finding: escaped, it still fits what an event may show.
const MESSAGE: usize = hgl_ai_kit::hub::nats::MAX_MESSAGE_BYTES / 64;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Met {
    pub repo: String,
    pub step: String,
    /// The commit of main that the change starts from. It has the findings.
    pub main: String,
    pub judge: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub program: Option<Landed>,
    /// All of them, each as an event tells it.
    pub findings: Vec<Value>,
}

/// A finding as an event tells it.
fn told(finding: &Value) -> Value {
    let message = finding["message"].as_str().unwrap_or_default();
    let mut message = crate::redact::redact(message);
    while message.len() > MESSAGE {
        message.pop();
    }
    let mut told = json!({"rule":finding["rule"],"file":finding["file"],"message":message});
    if !finding["line"].is_null() {
        told["line"] = finding["line"].clone();
    }
    told
}

impl Lane {
    fn met_file(&self, build: &str) -> PathBuf {
        self.cfg.root.join("faults").join(build)
    }

    /// Save what the steps of `job` met. A build that cannot has no result, as without its
    /// final summary.
    pub(super) fn save_met(&self, job: &Prepared) -> Result<()> {
        let Some(main) = &job.opts.main else {
            return Ok(());
        };
        let faults = std::mem::take(&mut *main.met.lock().unwrap());
        if faults.is_empty() {
            return Ok(());
        }
        let of = |Fault { step, findings }| Met {
            repo: job.meta.repo.clone(),
            step,
            main: main.commit.clone(),
            judge: main.judge.clone(),
            program: main.program.clone(),
            findings: findings.iter().map(told).collect(),
        };
        let met: Vec<_> = faults.into_iter().map(of).collect();
        let path = self.met_file(&job.meta.id);
        let dir = path.parent().context("no directory of faults")?;
        fs::create_dir_all(dir)?;
        let mut file = tempfile::NamedTempFile::new_in(dir)?;
        file.write_all(&serde_json::to_vec(&met)?)?;
        file.as_file().sync_all()?;
        file.persist(&path)?;
        Ok(fs::File::open(dir)?.sync_all()?)
    }

    /// The builds whose faults are not told yet, the oldest first.
    pub(crate) fn met_builds(&self) -> Result<Vec<String>> {
        let entries = match fs::read_dir(self.cfg.root.join("faults")) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            entries => entries?,
        };
        let mut builds = Vec::new();
        for entry in entries {
            // A write that was cut short has another name.
            if let Ok(name) = entry?.file_name().into_string()
                && crate::build::check_build_id(&name).is_ok()
            {
                builds.push(name);
            }
        }
        builds.sort();
        Ok(builds)
    }

    pub(crate) fn has_met(&self, build: &str) -> bool {
        self.met_file(build).exists()
    }

    pub(crate) fn met(&self, build: &str) -> Result<Vec<Met>> {
        Ok(serde_json::from_slice(&fs::read(self.met_file(build))?)?)
    }

    /// The hub has the faults of the build.
    pub(crate) fn forget_met(&self, build: &str) -> Result<()> {
        match fs::remove_file(self.met_file(build)) {
            Err(e) if e.kind() != ErrorKind::NotFound => Err(e.into()),
            _ => Ok(()),
        }
    }
}
