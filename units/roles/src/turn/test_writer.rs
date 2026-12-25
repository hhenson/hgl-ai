//! The turn of a test writer (hgl-ai#5372). It works in the task's test tree, which `tree copy`
//! puts at the commit of the build under test, and its round end goes to a probe branch. So
//! nothing of it reaches the task's tree or its branch, and the bridge is told `writes` false.
use super::*;
use crate::{
    distil::document,
    test_writer::{Ask, Open, Tested},
};
use std::io::ErrorKind;

/// `git` with no hook of the repository.
const NO_HOOKS: [&str; 2] = ["-c", "core.hooksPath=/dev/null"];

/// The open ask of the test tree `key` on this host.
struct Kept {
    path: PathBuf,
    open: Option<Open>,
}

impl Kept {
    fn read(env: &Env, key: &str) -> Result<Self> {
        let path = state_dir(env)?.join(format!("{key}.ask.json"));
        let open = match crate::read_regular(&path) {
            Ok(text) => Some(serde_json::from_str(&text).context("the test writer's kept ask")?),
            Err(e) if e.kind() == ErrorKind::NotFound => None,
            Err(e) => return Err(e).context("the test writer's kept ask"),
        };
        Ok(Self { path, open })
    }

    fn open(&mut self) -> Result<&mut Open> {
        self.open
            .as_mut()
            .context("no ask for tests is open on this host")
    }

    fn save(&self) -> Result<()> {
        let dir = self.path.parent().context("no state directory")?;
        let mut new = tempfile::NamedTempFile::new_in(dir)?;
        serde_json::to_writer(&mut new, &self.open)?;
        new.persist(&self.path)?;
        Ok(())
    }
}

/// The checkout of the test tree at `dir`, as the round end takes it: on the probe branch.
fn checkout(
    j: &Job,
    open: &Open,
    dir: PathBuf,
    start: &str,
    control: &Control<'_>,
) -> Result<Checkout> {
    let branch = open.branch(j.issue());
    let meta = json!({"repo":j.repo(),"issue":j.issue(),"start":start,"branch":branch});
    let file = serde_json::from_value(meta.clone())?;
    let mut ck = Checkout::open(dir, file, meta, true)?;
    ck.trees.git.under(control.stop.clone());
    Ok(ck)
}

impl Checkout {
    fn quiet_git(&self, args: &[&str]) -> Result<()> {
        let args = NO_HOOKS.iter().chain(args);
        self.trees.git.run(&self.trees.checkout, args)?;
        Ok(())
    }

    /// The round end of a test writer: its commit, on the forge at the probe branch.
    async fn probe_end(&self, start: &str, until: Until) -> (Value, bool) {
        let (mut end, committed) = self.round_end(start, until).await;
        end["branch"] = json!("probe");
        (end, committed)
    }

    /// Pay the round end of a run that an earlier turn left. What the commit refuses goes:
    /// `tree copy` moves only a clean tree, and the ask comes again to a new run.
    async fn settle(&self, start: &str) -> (Value, bool) {
        let (end, committed) = self.probe_end(start, Until::Push).await;
        if !matches!(
            *self.unmade.borrow(),
            Some(Unmade::Refused(_) | Unmade::Oversized)
        ) {
            return (end, committed);
        }
        let (kept, saved) = self.probe_end(start, Until::BeforeRepair).await;
        if !saved || kept.get("refusal").is_some() {
            return (end, committed);
        }
        let dropped = self
            .quiet_git(&["reset", "--quiet", "--hard", "HEAD"])
            .and_then(|()| self.quiet_git(&["clean", "-ffdq"]));
        if let Err(e) = dropped {
            tracing::warn!("the refused files of a test writer stay: {e}");
            return (end, committed);
        }
        tracing::warn!("files of a test writer are dropped: {}", end["refusal"]);
        self.probe_end(start, Until::Push).await
    }
}

impl Checkout {
    /// Leave the probe branch, once the forge has it. The clone that the trees share keeps no
    /// branch for each ask.
    fn leave(&self, branch: &str) {
        let left = self
            .quiet_git(&["switch", "--quiet", "--detach"])
            .and_then(|()| self.quiet_git(&["branch", "--quiet", "-D", branch]));
        if let Err(e) = left {
            tracing::warn!("the probe branch stays in the clone: {e}");
        }
    }
}

