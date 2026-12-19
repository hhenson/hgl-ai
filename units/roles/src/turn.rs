//! The lock, checkout, launch and completion of one implementor turn.
use crate::{
    Env, Git, TaskFile, Trees, check_head,
    job::Job,
    launch::{self, Run},
    note_checks::passing_head,
    note_send::{self, TurnHandler},
    prompt, record,
    redact::single_line,
    work::{self, Rules, Stamp},
};
use anyhow::{Result, ensure};
use serde_json::{Value, json};
use std::{fs::File, io::Write, os::unix::fs::OpenOptionsExt, path::PathBuf};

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
    async fn lock_primary(env: &Env, j: &Job) -> Result<Self> {
        let made = launch::request(env, "hgl-ai", &["tree", "make"], &j.make()).await?;
        let meta = made["file"].clone();
        let file: TaskFile = serde_json::from_value(meta.clone())?;
        ensure!(
            file.repo == j.repo()
                && file.issue == j.issue()
                && !file.review
                && made["key"] == format!("{}={}={}", j.binding.host, j.repo(), j.issue())
                && file.branch.as_deref().is_some_and(|s| !s.is_empty()),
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
        let root = launch::task_dir(&made)?.canonicalize()?;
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
            (root.join("src"), root)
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
        trees.reclaim_step_locks(&dir)?;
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
        rec.active = Some((turn.to_owned(), start.to_owned()));
        work::write_work(&self.dir, &rec)?;
        Ok(())
    }

    fn round_end(&self, start: &str) -> Value {
        let result = self.trees.work_turn_end(&self.dir, &self.file, &self.rules);
        let (head, mut refusal) = match result {
            Ok(Ok(done)) => (done.head, None),
            other => {
                let why = match other {
                    Ok(Err(e)) => e.to_string(),
                    Err(e) => e.to_string(),
                    _ => unreachable!(),
                };
                (
                    self.trees.head().unwrap_or_else(|_| start.to_owned()),
                    Some(why),
                )
            }
        };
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
        if refusal.is_none()
            && let Err(e) = self.clear_active()
        {
            refusal = Some(e.to_string());
        }
        let mut end =
            json!({"head":head,"commits":commits,"branch":"task","pushed":refusal.is_none()});
        if let Some(why) = refusal {
            end["refusal"] = json!(single_line(&why, 512));
        }
        end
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
    let ck = Checkout::lock_primary(env, j).await?;
    let draft = record::Draft::new(j);
    let mut result = json!({"outcome":"clean","messages":[]});
    let prior = work::read_work(&ck.dir)?;
    let mut start = ck.trees.head()?;
    let owed = j
        .owed
        .as_ref()
        .map(|o| &o.turn)
        .or_else(|| prior.active.as_ref().map(|a| &a.0));
    // The work step reports a misplaced HEAD as a refusal. Let it do
    // so before deciding whether this turn can repair the earlier work.
    if owed.is_none()
        && let Some(reason) = ck
            .trees
            .off_branch(&ck.trees.checkout, ck.file.local().unwrap())?
    {
        anyhow::bail!("{reason}");
    }
    let mut asked = j
        .handoff
        .as_ref()
        .and_then(|h| h["record"]["role"]["asked"].as_array())
        .cloned()
        .unwrap_or_default();
    let mut repair = false;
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
        let mut end = ck.round_end(before);
        end["turn"] = json!(turn);
        start = end["head"].as_str().unwrap().into();
        result["owed_end"] = end.clone();
        // A committed link can be followed by any writer. Until the
        // commit succeeds, keep the original stamp and journal and let
        // the same writer address the refusal (including a detached HEAD).
        let refused = end["pushed"] != true;
        if refused {
            let work = work::read_work(&ck.dir)?;
            let committed = work.pending.as_deref() == Some(&start)
                && ck
                    .trees
                    .off_branch(&ck.trees.checkout, ck.file.local().unwrap())?
                    .is_none()
                && ck
                    .trees
                    .git
                    .run(&ck.trees.checkout, ["status", "--porcelain"])?
                    .is_empty();
            repair = !committed;
        }
        if j.notes.is_none() || (refused && j.pass().is_some()) {
            if let Some(reason) = end["refusal"].as_str() {
                fail(j, &mut result, reason, None);
            }
            result["handoff"] = ck.handoff(j, &end, json!(asked));
            result["record"] = draft.finish(j, &result, &start, &ck.dir, None);
            return Ok(result);
        }
        if let Some(reason) = end["refusal"].as_str() {
            if repair {
                start = before.to_owned();
                held = Some(format!(
                    "{reason}\nRepair the owed round only. Restore the task branch and resolve the refusal. Leave new work for the next turn. The role will commit this repair under the original writer's stamp."
                ));
            } else {
                held = Some(reason.to_owned());
            }
        }
    }

    // This is a read-only turn. A stale pass must never publish edits it
    // discovered, or push a head to make its own precondition true.
    if let Some(pass) = j.pass() {
        let pushed = ck.trees.check_ready(&ck.file, &start).await;
        let end = json!({"head":start,"branch":"task","pushed":pushed.is_ok(),"commits":[]});
        match (pushed, passing_head(j)) {
            (Err(why), _) => fail(j, &mut result, &why, None),
            (_, Err(e)) => fail(j, &mut result, &e.to_string(), None),
            (_, Ok(head)) if head != start => {
                fail(j, &mut result, "test for a different head", None)
            }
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
    if !repair {
        ck.begin(j, &j.turn_id, &start, false)?;
    }
    let handler = TurnHandler {
        job: j,
        trees: &ck.trees,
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
        if let Err(e) = launch::launch(env, &handler, &ck.dir, prompt, out, replies, &mut run).await
        {
            run.failed(e);
        }
    }
    // No early return from launch can bypass the writer's round end.
    let mut end = ck.round_end(&start);
    if repair {
        // The repaired commit closes the original link. The follow-up
        // starts at that link and must not claim its commits a second time.
        let turn = result["owed_end"]["turn"].clone();
        result["owed_end"] = end.clone();
        result["owed_end"]["turn"] = turn;
        start = end["head"].as_str().unwrap().into();
        end["commits"] = json!([]);
    }
    let head = end["head"].as_str().unwrap();
    if end["pushed"] == true && result.get("owed_end").is_some() {
        // work_turn_end requires the pushed commit to hold the earlier debt.
        let previous = result["owed_end"].as_object_mut().unwrap();
        previous.insert("pushed".into(), true.into());
        previous.remove("refusal");
    }
    let mut events = handler.out.into_inner();
    if run.launched {
        if let Some(session) = &run.session {
            result["run"] =
                json!({"session":session,"result_ok":run.result["result_ok"].as_bool()});
        }
        events.messages.push(record::usage(j, &run));
    }
    if let Some(why) = end["refusal"].as_str() {
        fail(j, &mut result, why, None);
    } else if let Some(why) = &run.error {
        fail(j, &mut result, why, run.ending.take());
    } else if run.quota {
        result["outcome"] = "quota".into();
        result["why"] = json!("allowance spent");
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
    result["record"] = draft.finish(j, &result, &start, &ck.dir, run.launched.then_some(&run));
    Ok(result)
}
