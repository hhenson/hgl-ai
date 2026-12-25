//! The debugger's turn for one `note.debug` (hgl-ai#5371, workflow 10). Its run may edit the
//! task's debug tree, which tree puts at the commit of the build that failed, and nothing
//! else. It commits and pushes nothing: what it found goes to the seat that asked, as a
//! `note.report`, and the role adds the `evt.roles.done` that ends the ask. The edits are a
//! trial. The role takes them out again before it frees the tree, since tree moves or
//! removes no copy that has some.
use crate::{
    Env, Git, Trees, base, check_head,
    close::addressed,
    distil::document,
    job::{Job, build_id, id, matches},
    launch::{self, Run},
    limits::Limits,
    note_send::TurnHandler,
    pin, prepared,
    prepared::Bridge,
    prompt, record,
    redact::single_line,
    run_lock::{Idle, RunLock},
    soft_limit::Control,
    turn::{claim_lock, fail, session, state_dir},
    way,
    work::WorkRecord,
};
use anyhow::{Context as _, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    io::Write,
    path::{Path, PathBuf},
};

pub const ROLE: &str = "debugger";
pub const REPORT_ALONE: &str = "a debugger's turn sends one report and nothing else: \
     `hgl-ai note send --kind report --body-file -`. What you could not find goes in it too";

/// What the turn was asked.
#[derive(Debug, PartialEq)]
pub struct Asked {
    /// The field that names the work: `build` or `run`.
    pub field: &'static str,
    /// Its ID.
    pub work: String,
    pub ask: String,
    /// The seat that asked, by its parts. The report goes to it.
    pub asker: Value,
}

/// The key of the task's debug tree.
pub fn tree(j: &Job) -> String {
    format!("{}=debug", j.key())
}

/// The one ask of the turn, or none where it only settles what a dead turn left.
/// [`Job::parse`] has checked the seat, its tree and the binding.
pub fn parse(j: &Job) -> Result<Option<Asked>> {
    ensure!(j.create.is_none(), "a debugger's tree is a copy");
    let item = match j.notes.as_deref() {
        None => {
            ensure!(j.owed.is_some(), "no ask and no owed round end");
            return Ok(None);
        }
        Some([item]) => item,
        Some(_) => bail!("expected one ask for a debug"),
    };
    let (env, body) = (&item.note["env"], &item.note["body"]);
    let about = &env["about"];
    ensure!(
        item.delivery > 0
            && env["id"].as_str().is_some_and(id)
            && env["kind"] == "note.debug"
            && env["v"] == 1
            && env["sender"] == "coordinator"
            && addressed(env, &j.seat)
            && about["repo"] == j.repo()
            && about["issue"] == j.issue()
            && about["ask"] == body["ask"],
        "a debugger takes the coordinator's ask for a debug of its own task alone"
    );
    let text = body["text"].as_str().unwrap_or_default();
    ensure!(!text.trim().is_empty(), "an ask without a text");
    let (field, work) = match (body.get("build"), body.get("run")) {
        (Some(build), None) => ("build", build),
        (None, Some(run)) => ("run", run),
        _ => bail!("a debug is of one build or of one test run"),
    };
    let work = work.as_str().filter(|s| build_id(s));
    let ask = body["ask"].as_str().filter(|s| id(s));
    ensure!(asks(&body["asker"], j), "the asker is no seat of this task");
    Ok(Some(Asked {
        field,
        work: work.with_context(|| format!("invalid {field}"))?.into(),
        ask: ask.context("invalid ask")?.into(),
        asker: body["asker"].clone(),
    }))
}

/// Whether `seat` is a control seat, or a worker or a topic of this task.
fn asks(seat: &Value, j: &Job) -> bool {
    let text = |key: &str, pattern: &str| seat[key].as_str().is_some_and(|s| matches(s, pattern));
    let has = |key: &str| seat.get(key).is_some();
    let named = text("name", r"^[a-z0-9][a-z0-9_-]{0,31}$") && !has("role");
    let of_task = seat["repo"] == j.repo() && seat["issue"] == j.issue();
    match seat["kind"].as_str() {
        Some("worker") => {
            of_task && !has("name") && text("role", r"^(impl|review(-[a-z][a-z0-9-]{0,30})?|test)$")
        }
        Some("topic") => of_task && named,
        Some("control") => named && !has("repo") && !has("issue"),
        _ => false,
    }
}