/// What a round end leaves in the kept ask.
fn paid(open: &mut Open, end: &Value) {
    if end["pushed"] == true {
        open.head = end["head"].as_str().map(str::to_owned);
        open.owes = None;
    }
}

async fn tree(env: &Env, verb: &str, ask: &Value, control: &mut Control<'_>) -> Result<Value> {
    let stop = control.stop.clone();
    let words = ["tree", verb];
    let asked = launch::request(env, "hgl-ai", &words, ask, &stop);
    control.step(asked).await
}

pub(super) async fn turn(
    env: &Env,
    j: &Job,
    out: &mut dyn Write,
    control: &mut Control<'_>,
) -> Result<Value> {
    let key = j.tree_key();
    let _claim = claim_lock(env, &key)?;
    let runs = RunLock::new(env, &key)?;
    let idle = runs.settle().await?;
    let mut kept = Kept::read(env, &key)?;
    let owes = kept.open.as_ref().is_some_and(|o| o.owes.is_some());
    let mut result = json!({"outcome":"clean","messages":[]});
    if !recover(j, &mut kept, &mut result, control).await? {
        return Ok(result);
    }
    admit(j, &mut kept, owes, control).await?;
    let copy = kept.open()?.copy(j);
    let made = tree(env, "copy", &copy, control).await;
    let held = match made {
        // An ended copy can have taken the tree: free it below.
        _ if control.ended().is_some() => Err(anyhow::anyhow!("ended before the run")),
        Ok(made) => {
            let at = (&mut kept, &made);
            held(env, j, at, (&runs, idle), out, control, result).await
        }
        Err(e) => {
            let way = match e.downcast_ref::<launch::Refusal>().map(|r| r.code.as_str()) {
                Some("removed") => way::removed(j),
                // The operator's commands take the whole place, and no tree of it alone.
                Some("not-clean") => way::renew(&j.key()),
                _ => return Err(e),
            };
            anyhow::bail!(way::with(&e.to_string(), &way));
        }
    };
    let early = control.ended();
    let free = json!({"key":key,"user":copy["user"]});
    let released = tree(env, "free", &free, control).await.and_then(|v| {
        ensure!(
            v["key"] == key.as_str() && v["freed"] == true,
            "tree user was not held"
        );
        Ok(())
    });
    let ended = control.ended();
    if let (Err(why), Some((reason, ending))) = (&held, &ended) {
        tracing::warn!(%why, ?released, "ended before the run");
        let mut result = json!({"messages":[]});
        fail(j, &mut result, reason, Some(ending.clone()));
        return Ok(result);
    }
    let late = ended.filter(|_| early.is_none());
    let failed = match (released, late) {
        (_, Some((why, ending))) => (why, Some(ending)),
        (Err(e), None) => (format!("tree free failed: {e}"), None),
        (Ok(()), None) => return held,
    };
    // The builder could not take the tree, and a report belongs to a turn that ended well. The
    // request of a failed turn comes again, and goes on from the pushed tests.
    let (why, ending) = failed;
    let mut result = held?;
    fail(j, &mut result, &why, ending);
    if let Some(messages) = result["messages"].as_array_mut() {
        messages.retain(|m| m["kind"] == "evt.roles.run");
    }
    if let Some(handoff) = result.get_mut("handoff").and_then(Value::as_object_mut) {
        handoff.remove("model");
        handoff["role"]["asked"] = json!(j.asked());
    }
    result["record"]["phase"] = json!("failed");
    result["record"]["outcome"] = json!("failed");
    result["record"]["error"] = result["failure"]["why"].clone();
    result["record"]["ending"] = result["failure"]["ending"].clone();
    Ok(result)
}

