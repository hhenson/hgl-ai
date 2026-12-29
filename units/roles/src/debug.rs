//! The debugger's turns for one `note.debug` (hgl-ai#5371, workflow 10). A run may edit the
//! task's debug tree, which tree puts at the commit of the build that failed, and nothing
//! else. The round end commits its edits to a probe branch of the ask (hgl-ai#5394), so the
//! builder and the tester can try them: their answer starts the next turn. What the debugger
//! found goes to the seat that asked, as a `note.report`, and the role adds the
//! `evt.roles.done` that ends the ask. Nothing of it reaches the task's tree or its branch.
//! What no commit has is taken out before the tree is freed, since tree moves or removes no
//! copy that has edits.
use crate::{
    Env, Git, Trees, base, check_head,
    close::addressed,
    distil::document,
    job::{Item, Job, build_id, id, matches, turn_id},
    launch::{self, Run},
    limits::Limits,
    note_send::{TurnHandler, TurnSend, new_build_id},
    pin, prepared,
    prepared::Bridge,
    prompt, record,
    redact::single_line,
    run_lock::{Idle, RunLock},
    soft_limit::Control,
    test_writer::{Tested, check_steps},
    turn::{claim_lock, fail, probe, session, state_dir},
    way,
    work::WorkRecord,
};
use anyhow::{Context as _, Result, bail, ensure};
use hgl_ai_kit::{command::Done, hub::Seat};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    io::Write,
    path::{Path, PathBuf},
};

pub const ROLE: &str = "debugger";
pub const REPORT_ALONE: &str = "a debugger's turn sends one report and nothing else: \
     `hgl-ai note send --kind report --body-file -`. What you could not find goes in it too";
const ONE_END: &str =
    "this turn has its answer already: a turn ends with one build or with one report";
const BUILD_USAGE: &str = "usage: hgl-ai roles run-build [--tests A,B [--times N] [--custom]]";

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
    /// The pull request that the ask names.
    pub pr: Option<u64>,
}

/// The one ask of the turn. None: it brings what a build or a test run gave, or it only
/// settles what a dead turn left.
/// [`Job::parse`] has checked the seat, its tree and the binding.
pub fn parse(j: &Job) -> Result<Option<Asked>> {
    ensure!(j.create.is_none(), "a debugger's tree is a copy");
    let Some(notes) = j.notes.as_deref() else {
        ensure!(j.owed.is_some(), "no ask and no owed round end");
        return Ok(None);
    };
    let answers = |i: &Item| {
        let kind = i.note["env"]["kind"].as_str();
        matches!(kind, Some("note.build" | "note.test"))
    };
    if !notes.is_empty() && notes.iter().all(answers) {
        let asked = j.handoff.as_ref();
        let asked = asked.map(|h| &h["record"]["role"]["asked"]);
        for item in notes {
            ensure!(
                item.delivery > 0
                    && item.note["env"]["id"].as_str().is_some_and(id)
                    && item.note["body"].is_object(),
                "bad delivery"
            );
            // It checks the sender and the task too.
            crate::replies::check(&j.seat, asked, &item.note, item.matched.as_ref())?;
        }
        return Ok(None);
    }
    let [item] = notes else {
        bail!("expected one ask for a debug");
    };
    ensure!(item.delivery > 0, "bad delivery");
    Asked::of(j, &item.note).map(Some)
}