/// The part of `tree copy`'s request that says where the tree is put: at the commit of the
/// build, or at the merge that a gate's build made of the two that its record names.
fn placed(j: &Job, build: &str, record: &Value) -> Result<Value> {
    let asked = &record["asked"]["request"];
    let about = &asked["env"]["about"];
    // Of this turn's note alone: an earlier one says nothing of the build asked about now.
    let note = &j.items().first().context("no ask")?.note["env"]["about"];
    let ours = match (&about["issue"], record["purpose"] == "gate") {
        // In a gate's request the body's `issue` is the pull request.
        (Value::Null, true) => note["pr"].is_u64() && about["pr"] == note["pr"],
        (Value::Null, false) => asked["body"]["issue"] == j.issue(),
        (issue, _) => *issue == j.issue(),
    };
    ensure!(
        record["repo"] == j.repo() && ours,
        "the record of build {build} does not show that it is of this task"
    );
    ensure!(
        matches!(
            record["status"].as_str(),
            Some("pass" | "fail" | "not-run" | "stopped")
        ),
        "build {build} has not ended"
    );
    let commit = |key: &str| {
        let commit = record[key].as_str().filter(|s| check_head(s).is_ok());
        commit.with_context(|| format!("the record of build {build} has no {key}"))
    };
    let head = commit("head")?;
    Ok(if record["purpose"] == "gate" {
        json!({"from_build":build,"merge":{"head":head,"base":commit("base_sha")?}})
    } else {
        json!({"from_build":build,"at":head})
    })
}

/// The build that a test run tested. A run that names no task was started by its build, and
/// [`placed`] checks whose that is.
fn tested(j: &Job, run: &str, record: &Value) -> Result<String> {
    let of_task = |named: &Value| {
        (named["repo"].is_null() || named["repo"] == j.repo())
            && (named["issue"].is_null() || named["issue"] == j.issue())
    };
    ensure!(
        record["repo"] == j.repo()
            // The run's own, which a run that an event started has alone.
            && of_task(&record["about"])
            && of_task(&record["asked"]["request"]["env"]["about"])
            && of_task(&record["notify_parts"]),
        "run {run} is not of this task"
    );
    let build = record["build"].as_str().filter(|s| build_id(s));
    Ok(build
        .with_context(|| format!("run {run} names no build"))?
        .into())
}

/// Read where the tree goes from the records of the work that was asked about.
async fn place(bridge: &Bridge, j: &Job, asked: &Asked) -> Result<Value> {
    let mut build = asked.work.clone();
    if asked.field == "run" {
        let run = document(bridge, &format!("doc.tester.run.{}", asked.work)).await?;
        ensure!(!run.is_null(), "there is no record of run {}", asked.work);
        build = tested(j, &asked.work, &run)?;
    }
    let record = document(bridge, &format!("doc.builder.build.{build}")).await?;
    ensure!(!record.is_null(), "there is no record of build {build}");
    placed(j, &build, &record)
}

/// What the role keeps of its use of the tree, so that a later turn can end what a killed
/// one left.
#[derive(Default, Serialize, Deserialize)]
struct Use {
    /// The request to `tree copy`, with the tree's user.
    ask: Value,
    /// The checkout, once tree has made it, and where its Git directory was then.
    src: Option<PathBuf>,
    git: Option<PathBuf>,
    /// Whether the tree can still have edits or the user.
    open: bool,
}

/// Who has the debug tree, as `tree list` says.
enum Holder {
    /// The user of the role's record.
    Ours,
    Other,
    /// Tree names nobody: it can be free, or its claim cannot be read.
    Unnamed,
    /// There is no such tree.
    Gone,
}

/// The tree of one turn, with that record.
struct Tree {
    key: String,
    file: PathBuf,
    now: Use,
}

impl Tree {
    fn read(env: &Env, key: String) -> Result<Self> {
        let file = state_dir(env)?.join(format!("{key}.json"));
        let now = match std::fs::read(&file) {
            Ok(text) => serde_json::from_slice(&text)
                .with_context(|| format!("the record of {key} cannot be read"))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Use::default(),
            Err(e) => return Err(e.into()),
        };
        Ok(Self { key, file, now })
    }

    fn keep(&mut self, now: Use) -> Result<()> {
        let dir = self.file.parent().context("no state directory")?;
        let mut new = tempfile::NamedTempFile::new_in(dir)?;
        serde_json::to_writer(&mut new, &now)?;
        new.as_file().sync_all()?;
        new.persist(&self.file)?;
        self.now = now;
        Ok(())
    }

