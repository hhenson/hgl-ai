//! The lock, checkout, launch and completion of one task turn.
use crate::{
    Env, Git, TaskFile, Trees, check_head,
    job::Job,
    launch::{self, Run},
    note_checks::passing_head,
    note_send::{self, TurnHandler},
    prompt, record,
    redact::single_line,
    run_lock::{Idle, RunLock},
    work::{self, Rules, Stamp, Until},
};
use anyhow::{Context as _, Result, ensure};
use serde_json::{Value, json};
use std::{fs::File, io::Write, os::unix::fs::OpenOptionsExt, path::PathBuf};

// Tree admits the same user again for crash recovery. Fence concurrent
// deliveries before make, including the interval after the checkout lock
// drops but before free returns. Use the bridge account's state directory,
// independent of the invocation's cwd, request path or temporary directory.
pub(crate) fn claim_lock(env: &Env, key: &str) -> Result<File> {
    let lock = open_lock(&state_dir(env)?.join(format!("{key}.lock")))?;
    match lock.try_lock() {
        Ok(()) => Ok(lock),
        Err(std::fs::TryLockError::WouldBlock) => anyhow::bail!("in-use"),
        Err(std::fs::TryLockError::Error(e)) => Err(e.into()),
    }
}

pub(crate) fn state_dir(env: &Env) -> Result<PathBuf> {
    let absolute = |name: &str| {
        env.get(std::ffi::OsStr::new(name))
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
    };
    let dir = absolute("XDG_STATE_HOME")
        .or_else(|| absolute("HOME").map(|p| p.join(".local/state")))
        .context("missing roles state directory")?
        .join("hgl-ai/roles");
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

pub(crate) fn open_lock(path: &std::path::Path) -> Result<File> {
    Ok(File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .custom_flags(libc::O_NOFOLLOW)
        .mode(0o600)
        .open(path)?)
}

fn prior_asks(j: &Job) -> Vec<Value> {
    j.handoff
        .as_ref()
        .and_then(|h| h["record"]["role"]["asked"].as_array())
        .cloned()
        .unwrap_or_default()
}

impl Trees {
    pub fn head(&self) -> Result<String> {
        let head = self.rev(&self.checkout, "HEAD")?;
        check_head(&head)?;
        Ok(head)
    }
}

struct Checkout {
    _lock: File,
    dir: PathBuf,
    trees: Trees,
    file: TaskFile,
    meta: Value,
    rules: Rules,
}

impl Checkout {
    fn lock_primary(made: &Value, j: &Job) -> Result<Self> {
        let meta = made["file"].clone();
        let file: TaskFile = serde_json::from_value(meta.clone())?;
        ensure!(
            file.repo == j.repo()
                && file.issue == j.issue()
                && (j.review.is_some() || (!file.review && file.branch.is_some()))
                && made["key"] == format!("{}={}={}", j.binding.host, j.repo(), j.issue())
                && file.branch.as_deref() != Some(""),
            "wrong tree"
        );
        check_head(&file.start)?;
        if let Some(create) = &j.create
            && create["kind"] == "pull-request"
        {
            ensure!(
                create["branch"] == meta["branch"],
                "wrong pull request branch"
            );
        }
        let root = launch::task_dir(made)?.canonicalize()?;
        let (src, dir) = if root.join(".git").exists() {
            // Some tree implementations return the checkout itself. Keep
            // the journal and turn lock outside both the checkout and Git.
            let mut name = root
                .file_name()
                .ok_or_else(|| anyhow::anyhow!("invalid checkout"))?
                .to_owned();
            name.push(".roles");
            let state = root.with_file_name(name);
            match std::fs::create_dir(&state) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    ensure!(state.symlink_metadata()?.is_dir(), "invalid role directory");
                }
                Err(e) => return Err(e.into()),
            }
            (root, state)
        } else {
            let src = root.join("src");
            ensure!(
                src.symlink_metadata()?.is_dir(),
                "invalid checkout directory"
            );
            (src, root)
        };
        let trees = Trees::new(src, Git::default());
        let lock = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .custom_flags(libc::O_NOFOLLOW)
            .open(dir.join("roles-turn.lock"))?;
        lock.try_lock().map_err(|_| anyhow::anyhow!("in-use"))?;
        if j.review.is_none() {
            trees.reclaim_step_locks(&dir)?;
        }
        Ok(Self {
            _lock: lock,
            dir,
            trees,
            file,
            meta,
            rules: Rules::new()?,
        })
    }

    // Persist attribution *before* allowing the model to write. Recovery
    // keeps the old stamp, even when the next binding has a different model.
    fn begin(&self, j: &Job, turn: &str, start: &str, recover: bool) -> Result<()> {
        let _lock = work::WorkLock::take(&self.dir, work::LOCK_WAIT)?;
        let mut rec = work::read_work(&self.dir)?;
        if !recover || rec.stamp.is_none() {
            rec.stamp = Some(Stamp {
                seat: j.serves(),
                family: j.binding.family.clone(),
                model: j.binding.model.clone(),
            });
        }
        if !recover || rec.active.is_none() {
            rec.active = Some((turn.to_owned(), start.to_owned()));
        }
        work::write_work(&self.dir, &rec)?;
        Ok(())
    }

    fn round_end(&self, start: &str, until: Until) -> (Value, bool) {
        let mut committed = None;
        let result = self.trees.tracked_step(
            &self.dir,
            &self.file,
            None,
            &self.rules,
            until,
            &mut committed,
        );
        let mut refusal = match result {
            Ok(Ok(_)) => None,
            Ok(Err(e)) => Some(e.to_string()),
            Err(e) => Some(e.to_string()),
        };
        // A pre-commit refusal has no end_head. Use the prior link for
        // the required round_end.head, never an unrelated checkout HEAD.
        let head = committed.as_deref().unwrap_or(start);
        let range = format!("{start}..{head}");
        let commits = match self.trees.git.run(
            &self.trees.checkout,
            ["rev-list", "--reverse", "--first-parent", &range],
        ) {
            Ok(raw) => raw.lines().map(str::to_string).collect::<Vec<_>>(),
            Err(e) => {
                refusal.get_or_insert_with(|| e.to_string());
                vec![]
            }
        };
        if until == Until::Push
            && refusal.is_none()
            && let Err(e) = self.clear_active()
        {
            refusal = Some(e.to_string());
        }
        let mut end = json!({"head":head,"commits":commits,"branch":"task","pushed":until == Until::Push && refusal.is_none()});
        if let Some(why) = refusal {
            end["refusal"] = json!(single_line(&why, 512));
        }
        (end, committed.is_some())
    }
    fn clear_active(&self) -> Result<()> {
        let _lock = work::WorkLock::take(&self.dir, work::LOCK_WAIT)?;
        let mut rec = work::read_work(&self.dir)?;
        rec.active = None;
        Ok(work::write_work(&self.dir, &rec)?)
    }
    fn handoff(&self, j: &Job, end: &Value, asked: Value) -> Value {
        let mut role =
            json!({"turn":j.turn_id,"head":end["head"],"commits":end["commits"],"asked":asked});
        if end["pushed"] != true {
            role["owed"] = true.into();
            role["head"] = json!(
                work::read_work(&self.dir)
                    .ok()
                    .and_then(|r| r.pushed)
                    .or_else(|| j.handoff.as_ref()?.get("record")?["role"]["head"]
                        .as_str()
                        .map(str::to_string))
                    .unwrap_or_else(|| self.file.start.clone())
            );
        }
        json!({"role":role})
    }
}

