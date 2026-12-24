//! A control seat's turn on a task without the task's tree: no checkout, no round end and
//! no handoff. Its run starts in an empty private directory.
use crate::{
    Env, Git, Trees,
    job::Job,
    launch::{self, Run},
    note_send::TurnHandler,
    prepared, record,
    redact::single_line,
    run_lock::{Idle, RunLock},
    soft_limit::Control,
    turn::{claim_lock, fail},
    work::WorkRecord,
};
use anyhow::Result;
use serde_json::{Value, json};
use std::{
    fs::{File, Permissions},
    io::Write,
    os::unix::fs::PermissionsExt as _,
    path::PathBuf,
};

pub struct Bare {
    _claim: File,
    _private: tempfile::TempDir,
    cwd: PathBuf,
    draft: record::Draft,
}

impl Bare {
    pub async fn take(env: &Env, j: &Job) -> Result<(Self, Idle)> {
        // Not the key of the task's tree: a worker can have its turn there meanwhile.
        let seat = j.seat["name"].as_str().unwrap_or_default();
        let key = format!("{}={}={}={seat}", j.binding.host, j.repo(), j.issue());
        let claim = claim_lock(env, &key)?;
        let idle = RunLock::new(env, &key)?.settle().await?;
        let private = tempfile::Builder::new()
            .permissions(Permissions::from_mode(0o700))
            .tempdir()?;
        let cwd = private.path().canonicalize()?;
        let bare = Self {
            _claim: claim,
            _private: private,
            cwd,
            draft: record::Draft::new(j),
        };
        Ok((bare, idle))
    }

    /// Ask the bridge for leave to act. Some: the result of a turn that may not.
    pub async fn refused(
        &self,
        j: &Job,
        control: &mut Control<'_>,
        session: &str,
    ) -> Option<Value> {
        let prepared = prepared::request((&j.turn_id, j.binding.number), false, None, session);
        let refused = control.prepare(&prepared).await.denied();
        let mut result = json!({"outcome":"clean","messages":[]});
        if let Some((why, ending)) = control.ended() {
            fail(j, &mut result, &why, Some(ending));
        } else {
            result["outcome"] = "prep-failed".into();
            result["why"] = json!(single_line(&refused?, 512));
        }
        Some(result)
    }

    /// The model's run, and the result of the turn so far.
    pub async fn run(
        &self,
        env: &Env,
        j: &Job,
        prompt: String,
        idle: Idle,
        out: &mut dyn Write,
        control: &mut Control<'_>,
    ) -> (Value, Run) {
        // The handler of every turn has a checkout. This one's is the empty directory, and
        // no operation that would use it as one is open to the seat.
        let trees = Trees::new(self.cwd.clone(), Git::default());
        let handler = TurnHandler {
            job: j,
            trees: &trees,
            dir: &self.cwd,
            scope: None,
            kept: &WorkRecord::default(),
            out: Default::default(),
        };
        let mut result = json!({"outcome":"clean","messages":[]});
        let mut run = Run::default();
        let launched = launch::launch(
            env, &handler, &self.cwd, prompt, idle, out, control, &mut run,
        );
        if let Err(e) = launched.await {
            run.failed(e);
        }
        if let Some(why) = &run.error {
            fail(j, &mut result, why, run.ending.take());
        } else if run.quota {
            result["outcome"] = json!("quota");
            result["why"] = json!("allowance spent");
        }
        if let Some(proof) = run.proof.take() {
            result["run"] = proof;
        }
        if run.launched {
            result["messages"] = json!([record::usage(j, &run)]);
        }
        (result, run)
    }

    pub fn finish(self, j: &Job, mut result: Value, run: Option<&Run>) -> Value {
        let ran = run.filter(|r| r.launched);
        result["record"] = self.draft.finish(j, &result, "", &self.cwd, ran);
        result
    }
}
