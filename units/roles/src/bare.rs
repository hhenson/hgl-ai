//! A control seat's turn without a tree, on a task or on none: no checkout, no round end and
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
    path::{Path, PathBuf},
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
        // Without a task the repository in it is empty, so it is no task's.
        let seat = j.seat["name"].as_str().unwrap_or_default();
        let key = format!("{}={seat}", j.key());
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
        stopped(j, control, refused)
    }

    /// The model's run, and the result of the turn so far. What the seat said to the owner
    /// goes out whatever became of the run, as a worker's does: the seat has the ids.
    pub async fn run(
        &self,
        env: &Env,
        j: &Job,
        prompt: String,
        idle: Idle,
        out: &mut dyn Write,
        control: &mut Control<'_>,
    ) -> (Value, Run) {
        let run = run_apart(env, j, &self.cwd, prompt, idle, out, control);
        let (mut result, run, mut messages) = run.await;
        if let Some(usage) = result["messages"].as_array_mut() {
            messages.append(usage);
        }
        result["messages"] = json!(messages);
        (result, run)
    }

    pub fn finish(self, j: &Job, mut result: Value, run: Option<&Run>) -> Value {
        let ran = run.filter(|r| r.launched);
        result["record"] = self.draft.finish(j, &result, "", &self.cwd, ran);
        if let Some(run) = ran {
            crate::record::worker_message(j, &mut result, run);
        }
        result
    }
}

/// The result of a turn that goes no further: the controller ended it, or `refused` says why.
pub fn stopped(j: &Job, control: &Control<'_>, refused: Option<String>) -> Option<Value> {
    let mut result = json!({"outcome":"clean","messages":[]});
    if let Some((why, ending)) = control.ended() {
        fail(j, &mut result, &why, Some(ending));
    } else {
        result["outcome"] = "prep-failed".into();
        result["why"] = json!(single_line(&refused?, 512));
    }
    Some(result)
}

/// The run of a turn that has no checkout, in the private directory `cwd`: the turn's
/// result without its record, the run, and what the run gave to send.
pub async fn run_apart(
    env: &Env,
    j: &Job,
    cwd: &Path,
    prompt: String,
    idle: Idle,
    out: &mut dyn Write,
    control: &mut Control<'_>,
) -> (Value, Run, Vec<Value>) {
    let mut result = json!({"outcome":"clean","messages":[]});
    // The handler of every turn has a checkout. This one's is the private directory, and no
    // operation that would use it as one is open to these roles.
    let mut trees = Trees::new(cwd.to_owned(), Git::default());
    // The deputy's links into a repository are looked up on the forge.
    trees.git.under(control.stop.clone());
    let kept = WorkRecord::default();
    let handler = TurnHandler {
        env,
        job: j,
        trees: &trees,
        dir: cwd,
        start: None,
        scope: None,
        tests: None,
        debug: None,
        kept: &kept,
        out: Default::default(),
    };
    let mut run = Run::default();
    let launched = launch::launch(env, &handler, cwd, prompt, idle, out, control, &mut run);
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
    let sent = handler.out.into_inner().messages;
    (result, run, sent)
}