fn fail(j: &Job, result: &mut Value, why: &str, ending: Option<Value>) {
    let why = single_line(why, 512);
    result["outcome"] = "failed".into();
    let ending = ending.unwrap_or_else(|| json!({"kind":"crashed","why":why}));
    result["failure"] = json!({"turn_id":j.turn_id,"task":j.task(),"why":why,"ending":ending});
}

pub async fn turn(
    env: &Env,
    j: &Job,
    out: &mut dyn Write,
    replies: crate::soft_limit::Replies,
) -> Value {
    match execute(env, j, out, replies).await {
        Ok(v) => v,
        Err(e) => {
            json!({"messages":[],"outcome":if e.to_string()=="in-use"{"busy"}else{"prep-failed"},"why":single_line(&e.to_string(),512)})
        }
    }
}

async fn execute(
    env: &Env,
    j: &Job,
    out: &mut dyn Write,
    replies: crate::soft_limit::Replies,
) -> Result<Value> {
    let key = format!("{}={}={}", j.binding.host, j.repo(), j.issue());
    let _claim = claim_lock(env, &key)?;
    // A role can be killed while its run goes on. End that run before tree
    // refreshes the checkout or a round end commits what it is still writing.
    let runs = RunLock::new(env, &key)?;
    let idle = runs.settle().await?;
    let make = j.make();
    let made = launch::request(env, "hgl-ai", &["tree", "make"], &make).await?;
    // Even a rejected task file or a busy local lock owes this user a free.
    // Never trust a returned key to select a different tree for release.
    let free = json!({"key":key,"user":make["user"]});
    let result = run_held(env, j, &made, (&runs, idle), out, replies).await;
    let released = launch::request(env, "hgl-ai", &["tree", "free"], &free)
        .await
        .and_then(|v| {
            ensure!(
                v["key"] == key && v["freed"] == true,
                "tree user was not held"
            );
            Ok(())
        });
    if let Err(e) = released {
        let release = format!("tree free failed: {}", single_line(&e.to_string(), 200));
        let mut result = result.map_err(|prep| {
            anyhow::anyhow!(
                "{release}. Preparation failed: {}",
                single_line(&prep.to_string(), 200)
            )
        })?;
        fail(j, &mut result, &release, None);
        result["messages"]
            .as_array_mut()
            .unwrap()
            .retain(|m| m["kind"] == "evt.roles.run");
        // Keep durable commit/push facts. Without a build or Ready event,
        // no wait was added or retired. Omission preserves the prior model.
        if let Some(handoff) = result.get_mut("handoff") {
            handoff.as_object_mut().unwrap().remove("model");
            handoff["role"]["asked"] = json!(prior_asks(j));
        }
        result["record"]["phase"] = json!("failed");
        result["record"]["outcome"] = json!("failed");
        result["record"]["error"] = result["failure"]["why"].clone();
        result["record"]["ending"] = result["failure"]["ending"].clone();
        return Ok(result);
    }
    result
}