    /// The checkout, where there is one still. The place can be removed meanwhile.
    fn trees(&self) -> Option<Trees> {
        let src = self.now.src.as_ref().filter(|src| src.is_dir())?;
        Some(Trees::new(src.clone(), Git::default()))
    }

    /// The pushed commit that the tree was last asked for, if it was.
    fn head(&self) -> Option<&str> {
        let ask = &self.now.ask;
        ask["at"].as_str().or(ask["merge"]["head"].as_str())
    }

    async fn holder(&self, env: &Env, control: &mut Control<'_>) -> Result<Holder> {
        let stop = control.stop.clone();
        let rows = control.step(launch::trees(env, &stop)).await?;
        let rows = rows.as_array().context("tree gave no list")?;
        let Some(row) = rows.iter().find(|row| row["key"] == self.key) else {
            return Ok(Holder::Gone);
        };
        let ours = &self.now.ask["user"];
        // The ID of a turn is of that turn alone.
        Ok(match &row["user"] {
            Value::Null => Holder::Unnamed,
            user if user["kind"] == ours["kind"] && user["turn"] == ours["turn"] => Holder::Ours,
            _ => Holder::Other,
        })
    }

    /// End what a killed turn left, if anything. Its claim can have been released since, and
    /// another user can have the tree or have worked in it. So nothing is taken out unless
    /// tree says that the dead turn has the tree, which then keeps every other user off it.
    async fn recover(&mut self, env: &Env, control: &mut Control<'_>) -> Result<()> {
        if !self.now.open {
            return Ok(());
        }
        if self.trees().is_none() {
            // No run got the tree, or the place is gone.
            return self.free(env, control).await;
        }
        // A copy without edits is given to its user again, with the claim.
        let stop = control.stop.clone();
        let ask = self.now.ask.clone();
        let copy = launch::request(env, "hgl-ai", &["tree", "copy"], &ask, &stop);
        if let Err(e) = control.step(copy).await {
            match self.holder(env, control).await? {
                Holder::Ours => {}
                Holder::Other | Holder::Gone => return self.close(),
                // Another command held the place's lock: the next try can tell.
                Holder::Unnamed if e.is::<launch::InUse>() => return Err(e),
                Holder::Unnamed => {
                    let why = format!(
                        "nobody is known to have the debug tree of an earlier turn, so its files \
                         stay: {e}"
                    );
                    let place = self.key.trim_end_matches("=debug");
                    bail!(way::with(&why, &way::renew(place)));
                }
            }
        }
        self.end(env, control).await
    }

    /// Take the edits out and give the tree back. The user of the record has it.
    /// No process of a run may be left.
    async fn end(&mut self, env: &Env, control: &mut Control<'_>) -> Result<()> {
        if !self.now.open {
            return Ok(());
        }
        if let Some(trees) = self.trees() {
            trees.discard(self.now.git.as_deref())?;
        }
        self.free(env, control).await
    }

    async fn free(&mut self, env: &Env, control: &mut Control<'_>) -> Result<()> {
        let free = json!({"key":self.key,"user":self.now.ask["user"]});
        let stop = control.stop.clone();
        let asked = launch::request(env, "hgl-ai", &["tree", "free"], &free, &stop);
        if let Err(e) = control.step(asked).await {
            // Only a named holder proves that this user owes no free (cmd.tree.free.v1).
            let other = e.downcast_ref::<launch::InUse>();
            if other.is_none_or(|e| e.holder.is_none()) {
                return Err(e);
            }
        }
        self.close()
    }

    /// The record's user has nothing in the tree any more.
    fn close(&mut self) -> Result<()> {
        let now = std::mem::take(&mut self.now);
        self.keep(Use { open: false, ..now })
    }
}

/// The build output of the debug tree at `root`, where it is a directory beside the
/// checkout: cap grants no link, and nothing to read inside what the run may write.
pub fn output(root: &Path, checkout: &Path) -> Option<PathBuf> {
    let build = root.join("build");
    let real = build.symlink_metadata().is_ok_and(|m| m.is_dir());
    (real && !build.starts_with(checkout)).then_some(build)
}