/// Settle which ask the turn is for, and where its tests stand. A worker that was bound anew,
/// perhaps on another host, has the ask in its earlier notes and the head in its handoff.
/// `settled`: this turn took up a round end here, which the handoff in the request is before.
async fn admit(j: &Job, kept: &mut Kept, settled: bool, control: &mut Control<'_>) -> Result<()> {
    let number = j.binding.number;
    let moved = kept.open.as_ref().is_none_or(|o| o.binding != number);
    let before = Ask::earlier(j);
    let ask = match &j.tests {
        Some(ask) => Some(ask),
        None if moved => before.as_ref(),
        None => None,
    };
    let mut again = j.tests.is_none() || (ask.is_some() && ask == before.as_ref());
    if let Some(ask) = ask {
        // The same ask again goes on from the tests that it has.
        if kept.open.as_ref().is_some_and(|o| o.ask == *ask) {
            again = true;
        } else {
            let bridge = control.bridge.clone();
            let bridge = bridge.context("the build under test is read through the bridge")?;
            let name = format!("doc.builder.build.{}", ask.build);
            let record = control.step(document(&bridge, &name)).await?;
            let tested = Tested::read(j, &ask.build, &record)?;
            kept.open = Some(Open::new(ask.clone(), tested));
        }
    }
    let open = kept.open()?;
    if moved && again && !settled {
        let head = j.handoff.as_ref();
        let head = head.and_then(|h| h["record"]["role"]["head"].as_str());
        open.head = head.map(str::to_owned).or(open.head.take());
    }
    open.binding = number;
    Ok(())
}

/// Pay what an earlier turn owes, before `tree copy` would refuse its files. No other user can
/// want the tree then: a build of it is asked for only once its commit is on the forge. Gives
/// whether the turn goes on to its note.
async fn recover(
    j: &Job,
    kept: &mut Kept,
    result: &mut Value,
    control: &mut Control<'_>,
) -> Result<bool> {
    let owing = kept.open.as_ref().and_then(|o| {
        let start = o.owes.clone()?;
        // A place that was removed since had its work saved by tree.
        let dir = o.dir.clone().filter(|dir| dir.is_dir())?;
        Some((start, dir))
    });
    if owing.is_none() && j.owed.is_none() {
        if let Some(open) = &mut kept.open {
            open.owes = None;
        }
        return Ok(true);
    }
    let mut draft = record::Draft::new(j);
    let (start, mut end, committed, handoff) = if let Some((start, dir)) = owing {
        let ck = checkout(j, kept.open()?, dir, &start, control)?;
        let (end, committed) = control.step(ck.settle(&start)).await;
        paid(kept.open()?, &end);
        kept.save()?;
        if end["pushed"] == true {
            ck.leave(&kept.open()?.branch(j.issue()));
        }
        let handoff = ck.handoff(j, &end, json!(j.asked()));
        (start, end, committed, handoff)
    } else {
        // Nothing of it is left here: the forge has all that there is.
        let open = kept.open.as_mut();
        let head = open.map(|o| {
            o.owes = None;
            o.head.clone().unwrap_or_else(|| o.tested.head.clone())
        });
        let before = j.handoff.as_ref();
        let before = before.and_then(|h| h["record"]["role"]["head"].as_str());
        let head = head.or_else(|| before.map(str::to_owned));
        let head = head.context("this host has nothing of the round end that is owed")?;
        let end = json!({"head":head,"commits":[],"branch":"probe","pushed":true});
        let role = json!({"turn":j.turn_id,"head":head,"commits":[],"asked":j.asked()});
        (head, end, false, json!({"role":role}))
    };
    if let Some(owed) = &j.owed {
        end["turn"] = json!(owed.turn);
        if committed {
            end["committed"] = end["head"].clone();
        }
        result["owed_end"] = end.clone();
    }
    let ended = control.ended();
    if end["pushed"] == true && ended.is_none() && j.notes.is_some() {
        return Ok(true);
    }
    if let Some((why, ending)) = ended {
        fail(j, result, &why, Some(ending));
    } else if let Some(why) = end["refusal"].as_str() {
        let why = format!("the tests of an earlier turn are not on the forge: {why}");
        fail(j, result, &way::with(&why, &way::renew(&j.key())), None);
    }
    draft.round_end(&end, committed);
    result["handoff"] = handoff;
    let dir = kept.path.parent().context("no state directory")?;
    result["record"] = draft.finish(j, result, &start, dir, None);
    Ok(false)
}