async fn run_held(
    env: &Env,
    j: &Job,
    made: &Value,
    (runs, idle): (&RunLock, Idle),
    out: &mut dyn Write,
    replies: crate::soft_limit::Replies,
) -> Result<Value> {
    let ck = Checkout::lock_primary(made, j)?;
    if let Some(review) = &j.review {
        return review_turn(env, j, review, &ck, idle, out, replies).await;
    }
    let mut draft = record::Draft::new(j);
    let mut result = json!({"outcome":"clean","messages":[]});
    let prior = work::read_work(&ck.dir)?;
    let mut start = ck.trees.head()?;
    // A local writer id is not its bridge end envelope id. Leave the
    // durable journal alone until the bridge supplies the latter.
    ensure!(
        prior.active.is_none() || j.owed.is_some(),
        "unfinished writer needs the bridge's owed.turn end id"
    );
    let owed = j.owed.as_ref().map(|o| &o.turn);
    // The work step reports a misplaced HEAD as a refusal. Let it do
    // so before deciding whether this turn can repair the earlier work.
    if owed.is_none()
        && let Some(reason) = ck
            .trees
            .off_branch(&ck.trees.checkout, ck.file.local().unwrap())?
    {
        anyhow::bail!("{reason}");
    }
    let mut asked = prior_asks(j);
    let mut held = j
        .owed
        .as_ref()
        .and_then(|o| o.refusal.clone())
        .or(prior.held);
    if let Some(turn) = owed {
        let before = prior
            .active
            .as_ref()
            .map(|a| a.1.as_str())
            .or(prior.pushed.as_deref())
            .unwrap_or(&ck.file.start);
        check_head(before)?;
        ck.begin(j, turn, before, true)?;
        let (mut end, mut committed) = ck.round_end(before, Until::Push);
        let mut stop_after_owed =
            j.notes.is_none() || (end["pushed"] != true && j.pass().is_some());
        if !stop_after_owed && !committed {
            // Checkpoint the previous writer's admissible work before the
            // next writer touches it. Leave refused paths for the repair.
            let (mut snapshot, saved) = ck.round_end(before, Until::BeforeRepair);
            if !saved || snapshot.get("refusal").is_some() {
                // Without a durable checkpoint, beginning another writer
                // would replace the only record of who left these edits.
                stop_after_owed = true;
                committed = saved;
            } else {
                snapshot["refusal"] = end["refusal"].take();
            }
            end = snapshot;
        }
        let refusal = end["refusal"].as_str().map(str::to_owned);
        end["turn"] = json!(turn);
        start = end["head"].as_str().unwrap().into();
        result["owed_end"] = end.clone();
        if stop_after_owed {
            if let Some(reason) = refusal {
                fail(j, &mut result, &reason, None);
            }
            result["handoff"] = ck.handoff(j, &end, json!(asked));
            draft.round_end(&end, committed);
            result["record"] = draft.finish(j, &result, &start, &ck.dir, None);
            return Ok(result);
        }
        if let Some(reason) = refusal {
            held = Some(if committed {
                reason
            } else {
                format!(
                    "{reason}\nRestore the task branch and resolve the refusal. Your repair starts at {start} and will be committed under your own stamp."
                )
            });
        }
    }

    // This is a read-only turn. A stale pass must never publish edits it
    // discovered, or push a head to make its own precondition true.
    if let Some(pass) = j.pass() {
        let pushed = ck.trees.check_ready(&ck.file, &start).await;
        if let Err(why) = pushed {
            fail(j, &mut result, &why, None);
            // Preserve outstanding asks. Neither the checkout nor its
            // remote supplied evidence of a new writer or a new debt.
            if let Some(end) = result.get("owed_end") {
                draft.round_end(end, true);
                result["handoff"] = ck.handoff(j, end, json!(asked));
            } else if let Some(h) = &j.handoff {
                result["handoff"] = json!({"role":h["record"]["role"]});
            }
            result["record"] = draft.finish(j, &result, &start, &ck.dir, None);
            return Ok(result);
        }
        let end = json!({"head":start,"branch":"task","pushed":true,"commits":[]});
        draft.round_end(&end, true);
        match passing_head(j) {
            Err(e) => fail(j, &mut result, &e.to_string(), None),
            Ok(head) if head != start => fail(j, &mut result, "test for a different head", None),
            _ => {
                asked.retain(|id| {
                    id != &pass["body"]["build"] && id != &pass["env"]["about"]["ask"]
                });
                result["messages"] = json!([note_send::stamp_ready(j, &start)]);
            }
        }
        result["handoff"] = ck.handoff(j, &end, json!(asked));
        result["round_end"] = end;
        result["record"] = draft.finish(j, &result, &start, &ck.dir, None);
        return Ok(result);
    }
    ck.begin(j, &j.turn_id, &start, false)?;
    let handler = TurnHandler {
        job: j,
        trees: &ck.trees,
        scope: None,
        out: Default::default(),
    };
    let mut run = Run::default();
    {
        record::reset_audit(&ck.dir);
        let prompt = prompt::build(prompt::Context {
            job: j,
            file: &ck.meta,
            held: held.as_deref(),
        });
        if let Err(e) =
            launch::launch(env, &handler, &ck.dir, prompt, idle, out, replies, &mut run).await
        {
            run.failed(e);
        }
    }
    // No early return from launch can bypass the writer's round end. It
    // commits only once every process of the run is gone (PROTO-28 step 3).
    let (end, committed) = match runs.settle().await {
        Ok(_idle) => ck.round_end(&start, Until::Push),
        Err(_) => (
            json!({"head":start,"commits":[],"branch":"task","pushed":false,
                "refusal":"no commit: a process of this turn is still running"}),
            false,
        ),
    };
    draft.round_end(&end, committed);
    let head = end["head"].as_str().unwrap();
    // A rewind or a failed rev-list can leave an empty commit list despite
    // a changed head. Only a completed round at the same head needs launch evidence.
    let can_write = end["pushed"] != true || head != start || run.can_write();
    if end["pushed"] == true && result.get("owed_end").is_some() {
        // work_turn_end requires the pushed commit to hold the earlier debt.
        let previous = result["owed_end"].as_object_mut().unwrap();
        previous.insert("pushed".into(), true.into());
        previous.remove("refusal");
    }
    let mut events = handler.out.into_inner();
    if let Some(proof) = run.proof.take() {
        result["run"] = proof;
    }
    if run.launched {
        events.messages.push(record::usage(j, &run));
    }
    if let Some(why) = &run.error {
        fail(j, &mut result, why, run.ending.take());
    } else if run.quota {
        result["outcome"] = "quota".into();
        result["why"] = json!("allowance spent");
    } else if let Some(why) = end["refusal"].as_str() {
        fail(j, &mut result, why, None);
    } else if let Some(unit) = events.ready_unit {
        match ck.trees.check_ready(&ck.file, head).await {
            Err(why) => fail(j, &mut result, &why, None),
            Ok(()) => events.messages.push(note_send::ready_build(j, head, &unit)),
        }
    }
    // The body id identifies the requested build even when the bridge
    // assigns an unrelated envelope id. Keep unrelated outstanding asks.
    asked.extend(
        events
            .messages
            .iter()
            .filter(|m| m["kind"] == "req.builder.run")
            .map(|m| m["body"]["id"].clone()),
    );
    let mut handoff = ck.handoff(j, &end, json!(asked));
    if result["outcome"] == "clean"
        && let Some(model) = run
            .capture
            .as_ref()
            .and_then(|c| c.model(&j.turn_id))
            .or_else(|| record::model(&j.turn_id, &run.result))
    {
        handoff["model"] = model;
    }
    result["round_end"] = end;
    result["handoff"] = handoff;
    result["messages"] = json!(events.messages);
    result["record"] = draft.finish(j, &result, &start, &ck.dir, can_write.then_some(&run));
    Ok(result)
}