impl Asked {
    fn of(j: &Job, note: &Value) -> Result<Self> {
        let (env, body) = (&note["env"], &note["body"]);
        let about = &env["about"];
        ensure!(
            env["id"].as_str().is_some_and(id)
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
        Ok(Self {
            field,
            work: work.with_context(|| format!("invalid {field}"))?.into(),
            ask: ask.context("invalid ask")?.into(),
            asker: body["asker"].clone(),
            pr: about["pr"].as_u64(),
        })
    }

    /// The newest ask among the notes of the worker's earlier turns. A worker that was bound
    /// to another host has it from there alone.
    fn earlier(j: &Job) -> Option<&Value> {
        let mut notes = j.history.iter().flatten().rev();
        let note = notes.find(|n| n["env"]["kind"] == "note.debug")?;
        Self::of(j, note).is_ok().then_some(note)
    }

    /// One branch for each ask: a later ask can be of a commit that does not hold the first
    /// one's edits, and no push is forced.
    fn branch(&self, j: &Job) -> String {
        let digest = format!("{:x}", Sha256::digest(&self.ask));
        format!("probe/q{}-debug-{}", j.issue(), &digest[..12])
    }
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
fn placed(j: &Job, pr: Option<u64>, build: &str, record: &Value) -> Result<Value> {
    let asked = &record["asked"]["request"];
    let about = &asked["env"]["about"];
    let ours = match (&about["issue"], record["purpose"] == "gate") {
        // In a gate's request the body's `issue` is the pull request.
        // `pr` is of this ask alone: another one says nothing of this build.
        (Value::Null, true) => pr.is_some_and(|pr| about["pr"] == pr),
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

/// Read where the tree goes, and what was built there, from the records of the work that was
/// asked about.
async fn place(bridge: &Bridge, j: &Job, asked: &Asked) -> Result<(Value, Tested)> {
    let mut build = asked.work.clone();
    if asked.field == "run" {
        let run = document(bridge, &format!("doc.tester.run.{}", asked.work)).await?;
        ensure!(!run.is_null(), "there is no record of run {}", asked.work);
        build = tested(j, &asked.work, &run)?;
    }
    let record = document(bridge, &format!("doc.builder.build.{build}")).await?;
    ensure!(!record.is_null(), "there is no record of build {build}");
    let at = placed(j, asked.pr, &build, &record)?;
    Ok((at, Tested::read(j, &build, &record)?))
}

/// An ask that this host works on, over all its turns.
#[derive(Clone, Serialize, Deserialize)]
struct Work {
    /// The `note.debug`.
    note: Value,
    /// Where `tree copy` puts the tree for it, and the build that it is of.
    at: Value,
    tested: Tested,
    /// The probe branch's head that the forge has. None: nothing was pushed for the ask.
    head: Option<String>,
    /// The commit that a run started at whose round end is not on the forge.
    owes: Option<String>,
    /// The build that was last asked for.
    run: Option<String>,
    /// Why the last round end dropped files, where it did.
    dropped: Option<String>,
    /// The number of the worker's binding that last worked on it here.
    binding: u64,
}

impl Work {
    fn is(&self, note: &Value) -> bool {
        self.note["body"] == note["body"]
    }

    /// The edits so far, else the commit that was built.
    fn place(&self) -> Value {
        match &self.head {
            Some(head) => json!({"from_build":self.at["from_build"],"at":head}),
            None => self.at.clone(),
        }
    }
}

/// What the role keeps of its use of the tree, so that a later turn can end what a killed
/// one left.
#[derive(Clone, Default, Serialize, Deserialize)]
struct Use {
    /// The request to `tree copy`, with the tree's user.
    ask: Value,
    /// The checkout, once tree has made it, and where its Git directory was then.
    src: Option<PathBuf>,
    git: Option<PathBuf>,
    /// The place of the tree, with the journal of its commits.
    dir: Option<PathBuf>,
    /// Whether the tree can still have edits or the user.
    open: bool,
    work: Option<Work>,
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
    /// The round end that [`Tree::end`] made last.
    paid: Option<probe::Paid>,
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
        Ok(Self {
            key,
            file,
            now,
            paid: None,
        })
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

    fn change(&mut self, change: impl FnOnce(&mut Work)) -> Result<()> {
        let mut now = self.now.clone();
        if let Some(work) = &mut now.work {
            change(work);
        }
        self.keep(now)
    }

    /// The checkout, where there is one still. The place can be removed meanwhile.
    fn trees(&self) -> Option<Trees> {
        let src = self.now.src.as_ref().filter(|src| src.is_dir())?;
        Some(Trees::new(src.clone(), Git::default()))
    }

    /// The newest commit of the tree that the forge has.
    fn head(&self) -> Option<&str> {
        let pushed = self.now.work.as_ref().and_then(|w| w.head.as_deref());
        if pushed.is_some() {
            return pushed;
        }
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
        Ok(match &row["user"] {
            Value::Null => Holder::Unnamed,
            user if self.own_user(user) => Holder::Ours,
            _ => Holder::Other,
        })
    }

    fn own_user(&self, user: &Value) -> bool {
        let ours = &self.now.ask["user"];
        // The ID of a turn is of that turn alone.
        user["kind"] == ours["kind"] && user["turn"] == ours["turn"]
    }

    /// End what a killed turn left, if anything. Its claim can have been released since, and
    /// another user can have the tree or have worked in it. So nothing is committed or taken
    /// out unless tree says that the dead turn has the tree, which then keeps every other
    /// user off it.
    async fn recover(&mut self, env: &Env, j: &Job, control: &mut Control<'_>) -> Result<()> {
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
        match control.step(copy).await {
            // It has no edits, and tree can have put it off the branch of a commit that the
            // dead turn made and did not note.
            Ok(_) => self.back(j, control)?,
            Err(e) => match self.holder(env, control).await? {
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
            },
        }
        self.end(env, j, false, control).await
    }

    /// Go back to the branch of the round end that is owed. Without that branch there is no
    /// commit of it: tree vouches that the forge has all there is.
    fn back(&mut self, j: &Job, control: &Control<'_>) -> Result<()> {
        let Some((branch, dir, start)) = self.owing(j)? else {
            return Ok(());
        };
        if let Err(e) = probe::again(j, &branch, dir, &start, control) {
            tracing::warn!("nothing is left of an owed round end: {e:#}");
            self.change(|w| w.owes = None)?;
        }
        Ok(())
    }

    /// The branch, the place and the first commit of a round end that is not on the forge.
    fn owing(&self, j: &Job) -> Result<Option<(String, PathBuf, String)>> {
        let Some((work, start)) = self
            .now
            .work
            .as_ref()
            .and_then(|w| Some((w, w.owes.clone()?)))
        else {
            return Ok(None);
        };
        let dir = self.now.dir.clone().context("no place of the debug tree")?;
        Ok(Some((Asked::of(j, &work.note)?.branch(j), dir, start)))
    }

    /// Commit what the run left and push it to the probe branch.
    async fn pay(&mut self, j: &Job, build: bool, control: &mut Control<'_>) -> Result<()> {
        let Some((branch, dir, start)) = self.owing(j)? else {
            return Ok(());
        };
        let src = self.now.src.as_ref().context("no debug tree")?;
        ensure!(crate::git_dir(src) == self.now.git, OTHER_GIT);
        let paid = probe::pay(j, &branch, dir, &start, build, control).await?;
        let Some(paid) = paid else {
            return self.change(|w| w.owes = None);
        };
        let end = &paid.end;
        let refusal = (end["pushed"] != true).then(|| {
            let why = end["refusal"].as_str().unwrap_or("no reason is known");
            let why = format!("the edits are not on the forge: {why}");
            way::with(&why, &way::renew(&j.key()))
        });
        let head = end["head"].as_str().map(str::to_owned);
        let dropped = paid.dropped.clone();
        let pushed = refusal.is_none();
        self.change(|w| {
            // The files are gone, also where the push has to be tried again: that try finds
            // none to drop, and keeps the reason of this one.
            w.dropped = dropped.or(w.dropped.take());
            if pushed {
                w.head = head;
                w.owes = None;
            }
        })?;
        if pushed {
            paid.leave();
        }
        self.paid = Some(paid);
        match refusal {
            Some(why) => bail!(why),
            None => Ok(()),
        }
    }

    /// Push the edits, take out what is in no commit and give the tree back. The user of the
    /// record has it. No process of a run may be left. A tree whose edits are not pushed
    /// stays with its user. `build`: the branch is needed also where nothing was edited.
    async fn end(
        &mut self,
        env: &Env,
        j: &Job,
        build: bool,
        control: &mut Control<'_>,
    ) -> Result<()> {
        if !self.now.open {
            return Ok(());
        }
        if let Some(trees) = self.trees() {
            Box::pin(self.pay(j, build, control)).await?;
            trees.discard(self.now.git.as_deref())?;
        }
        self.free(env, control).await
    }

    async fn free(&mut self, env: &Env, control: &mut Control<'_>) -> Result<()> {
        let free = json!({"key":self.key,"user":self.now.ask["user"]});
        let stop = control.stop.clone();
        let asked = launch::request(env, "hgl-ai", &["tree", "free"], &free, &stop);
        match control.step(asked).await {
            Ok(answer) => ensure!(
                answer["key"] == self.key && answer["freed"].is_boolean(),
                "tree free did not confirm release of {}",
                self.key
            ),
            Err(e) => {
                let other = e
                    .downcast_ref::<launch::InUse>()
                    .and_then(|busy| busy.holder.as_ref())
                    .is_some_and(|user| identified_user(user) && !self.own_user(user));
                if !other {
                    return Err(e);
                }
            }
        }
        self.close()
    }

    /// The record's user has nothing in the tree any more.
    fn close(&mut self) -> Result<()> {
        let mut now = self.now.clone();
        now.open = false;
        if let Some(work) = &mut now.work {
            work.owes = None;
        }
        self.keep(now)
    }
}

fn identified_user(user: &Value) -> bool {
    match user["kind"].as_str() {
        Some("turn") => {
            user["turn"].as_str().is_some_and(turn_id)
                && serde_json::from_value::<Seat>(user["seat"].clone()).is_ok()
                && user["build"].is_null()
                && user["run"].is_null()
        }
        Some("build") => {
            user["build"].as_str().is_some_and(build_id)
                && user["seat"].is_null()
                && user["turn"].is_null()
                && user["run"].is_null()
        }
        Some("run") => {
            user["run"].as_str().is_some_and(build_id)
                && user["seat"].is_null()
                && user["turn"].is_null()
                && user["build"].is_null()
        }
        _ => false,
    }
}

const OTHER_GIT: &str = "the debug tree points to another Git directory than before its run";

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
        ensure!(same, OTHER_GIT);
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
    let key = j.tree_key();
    // Of this tree alone: the author can have a turn in the task's own meanwhile.
    let _claim = claim_lock(env, &key)?;
    let runs = RunLock::new(env, &key)?;
    let idle = runs.settle().await?;
    let mut tree = Tree::read(env, key)?;
    let work = tree.now.work.as_ref();
    let settled = work.is_some_and(|w| w.owes.is_some());
    tree.recover(env, j, control).await?;

    let mut draft = record::Draft::new(j);
    let mut result = json!({"outcome":"clean","messages":[]});
    // Without a commit of the dead turn, the forge has what the tree was asked for.
    let owed_end = |tree: &Tree, paid: Option<probe::Paid>| {
        let owed = j.owed.as_ref()?;
        let committed = paid.as_ref().is_some_and(|p| p.committed);
        let mut end = match paid {
            Some(paid) => paid.end,
            None => nothing(tree.head()?),
        };
        if committed {
            end["committed"] = end["head"].clone();
        }
        end["turn"] = json!(owed.turn);
        Some(end)
    };
    let recovered = tree.paid.take();
    if let Some(end) = owed_end(&tree, recovered) {
        result["owed_end"] = end;
    }
    if j.notes.is_none() {
        let end = result.get("owed_end").cloned();
        let end = end.with_context(|| {
            way::with(
                "nothing is known of the debug tree whose round end is owed",
                &way::renew(&j.key()),
            )
        })?;
        draft.round_end(&end, end.get("committed").is_some());
        result["handoff"] = handoff(j, &tree, &end, j.asked());
        result["record"] = draft.finish(j, &result, "", &tree.file, None);
        return Ok(result);
    }

    let mut run = Run::default();
    let mut start = String::new();
    let mut prepared = false;
    let ran = run_in(
        (env, j, settled),
        &mut tree,
        (&mut start, &mut prepared),
        idle,
        out,
        control,
        &mut run,
    )
    .await;
    // Without a record of the tree the debt is paid once tree gave a clean one.
    if result.get("owed_end").is_none()
        && !start.is_empty()
        && let Some(end) = owed_end(&tree, None)
    {
        result["owed_end"] = end;
    }
    let mut base = None;
    let mut build = None;
    match ran {
        Ok((read, messages, wanted)) => {
            base = Some(read);
            build = wanted;
            result["messages"] = json!(messages);
            if let Some(why) = &run.error {
                fail(j, &mut result, why, run.ending.take());
            } else if run.quota {
                result["outcome"] = json!("quota");
                result["why"] = json!("allowance spent");
            } else if messages.is_empty() && build.is_none() {
                let why = "the debugger gave no report and asked for no build";
                fail(j, &mut result, why, None);
            }
        }
        Err(e) => {
            let why = e.to_string();
            if let Some((why, ending)) = control.ended() {
                fail(j, &mut result, &why, Some(ending));
            } else {
                let busy = why == "in-use";
                result["outcome"] = json!(if busy { "busy" } else { "prep-failed" });
                let why = if busy { format!("{e:#}") } else { why };
                result["why"] = json!(single_line(&why, 512));
            }
        }
    }
    // Only a turn that ended well answers: the ask of another one is still open.
    if result["outcome"] != "clean" {
        result["messages"] = json!([]);
        build = None;
    }
    if let Some(proof) = run.proof.take() {
        result["run"] = proof;
    }
    // The report stands whatever becomes of the tree. The round end is owed then, so the
    // bridge has a turn try this again: tree does not remove the place until it is done.
    let ended = match runs.settle().await {
        Ok(_idle) => tree.end(env, j, build.is_some(), control).await,
        Err(e) => Err(e.context("this turn's run may go on")),
    };
    let paid = tree.paid.take();
    let committed = paid.as_ref().is_some_and(|p| p.committed);
    let mut end = match paid {
        Some(paid) => paid.end,
        None => nothing(tree.head().unwrap_or(&start)),
    };
    let mut asked = j.waits();
    let failed = ended.err().map(|e| format!("{e:#}"));
    if let Some(why) = &failed {
        tracing::warn!("the debug tree is not given back: {why}");
        if result["outcome"] == "clean" {
            // As any turn that owes its round end. What it has to say goes out all the same.
            let why = format!("the debug tree is not given back: {why}");
            fail(j, &mut result, &why, None);
        }
        // The builder could not take the tree. The request of a failed turn comes again.
        build = None;
        asked = j.asked();
        end["pushed"] = json!(false);
        end["refusal"] = json!(single_line(why, 512));
    }
    if let Some(work) = tree.now.work.clone() {
        let messages = result["messages"].as_array_mut();
        let mut messages = messages.into_iter().flatten();
        if let Some(report) = messages.find(|m| m["kind"] == "note.report") {
            work.tell(j, report, failed.as_deref())?;
        }
        if let Some(wanted) = build {
            if let Some(why) = &work.dropped {
                // The commit is not what the run wanted built. Its next try is told why.
                let why = format!("no build was asked for: files were refused and dropped: {why}");
                fail(j, &mut result, &why, None);
            } else {
                let id = new_build_id();
                let message = wanted.message(j, &work, &id, &end["head"]);
                if let Some(messages) = result["messages"].as_array_mut() {
                    messages.push(message);
                }
                if let Err(e) = tree.change(|w| w.run = Some(id)) {
                    tracing::warn!("the next turn is not told of its build: {e:#}");
                }
            }
        }
    }
    if run.launched
        && let Some(messages) = result["messages"].as_array_mut()
    {
        messages.push(record::usage(j, &run));
    }
    // The bridge takes a round end only of a turn that it gave leave. The record of such a
    // turn names its own commit alone: the one of an owed round end is in `owed_end`.
    if prepared {
        draft.round_end(&end, committed);
        let mut handoff = handoff(j, &tree, &end, asked);
        if result["outcome"] == "clean"
            && let Some(model) = run
                .capture
                .as_ref()
                .and_then(|c| c.model(&j.turn_id))
                .or_else(|| record::model(&j.turn_id, &run.result))
        {
            handoff["model"] = model;
        }
        result["handoff"] = handoff;
        result["round_end"] = end;
    } else if let Some(end) = result.get("owed_end").cloned() {
        draft.round_end(&end, end.get("committed").is_some());
        result["handoff"] = handoff(j, &tree, &end, j.asked());
    }
    if let Some(base) = base {
        base.state(env, j, &mut result, &run);
    }
    let ran = run.launched.then_some(&run);
    result["record"] = draft.finish(j, &result, &start, &tree.file, ran);
    if let Some(run) = ran {
        crate::record::worker_message(j, &mut result, run);
    }
    Ok(result)
}

/// A round end with no commit, where the forge has `head`.
fn nothing(head: &str) -> Value {
    json!({"head":head,"commits":[],"branch":"probe","pushed":true})
}

/// The role's part of the handoff. Another host goes on from its head.
fn handoff(j: &Job, tree: &Tree, end: &Value, asked: Vec<Value>) -> Value {
    let mut role =
        json!({"turn":j.turn_id,"head":end["head"],"commits":end["commits"],"asked":asked});
    if end["pushed"] != true {
        role["owed"] = json!(true);
        if let Some(head) = tree.head() {
            role["head"] = json!(head);
        }
    }
    json!({ "role": role })
}

/// Settle which ask the turn is for, and where its edits stand. A worker that was bound
/// anew, perhaps on another host, has the ask in its earlier notes and the head in its
/// handoff. `settled`: this turn took up a round end here, which that handoff is before.
async fn admit(
    bridge: &Bridge,
    j: &Job,
    kept: Option<Work>,
    settled: bool,
    control: &mut Control<'_>,
) -> Result<(Work, Asked)> {
    let number = j.binding.number;
    let moved = kept.as_ref().is_none_or(|w| w.binding != number);
    let before = Asked::earlier(j);
    let note = match &j.debug {
        Some(_) => j.items().first().map(|i| &i.note),
        None if moved => before,
        None => None,
    };
    let body = |note: Option<&Value>| note.map(|n| n["body"].clone());
    let mut again = j.debug.is_none() || (note.is_some() && body(note) == body(before));
    let mut work = match (kept, note) {
        (Some(work), None) => work,
        // The same ask again goes on from the edits that it has.
        (Some(work), Some(note)) if work.is(note) => {
            again = true;
            work
        }
        (_, Some(note)) => {
            let asked = Asked::of(j, note)?;
            let (at, tested) = control.step(place(bridge, j, &asked)).await?;
            Work {
                note: note.clone(),
                at,
                tested,
                head: None,
                owes: None,
                run: None,
                dropped: None,
                binding: number,
            }
        }
        (None, None) => bail!("no ask for a debug is open on this host"),
    };
    if moved && again && !settled {
        let head = j.handoff.as_ref();
        let head = head.and_then(|h| h["record"]["role"]["head"].as_str());
        // A round end without edits names the commit that was built.
        let head = head.filter(|h| *h != work.tested.head);
        work.head = head.map(str::to_owned).or(work.head);
    }
    work.binding = number;
    let asked = Asked::of(j, &work.note)?;
    Ok((work, asked))
}

/// Take the tree, run the model in it, and give what the turn has to say: the report and the
/// done, or the build that it wants, or nothing. `start` is the commit of the tree, and
/// `prepared` whether the bridge gave leave to act. An error is of the time before the run,
/// and says that none was started.
async fn run_in(
    (env, j, settled): (&Env, &Job, bool),
    tree: &mut Tree,
    (start, prepared): (&mut String, &mut bool),
    idle: Idle,
    out: &mut dyn Write,
    control: &mut Control<'_>,
    run: &mut Run,
) -> Result<(base::Base, Vec<Value>, Option<Wanted>)> {
    let bridge = control.bridge.clone();
    let bridge = bridge.context("a debugger's turn needs its bridge, which has the build")?;
    let kept = tree.now.work.clone();
    let (work, asked) = admit(&bridge, j, kept, settled, control).await?;
    let asked = &asked;
    let at = work.place();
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
        work: Some(work.clone()),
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
        dir: Some(root.clone()),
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
    // A handoff can be of an earlier ask, whose edits are of another commit.
    let holds = trees.holds(&trees.checkout, start, &work.tested.head);
    if work.head.is_some() && matches!(holds, Ok(false)) {
        tree.change(|w| w.head = None)?;
        bail!(
            "the edits so far do not stand on the commit of the build: the next turn begins there"
        );
    }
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
        start: None,
        scope: None,
        kept: &kept,
        tests: None,
        debug: Some(asked),
        out: Default::default(),
    };
    let build = output(&root, &trees.checkout);
    let branch = asked.branch(j);
    let trial = Trial {
        branch: &branch,
        edited: work.head.is_some(),
        run: work.run.as_deref(),
        dropped: work.dropped.as_deref(),
    };
    let limits = Limits::read(env);
    let prompt =
        prompt::start(&base) + &prompt::debug(j, asked, start, &trial, build.as_deref(), &limits);
    probe::begin(j, &branch, root.clone(), start, control)?;
    // From here a crash leaves edits, and the next turn commits them.
    tree.change(|w| {
        w.owes = Some(start.clone());
        w.dropped = None;
    })?;
    let launched = launch::launch(env, &handler, &root, prompt, idle, out, control, run);
    if let Err(e) = launched.await {
        run.failed(e);
    }
    let events = handler.out.into_inner();
    let mut messages = events.messages;
    if !messages.is_empty() {
        messages.push(done(j, asked));
    }
    Ok((base, messages, events.build))
}

/// What the prompt says of the edits so far.
#[derive(Default)]
pub struct Trial<'a> {
    pub branch: &'a str,
    /// Whether the tree has edits of earlier turns.
    pub edited: bool,
    /// The build that was last asked for.
    pub run: Option<&'a str>,
    /// Why the last round end dropped files.
    pub dropped: Option<&'a str>,
}

impl Work {
    /// Add to `report` what the forge has of the edits, and say what it lacks. `failed`: why
    /// the tree was not given back.
    fn tell(&self, j: &Job, report: &mut Value, failed: Option<&str>) -> Result<()> {
        let body = &mut report["body"];
        if let Some(head) = &self.head {
            body["branch"] = json!(Asked::of(j, &self.note)?.branch(j));
            body["head"] = json!(head);
        }
        let mut lacks = Vec::new();
        if let (Some(_), Some(why)) = (&self.owes, failed) {
            lacks.push(format!("The last edits are not pushed: {why}"));
        }
        if let Some(why) = &self.dropped {
            lacks.push(format!(
                "Files were refused, and the branch lacks them: {why}"
            ));
        }
        for why in lacks {
            let text = body["text"].as_str().unwrap_or_default().trim_end();
            let text = format!("{text}\n\nFrom the role: {}\n", single_line(&why, 512));
            body["text"] = json!(text);
        }
        Ok(())
    }
}

/// `hgl-ai roles run-build`, as the run gives it to the role.
#[derive(Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Wanted {
    /// The steps of `tests.toml` to run once it has built.
    tests: Vec<String>,
    times: Option<u64>,
    /// Compile the tests alone, against the build whose test run failed.
    custom: bool,
}