impl Trees {
    /// Put the checkout back to its commit. `git` is where its Git directory was before the
    /// run, which can write the pointer to it: Git must not follow another one.
    fn discard(&self, git: Option<&Path>) -> Result<()> {
        let src = &self.checkout;
        let same = crate::git_dir(src).as_deref() == git;
        ensure!(
            same,
            "the debug tree points to another Git directory than before its run"
        );
        self.git.run(src, ["reset", "--quiet", "--hard", "HEAD"])?;
        self.git.run(src, ["clean", "--quiet", "-ffdx"])?;
        // Git leaves a submodule's files alone, and in there the run could have set up any
        // repository, so none is asked. An empty directory is a submodule that tree fills.
        let listed = self.git.run(src, ["ls-tree", "-r", "-z", "HEAD"])?;
        for path in pin::submodules(&listed).into_keys() {
            let dir = src.join(&path);
            let parent = dir.parent().context("a submodule without a parent")?;
            let real = src.canonicalize()?.join(&path);
            if !parent.exists() {
                continue;
            }
            let inside = parent.canonicalize()?;
            let inside = Some(inside.as_path()) == real.parent();
            ensure!(
                inside,
                "the directory of the submodule {path} leads out of the debug tree"
            );
            match dir.symlink_metadata() {
                Ok(m) if m.is_dir() => std::fs::remove_dir_all(&dir)?,
                Ok(_) => std::fs::remove_file(&dir)?,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
            std::fs::create_dir(&dir)?;
        }
        Ok(())
    }
}

pub async fn turn(
    env: &Env,
    j: &Job,
    out: &mut dyn Write,
    control: &mut Control<'_>,
) -> Result<Value> {
    let key = tree(j);
    // Of this tree alone: the author can have a turn in the task's own meanwhile.
    let _claim = claim_lock(env, &key)?;
    let runs = RunLock::new(env, &key)?;
    let idle = runs.settle().await?;
    let mut tree = Tree::read(env, key)?;
    tree.recover(env, control).await?;

    let draft = record::Draft::new(j);
    let mut result = json!({"outcome":"clean","messages":[]});
    // Nothing of a debugger is pushed, so a debt is only what its run left in the tree. That
    // is gone now, and the forge has the commit that the tree was asked for.
    let paid = |tree: &Tree, result: &mut Value| {
        if let (Some(owed), Some(head)) = (&j.owed, tree.head()) {
            result["owed_end"] = json!({"turn":owed.turn,"head":head,"commits":[],"pushed":true});
        }
    };
    paid(&tree, &mut result);
    let Some(asked) = &j.debug else {
        ensure!(
            result["owed_end"].is_object(),
            way::with(
                "nothing is known of the debug tree whose round end is owed",
                &way::renew(&j.key())
            )
        );
        result["record"] = draft.finish(j, &result, "", &tree.file, None);
        return Ok(result);
    };

    let mut run = Run::default();
    let mut start = String::new();
    let mut prepared = false;
    let ran = run_in(
        (env, j, asked),
        &mut tree,
        (&mut start, &mut prepared),
        idle,
        out,
        control,
        &mut run,
    )
    .await;
    // Without a record of the tree the debt is paid once tree gave a clean one.
    if result.get("owed_end").is_none() && !start.is_empty() {
        paid(&tree, &mut result);
    }
    let mut base = None;
    match ran {
        Ok((read, messages)) => {
            base = Some(read);
            result["messages"] = json!(messages);
            if let Some(why) = &run.error {
                fail(j, &mut result, why, run.ending.take());
            } else if run.quota {
                result["outcome"] = json!("quota");
                result["why"] = json!("allowance spent");
            } else if messages.is_empty() {
                fail(j, &mut result, "the debugger gave no report", None);
            }
        }
        Err(e) => {
            let why = e.to_string();
            if let Some((why, ending)) = control.ended() {
                fail(j, &mut result, &why, Some(ending));
            } else {
                let busy = why == "in-use";
                result["outcome"] = json!(if busy { "busy" } else { "prep-failed" });
                result["why"] = json!(single_line(&why, 512));
            }
        }
    }
    // Only a turn that ended well answers: the ask of another one is still open.
    if result["outcome"] != "clean" {
        result["messages"] = json!([]);
    }
    if let Some(proof) = run.proof.take() {
        result["run"] = proof;
    }
    if run.launched
        && let Some(messages) = result["messages"].as_array_mut()
    {
        messages.push(record::usage(j, &run));
    }
    // The report stands whatever becomes of the tree. The round end is owed then, so the
    // bridge has a turn try this again: tree does not remove the place until it is done.
    let ended = match runs.settle().await {
        Ok(_idle) => tree.end(env, control).await,
        Err(_) => Err(anyhow::anyhow!("a process of this turn is still running")),
    };
    if let Err(e) = ended {
        tracing::warn!("the debug tree is not given back: {e:#}");
        if result["outcome"] == "clean" {
            // As any turn that owes its round end. What it has to say goes out all the same.
            let why = format!("the debug tree is not given back: {e:#}");
            fail(j, &mut result, &why, None);
        }
        // The bridge takes a round end only of a turn that it gave leave.
        if prepared {
            result["round_end"] = json!({"head":start,"branch":"probe","commits":[],
                "pushed":false,"refusal":single_line(&format!("{e:#}"), 512)});
        }
    }
    if let Some(base) = base {
        base.state(env, j, &mut result, &run);
    }
    let ran = run.launched.then_some(&run);
    result["record"] = draft.finish(j, &result, &start, &tree.file, ran);
    Ok(result)
}

/// Take the tree, run the model in it, and give what the turn has to say: the report and the
/// done, or nothing. `start` is the commit of the tree, and `prepared` whether the bridge gave
/// leave to act. An error is of the time before the run, and says that none was started.
async fn run_in(
    (env, j, asked): (&Env, &Job, &Asked),
    tree: &mut Tree,
    (start, prepared): (&mut String, &mut bool),
    idle: Idle,
    out: &mut dyn Write,
    control: &mut Control<'_>,
    run: &mut Run,
) -> Result<(base::Base, Vec<Value>)> {
    let bridge = control.bridge.clone();
    let bridge = bridge.context("a debugger's turn needs its bridge, which has the build")?;
    let at = control.step(place(&bridge, j, asked)).await?;
    ensure!(control.ended().is_none(), "ended before the run");

    let user = json!({"kind":"turn","seat":j.seat,"turn":j.turn_id});
    let mut ask = json!({"task":j.task(),"purpose":"debug","user":user});
    for (key, value) in at.as_object().into_iter().flatten() {
        ask[key] = value.clone();
    }
    if let Some(life) = j.life {
        ask["life"] = json!(life);
    }
    // Before tree can have it: a turn that is killed here leaves its claim.
    tree.keep(Use {
        ask: ask.clone(),
        open: true,
        ..Use::default()
    })?;
    let stop = control.stop.clone();
    let copy = launch::request(env, "hgl-ai", &["tree", "copy"], &ask, &stop);
    let made = match control.step(copy).await {
        Ok(made) => made,
        Err(e) => {
            let code = e.downcast_ref::<launch::Refusal>().map(|r| r.code.as_str());
            if code == Some("removed") {
                let way = format!(
                    "If the task goes on: `hgl-ai tree reopen {} --reason TEXT`",
                    j.key()
                );
                bail!(way::with(&e.to_string(), &way));
            }
            return Err(e);
        }
    };
    let file = &made["file"];
    ensure!(
        made["key"] == tree.key && file["repo"] == j.repo() && file["issue"] == j.issue(),
        "wrong tree"
    );
    let root = launch::task_dir(&made)?.canonicalize()?;
    let src = if root.join(".git").exists() {
        root.clone()
    } else {
        root.join("src")
    };
    ensure!(
        src.symlink_metadata()?.is_dir(),
        "invalid checkout directory"
    );
    let now = std::mem::take(&mut tree.now);
    tree.keep(Use {
        git: crate::git_dir(&src),
        src: Some(src.clone()),
        ..now
    })?;
    ensure!(control.ended().is_none(), "ended before the run");

    let mut trees = Trees::new(src, Git::default());
    trees.git.under(control.stop.clone());
    *start = trees.head()?;
    ensure!(
        at["at"].is_null() || at["at"] == start.as_str(),
        "the debug tree is not at the commit of the build"
    );
    let base = base::start(env, j, control).await;
    ensure!(control.ended().is_none(), "ended before the run");
    // The bridge gives a debugger no leave to write: that is for the task's branch.
    let request = prepared::request(
        (&j.turn_id, j.binding.number),
        false,
        Some(start.as_str()),
        session(j),
    );
    if let Some(why) = control.prepare(&request).await.denied() {
        bail!(why);
    }
    *prepared = true;
    ensure!(control.ended().is_none(), "ended before the run");

    let kept = WorkRecord::default();
    let handler = TurnHandler {
        env,
        job: j,
        trees: &trees,
        dir: &root,
        scope: None,
        kept: &kept,
        out: Default::default(),
    };
    let build = output(&root, &trees.checkout);
    let prompt = prompt::start(&base)
        + &prompt::debug(j, asked, start, build.as_deref(), &Limits::read(env));
    let launched = launch::launch(env, &handler, &root, prompt, idle, out, control, run);
    if let Err(e) = launched.await {
        run.failed(e);
    }
    let mut messages = handler.out.into_inner().messages;
    if !messages.is_empty() {
        messages.push(done(j, asked));
    }
    Ok((base, messages))
}

/// The end of the ask, for the coordinator. The report goes to the asker alone.
fn done(j: &Job, asked: &Asked) -> Value {
    let mut about = j.task();
    about["ask"] = json!(asked.ask);
    let text = format!(
        "[{}] Done: debug of {} {}; the report is sent.\n",
        j.binding.runtime, asked.field, asked.work
    );
    json!({"kind":"evt.roles.done","about":about,
        "body":{"text":text,"for":"debug","ask":asked.ask}})
}

/// The report with the debugger's `text`, for the seat that asked.
pub fn report(j: &Job, asked: &Asked, text: &str) -> Value {
    let mut about = j.task();
    about["ask"] = json!(asked.ask);
    let mut body = json!({"of":"debug","ask":asked.ask,"text":text});
    body[asked.field] = json!(asked.work);
    json!({"kind":"note.report","to":asked.asker,"about":about,"body":body})
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::job::{contract, example};

    const RUN: &str = "20261218-170500-9c2e41";
    const BUILD: &str = "20261218-164657-83181b";

    fn of_build() -> Value {
        let mut v = example("debug-first-turn");
        let body = v["notes"][0]["note"]["body"].as_object_mut().unwrap();
        body.remove("run");
        body.insert("build".into(), json!(BUILD));
        v
    }

    fn refused(v: &Value, path: &str, value: Value) {
        let mut bad = v.clone();
        let (parent, key) = path.rsplit_once('/').unwrap();
        bad.pointer_mut(parent).unwrap()[key] = value.clone();
        assert!(Job::parse(&bad).is_err(), "{path} {value}");
    }

    #[test]
    fn a_debugger_takes_an_ask_of_one_build_or_one_run() {
        for (v, field, work) in [
            (example("debug-first-turn"), "run", RUN),
            (of_build(), "build", BUILD),
        ] {
            let j = Job::parse(&v).unwrap();
            let asked = j.debug.as_ref().unwrap();
            assert_eq!((asked.field, asked.work.as_str()), (field, work));
            assert_eq!(asked.ask, "evt-0034-7c1e");
            assert_eq!(asked.asker, v["notes"][0]["note"]["body"]["asker"]);
            assert_eq!(tree(&j), "host-b=demo=12=debug");
            // It edits its own tree, and is no writer of the task's.
            assert!(j.edits() && !j.writes() && !j.apart() && j.review.is_none());
        }
        // A new address form, and a control seat or its topic that asked.
        let mut v = of_build();
        let seat = v["seat"].clone();
        let env = v["notes"][0]["note"]["env"].as_object_mut().unwrap();
        env.remove("to");
        env.insert("to_parts".into(), seat);
        for asker in [
            json!({"kind":"control","name":"designer"}),
            json!({"kind":"topic","name":"architect","repo":"demo","issue":12}),
            json!({"kind":"worker","role":"review-final","repo":"demo","issue":12}),
        ] {
            v["notes"][0]["note"]["body"]["asker"] = asker.clone();
            assert_eq!(Job::parse(&v).unwrap().debug.unwrap().asker, asker);
        }
        // What a dead turn left is settled without an ask.
        v.as_object_mut().unwrap().remove("notes");
        assert!(Job::parse(&v).is_err());
        v["owed"] = json!({"turn":"evt-1"});
        assert!(Job::parse(&v).unwrap().debug.is_none());
    }

    #[test]
    fn a_malformed_or_foreign_ask_is_refused() {
        let v = example("debug-first-turn");
        let impl_seat = json!({"kind":"worker","role":"impl","repo":"demo","issue":12});
        for (path, value) in [
            ("/role", json!("implementor")),
            ("/role", json!("reviewer")),
            ("/role", json!("test-writer")),
            ("/seat/role", json!("impl")),
            ("/target/tree", Value::Null),
            ("/target/tree", json!("host-b=demo=12")),
            ("/target/tree", json!("host-b=demo=12=test")),
            ("/target/tree", json!("host-a=demo=12=debug")),
            ("/target/issue", json!(13)),
            ("/create", example("assign")["create"].clone()),
            ("/notes", json!([])),
            (
                "/notes",
                json!([v["notes"][0].clone(), v["notes"][0].clone()]),
            ),
            ("/notes/0/delivery", json!(0)),
            ("/notes/0/note/env/kind", json!("note.assign")),
            ("/notes/0/note/env/kind", json!("note.write-tests")),
            ("/notes/0/note/env/v", json!(2)),
            ("/notes/0/note/env/sender", json!("bridge.host-a")),
            ("/notes/0/note/env/to_parts", v["seat"].clone()),
            ("/notes/0/note/env/about/repo", json!("other")),
            ("/notes/0/note/env/about/issue", json!(13)),
            ("/notes/0/note/env/about/ask", json!("evt-other")),
            ("/notes/0/note/body/ask", json!("two words")),
            ("/notes/0/note/body/text", json!(" ")),
            ("/notes/0/note/body/build", json!(BUILD)),
            ("/notes/0/note/body/run", json!("last")),
            ("/notes/0/note/body/asker", json!("seat-a")),
            ("/notes/0/note/body/asker/issue", json!(13)),
            ("/notes/0/note/body/asker/role", json!("debug")),
            ("/notes/0/note/body/asker/name", json!("designer")),
        ] {
            refused(&v, path, value);
        }
        let mut other = v.clone();
        let env = other["notes"][0]["note"]["env"].as_object_mut().unwrap();
        env.remove("to");
        env.insert("to_parts".into(), impl_seat);
        assert!(Job::parse(&other).is_err());
        let dir = "roles/note.debug.v1.examples/bad/";
        let bad = crate::inputs::CONTRACTS.iter();
        let mut seen = 0;
        for (name, _) in bad.filter(|(name, _)| name.starts_with(dir)) {
            let mut v = v.clone();
            v["notes"][0]["note"]["body"] = contract(name)["body"].take();
            assert!(Job::parse(&v).is_err(), "{name}");
            seen += 1;
        }
        assert!(seen > 0);
        // No other worker takes one.
        let mut author = example("assign");
        author["notes"][0]["note"] = v["notes"][0]["note"].clone();
        assert!(Job::parse(&author).is_err());
    }

    #[test]
    fn the_tree_goes_where_the_build_was() {
        let j = Job::parse(&of_build()).unwrap();
        let (head, base) = ("a".repeat(40), "b".repeat(40));
        let record = json!({"repo":"demo","status":"fail","purpose":"ready","head":head,
            "base_sha":base,"asked":{"request":{"env":{"about":{"repo":"demo","issue":12}}}}});
        let at = placed(&j, BUILD, &record).unwrap();
        assert_eq!(at, json!({"from_build":BUILD,"at":head}));
        let mut gate = record.clone();
        gate["purpose"] = json!("gate");
        let at = placed(&j, BUILD, &gate).unwrap();
        let merge = json!({"head":head,"base":base});
        assert_eq!(at, json!({"from_build":BUILD,"merge":merge}));
        gate.as_object_mut().unwrap().remove("base_sha");
        assert!(placed(&j, BUILD, &gate).is_err());
        for (path, value) in [
            ("/repo", json!("other")),
            ("/status", json!("running")),
            ("/head", json!("main")),
            ("/asked/request/env/about/issue", json!(13)),
        ] {
            let mut bad = record.clone();
            *bad.pointer_mut(path).unwrap() = value;
            assert!(placed(&j, BUILD, &bad).is_err(), "{path}");
        }
    }

    #[test]
    fn the_records_show_that_the_work_is_of_the_task() {
        let mut v = of_build();
        let head = "a".repeat(40);
        let build = |purpose: &str, about: Value, issue: u64| {
            json!({"repo":"demo","status":"fail","purpose":purpose,"head":head,
                "base_sha":head,"asked":{"request":{"env":{"about":about},
                "body":{"issue":issue}}}})
        };
        let j = Job::parse(&v).unwrap();
        // Without the envelope's issue the body's counts, but in a gate that is the pull request.
        assert!(placed(&j, BUILD, &build("iterate", json!({}), 12)).is_ok());
        assert!(placed(&j, BUILD, &build("iterate", json!({}), 13)).is_err());
        let by_pr = |issue| build("gate", json!({"pr":40}), issue);
        assert!(placed(&j, BUILD, &by_pr(12)).is_err());
        assert!(placed(&j, BUILD, &build("gate", json!({"issue":12,"pr":40}), 40)).is_ok());
        assert!(placed(&j, BUILD, &build("gate", json!({"issue":13,"pr":40}), 40)).is_err());
        // An earlier note of the seat is no evidence for this ask.
        let mut later = v.clone();
        later["history"] = json!([{"env":{"about":{"pr":40}},"body":{}}]);
        let later = Job::parse(&later).unwrap();
        assert_eq!(later.pr(), Some(40));
        assert!(placed(&later, BUILD, &by_pr(40)).is_err());
        let event = json!({"repo":"demo","status":"pass","purpose":"artifact","head":head,
            "asked":{"event":{"kind":"evt.lander.landed"}}});
        assert!(placed(&j, BUILD, &event).is_err());
        v["notes"][0]["note"]["env"]["about"]["pr"] = json!(40);
        let j = Job::parse(&v).unwrap();
        assert!(placed(&j, BUILD, &by_pr(40)).is_ok());

        let of = |about: Value, parts: Value| {
            let run = json!({"repo":"demo","build":BUILD,"notify_parts":parts,
                "asked":{"request":{"env":{"about":about}}}});
            tested(&j, RUN, &run)
        };
        let (own, other) = (
            json!({"repo":"demo","issue":12}),
            json!({"repo":"demo","issue":13}),
        );
        assert_eq!(of(own.clone(), own.clone()).unwrap(), BUILD);
        assert_eq!(of(Value::Null, Value::Null).unwrap(), BUILD);
        assert!(of(other.clone(), Value::Null).is_err());
        // A gate's run has no request and no asker, and names its task itself.
        let started = |about: &Value| {
            let run = json!({"repo":"demo","build":BUILD,"purpose":"gate","about":about,
                "asked":{"event":{"kind":"evt.builder.built"}}});
            tested(&j, RUN, &run)
        };
        assert_eq!(started(&own).unwrap(), BUILD);
        assert!(started(&other).is_err());
        assert!(of(Value::Null, other).is_err());
        assert!(tested(&j, RUN, &json!({"repo":"other","build":BUILD})).is_err());
        assert!(tested(&j, RUN, &json!({"repo":"demo"})).is_err());
    }

    #[test]
    fn the_report_and_the_done_name_the_ask() {
        let messages = |v: &Value| {
            let j = Job::parse(v).unwrap();
            let asked = j.debug.as_ref().unwrap();
            (report(&j, asked, "Cause: a race."), done(&j, asked))
        };
        for (v, field, other) in [
            (example("debug-first-turn"), "run", "build"),
            (of_build(), "build", "run"),
        ] {
            let (report, done) = messages(&v);
            let body = &v["notes"][0]["note"]["body"];
            assert_eq!(report["to"], body["asker"]);
            assert_eq!(report["body"][field], body[field]);
            assert!(report["body"].get(other).is_none());
            assert_eq!(report["body"]["of"], "debug");
            assert_eq!(done["body"]["for"], "debug");
            for message in [&report, &done] {
                assert_eq!(message["body"]["ask"], body["ask"]);
                let about = json!({"repo":"demo","issue":12,"ask":body["ask"]});
                assert_eq!(message["about"], about);
            }
        }
    }

    #[test]
    fn the_prompt_has_the_work_the_log_and_the_one_answer() {
        let told = |v: &Value| {
            let j = Job::parse(v).unwrap();
            let asked = j.debug.as_ref().unwrap();
            prompt::debug(&j, asked, "abc", None, &Limits::default())
        };
        let run = told(&example("debug-first-turn"));
        for part in [
            "debug-demo#12",
            "(debugger)",
            &format!("hgl-ai test log {RUN}"),
            "--kind report",
            "evt-0034-7c1e",
            "hgl-ai issues find",
            "note-0019-7c1e",
        ] {
            assert!(run.contains(part), "{part}: {run}");
        }
        let build = told(&of_build());
        assert!(build.contains(&format!("hgl-ai build log {BUILD}")));
        for s in [run, build] {
            for kind in ["ready", "receipt", "blocked", "debug", "write-tests"] {
                assert!(!s.contains(&format!("--kind {kind}")), "{kind}: {s}");
            }
            assert!(!s.contains("hgl-ai ask"), "{s}");
        }
    }
}