async fn review_turn(
    env: &Env,
    j: &Job,
    review: &crate::review::Review,
    ck: &Checkout,
    idle: Idle,
    out: &mut dyn Write,
    replies: crate::soft_limit::Replies,
) -> Result<Value> {
    let prior = work::read_work(&ck.dir)?;
    ensure!(
        prior.active.is_none()
            && prior.held.is_none()
            && prior.pending.is_none()
            && prior.committing.is_none(),
        "unfinished task writer"
    );
    let scope = crate::review::Scope::checkout(&ck.trees, &ck.file, &ck.meta, review)?;
    let draft = record::Draft::new(j);
    let handler = TurnHandler {
        job: j,
        trees: &ck.trees,
        scope: Some(&scope),
        out: Default::default(),
    };
    let mut prompt = prompt::review(j, review, &scope);
    scope.append_diff(&ck.trees, review, &mut prompt)?;
    let mut run = Run::default();
    if let Err(e) =
        launch::launch(env, &handler, &ck.dir, prompt, idle, out, replies, &mut run).await
    {
        run.failed(e);
    }
    let mut result = json!({"outcome":"clean","messages":[]});
    let mut messages = handler.out.into_inner().messages;
    // An accepted draft is provisional until cap and the adaptor finish
    // successfully and the checkout is still the one reviewed.
    if let Some(why) = &run.error {
        fail(j, &mut result, why, run.ending.take());
    } else if run.quota {
        result["outcome"] = json!("quota");
        result["why"] = json!("allowance spent");
    } else if let Err(e) = scope.check(&ck.trees, review) {
        fail(j, &mut result, &e.to_string(), None);
    } else if messages.is_empty() {
        fail(j, &mut result, "missing review receipt", None);
    }
    if result["outcome"] != "clean" {
        messages.clear();
    }
    if let Some(proof) = run.proof.take() {
        result["run"] = proof;
    }
    if run.launched {
        messages.push(record::usage(j, &run));
    }
    result["messages"] = json!(messages);
    result["record"] = draft.finish(
        j,
        &result,
        &review.head,
        &ck.dir,
        run.launched.then_some(&run),
    );
    Ok(result)
}