pub async fn build_in_turn(env: &Env, args: &[String]) -> Result<Done> {
    let turn = TurnSend::detect(env, "roles run-build")?;
    let sent = turn.submit("run_build", &Wanted::parse(args)?).await?;
    let text = "Build deferred to the round end, after the push. This is no result: it starts a \
                later turn.";
    Ok(Done::new(sent, text))
}

impl Wanted {
    fn parse(args: &[String]) -> Result<Self> {
        let mut wanted = Self::default();
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            let (name, mut given) = match arg.split_once('=') {
                Some((name, value)) => (name, Some(value)),
                None => (arg.as_str(), None),
            };
            if name == "--custom" {
                ensure!(given.is_none() && !wanted.custom, BUILD_USAGE);
                wanted.custom = true;
                continue;
            }
            if given.is_none() {
                given = args.next().map(String::as_str);
            }
            let value = given.context(BUILD_USAGE)?;
            match name {
                "--tests" if wanted.tests.is_empty() => {
                    wanted.tests = value.split(',').map(str::to_owned).collect();
                }
                "--times" if wanted.times.is_none() => {
                    wanted.times = Some(value.parse().context(BUILD_USAGE)?);
                }
                _ => bail!(BUILD_USAGE),
            }
        }
        Ok(wanted)
    }

    fn check(&self, asked: &Asked) -> Result<()> {
        if self.tests.is_empty() {
            ensure!(self.times.is_none() && !self.custom, BUILD_USAGE);
            return Ok(());
        }
        check_steps(&self.tests)?;
        let times = self.times.unwrap_or(1);
        ensure!((1..=1000).contains(&times), "--times is from 1 to 1000");
        ensure!(
            !self.custom || asked.field == "run",
            "--custom compiles tests against a build that passed, and the build of this ask \
             failed: leave it out"
        );
        Ok(())
    }

    /// The request for the build `id` at `head`, which the forge has.
    fn message(&self, j: &Job, work: &Work, id: &str, head: &Value) -> Value {
        let purpose = if self.custom { "custom" } else { "iterate" };
        let tested = &work.tested;
        let mut body = json!({"id":id,"repo":j.repo(),"issue":j.issue(),"head":head,
            "purpose":purpose,"unit":tested.unit,"tree":j.tree_key()});
        if self.custom {
            body["for"] = work.at["from_build"].clone();
        }
        if !self.tests.is_empty() {
            body["test"] = json!({"steps":self.tests,"times":self.times.unwrap_or(1)});
        }
        for (key, value) in [("platform", &tested.platform), ("arch", &tested.arch)] {
            if let Some(value) = value {
                body[key] = json!(value);
            }
        }
        json!({"kind":"req.builder.run","about":j.task(),"body":body})
    }
}