/// The turn while it has the tree.
async fn held(
    env: &Env,
    j: &Job,
    (kept, made): (&mut Kept, &Value),
    (runs, idle): (&RunLock, Idle),
    out: &mut dyn Write,
    control: &mut Control<'_>,
    mut result: Value,
) -> Result<Value> {
    let file: TaskFile = serde_json::from_value(made["file"].clone())?;
    ensure!(
        made["key"] == j.tree_key() && file.repo == j.repo() && file.issue == j.issue(),
        "wrong tree"
    );
    check_head(&file.start)?;
    let dir = launch::task_dir(made)?;
    let ck = checkout(j, kept.open()?, dir.clone(), &file.start, control)?;
    let start = ck.trees.head()?;
    let open = kept.open()?;
    open.dir = Some(dir);
    // A handoff can be of an earlier ask, whose tests are of another commit.
    let at = &ck.trees.checkout;
    let foreign =
        open.head.is_some() && matches!(ck.trees.holds(at, &start, &open.tested.head), Ok(false));
    if foreign {
        open.head = None;
    }
    kept.save()?;
    ensure!(
        !foreign,
        "the tests so far do not stand on the commit of the build: the next turn begins there"
    );
    let mut draft = record::Draft::new(j);
    let base = base::start(env, j, control).await;
    if control.ended().is_some() {
        return Ok(ck.held_back(j, result, draft, &start, "", control));
    }
    let prepared = prepared::request(
        (&j.turn_id, j.binding.number),
        false,
        Some(&start),
        session(j),
    );
    let refused = control.prepare(&prepared).await.denied();
    if refused.is_some() || control.ended().is_some() {
        let why = refused.unwrap_or_default();
        return Ok(ck.held_back(j, result, draft, &start, &why, control));
    }
    let branch = kept.open()?.branch(j.issue());
    ck.trees.work_begin(&ck.dir, stamp(j))?;
    ck.quiet_git(&["switch", "--quiet", "--no-guess", "-C", &branch])?;
    // From here a crash leaves files, and the next turn commits them.
    kept.open()?.owes = Some(start.clone());
    kept.save()?;
    let journal = work::read_work(&ck.dir)?;
    let open = kept.open()?;
    let handler = TurnHandler {
        env,
        job: j,
        trees: &ck.trees,
        dir: &ck.dir,
        scope: None,
        kept: &journal,
        tests: Some(&*open),
        out: Default::default(),
    };
    let mut run = Run::default();
    record::reset_audit(&ck.dir);
    let task = prompt::tests(j, open, &Limits::read(env), control.bridge.is_some());
    let prompt = prompt::start(&base) + &task;
    if let Err(e) =
        launch::launch(env, &handler, &ck.dir, prompt, idle, out, control, &mut run).await
    {
        run.failed(e);
    }
    let events = handler.out.into_inner();
    // It commits only once every process of the run is gone.
    let (mut end, committed) = match runs.settle().await {
        Ok(_idle) => control.step(ck.probe_end(&start, Until::Push)).await,
        Err(_) => unpaid(&start, "no commit: a process of this turn is still running"),
    };
    end["branch"] = json!("probe");
    draft.round_end(&end, committed);
    base.state(env, j, &mut result, &run);
    let mut messages = events.messages;
    let unmade = ck.unmade.take();
    if let Some((why, ending)) = control.ended() {
        fail(j, &mut result, &why, Some(ending));
    } else if let Some(why) = &run.error {
        fail(j, &mut result, why, run.ending.take());
    } else if run.quota {
        result["outcome"] = "quota".into();
        result["why"] = json!("allowance spent");
    } else if let Some(why) = end["refusal"].as_str() {
        if let Some(Unmade::Refused(hits)) = &unmade {
            result["outcome"] = "blocked".into();
            result["why"] = json!(single_line(why, 512));
            messages.push(hits.event(&j.turn_id));
        } else {
            fail(j, &mut result, why, None);
        }
    } else if let (Some(last), Some(head)) = (&events.tests, end["head"].as_str()) {
        let (sent, build) = last.messages(j, open, &branch, head);
        messages.extend(sent);
        open.run = build;
    } else if messages.is_empty() {
        let why = "the turn has no report, no test run and no blocked note";
        fail(j, &mut result, why, None);
    }
    paid(open, &end);
    kept.save()?;
    if end["pushed"] == true {
        ck.leave(&branch);
    }
    if let Some(proof) = run.proof.take() {
        result["run"] = proof;
    }
    if run.launched {
        messages.push(record::usage(j, &run));
    }
    let mut handoff = ck.handoff(j, &end, json!(j.waits()));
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
    result["messages"] = json!(messages);
    let ran = run.can_write().then_some(&run);
    result["record"] = draft.finish(j, &result, &start, &ck.dir, ran);
    Ok(result)
}