impl TurnHandler<'_> {
    pub fn run_build(&self, wanted: Wanted) -> Result<Value, String> {
        self.defer_build(wanted).map_err(|e| e.to_string())
    }

    fn defer_build(&self, wanted: Wanted) -> Result<Value> {
        let asked = self
            .debug
            .context("only a debugger's turn builds edits of its own")?;
        wanted.check(asked)?;
        let mut out = self.out.borrow_mut();
        ensure!(out.build.is_none() && out.messages.is_empty(), ONE_END);
        let mut told = json!(wanted);
        told["deferred"] = json!(true);
        out.build = Some(wanted);
        Ok(told)
    }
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

    /// [`super::placed`] for the ask of the turn.
    fn placed(j: &Job, build: &str, record: &Value) -> Result<Value> {
        super::placed(j, j.debug.as_ref().unwrap().pr, build, record)
    }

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
            assert_eq!(j.tree_key(), "host-b=demo=12=debug");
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
    fn the_answer_to_a_build_is_no_ask() {
        let mut v = example("debug-first-turn");
        let ask = v["notes"][0]["note"].take();
        let mut note = contract("roles/note.test.v1.examples/ok/fail.json");
        let host = note["body"]["host"].as_str().unwrap().to_owned();
        note["env"]["sender"] = json!(format!("tester.{host}"));
        v["notes"][0]["note"] = note;
        let j = Job::parse(&v).unwrap();
        assert!(j.debug.is_none() && Asked::earlier(&j).is_none());
        for (path, value) in [
            ("/notes/0/delivery", json!(0)),
            ("/notes/0/note/env/sender", json!("coordinator")),
            ("/notes/0/note/env/about/issue", json!(13)),
            ("/notes/0/note/env/kind", json!("note.assign")),
        ] {
            refused(&v, path, value);
        }
        // An ask comes alone.
        let mut both = v.clone();
        let mut item = v["notes"][0].clone();
        item["note"] = ask.clone();
        both["notes"].as_array_mut().unwrap().push(item);
        assert!(Job::parse(&both).is_err());
        // Another host has the ask from the earlier notes.
        v["history"] = json!([ask]);
        let j = Job::parse(&v).unwrap();
        assert_eq!(Asked::earlier(&j), Some(&ask));
    }

    #[test]
    fn a_build_names_its_tests_and_what_it_is_against() {
        let wanted = |text: &str| {
            let args: Vec<_> = text.split_whitespace().map(str::to_owned).collect();
            Wanted::parse(&args)
        };
        let run = Job::parse(&example("debug-first-turn")).unwrap();
        let build = Job::parse(&of_build()).unwrap();
        let (run, build) = (run.debug.unwrap(), build.debug.unwrap());
        for good in ["", "--tests a,b-c", "--tests=a --times=1000"] {
            let wanted = wanted(good).unwrap();
            assert!(
                wanted.check(&run).is_ok() && wanted.check(&build).is_ok(),
                "{good}"
            );
        }
        // Without a build that passed there is nothing to compile a custom test against.
        let custom = wanted("--custom --tests a").unwrap();
        assert!(custom.check(&run).is_ok() && custom.check(&build).is_err());
        for bad in [
            "a",
            "--tests",
            "--tests=",
            "--tests a,a",
            "--tests A",
            "--tests a --tests b",
            "--times 2",
            "--tests a --times 0",
            "--tests a --times 1001",
            "--tests a --times two",
            "--custom",
            "--custom=yes --tests a",
            "--unit demo",
        ] {
            let checked = wanted(bad).and_then(|w| w.check(&run));
            assert!(checked.is_err(), "{bad}");
        }
    }

    #[test]
    fn the_prompt_has_the_work_the_log_and_the_one_answer() {
        let told = |v: &Value| {
            let j = Job::parse(v).unwrap();
            let asked = j.debug.as_ref().unwrap();
            let trial = Trial {
                branch: "probe/q12-debug-x",
                ..Trial::default()
            };
            prompt::debug(&j, asked, "abc", &trial, None, &Limits::default())
        };
        let run = told(&example("debug-first-turn"));
        for part in [
            "debug-demo#12",
            "(debugger)",
            &format!("hgl-ai test log {RUN}"),
            "--kind report",
            "evt-0034-7c1e",
            "hgl-ai issues find",
            "hgl-ai issues show REPO#N",
            "note-0019-7c1e",
            "hgl-ai roles run-build",
            "probe/q12-debug-x",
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
