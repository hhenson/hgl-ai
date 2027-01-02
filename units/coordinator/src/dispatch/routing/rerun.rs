//! A worker's own build or test run that was not run (#3729). No note comes of
//! it, so the worker would wait for good. The coordinator asks the builder or
//! the tester for the same work again, as `unrun` sets the waits and the
//! tries, and then tells the controller once, as `report` does.
//!
//! A Ready that the builder refuses for the change itself goes back to its
//! implementor (#4507, unbuilt.rs).
//!
//! What to do is saved in the task's row with the event. The request's ID
//! comes from the build or the run that it repeats, so that a stop between
//! two steps, or the same event again, starts nothing twice.
use super::report::{Decides, Halted};
use super::unbuilt::{Back, Refused};
use super::*;
use crate::dispatch::held::Sets;
use crate::{
    again::{self, Later, RUN},
    events::NotRun,
};
use hgl_ai_kit::Time;

/// The work of one ask of a worker, for as long as the task lasts.
#[derive(Serialize, Deserialize)]
pub(in crate::dispatch) struct Rerun {
    worker: Worker,
    test: bool,
    /// The worker's first ask, by which the tries are counted.
    ask: Option<String>,
    /// The newest build or run that was not run, and its event's EVT place.
    id: String,
    trigger: u64,
    /// The EVT that this place is of.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    trigger_in: Option<Origin>,
    /// Explicit predecessor for a test retry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    retry_of: Option<String>,
    head: Option<String>,
    /// Masked and cut.
    reason: String,
    /// How often it was asked for again.
    done: usize,
    /// A request for the next try went out, and no reply has counted it yet.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    sent: bool,
    next: Next,
}

#[derive(Serialize, Deserialize)]
enum Next {
    /// It is asked for again at this time.
    Due(Time),
    /// It runs again, by our request or by another's.
    Runs,
    /// The controller has it, or the implementor its refusal.
    Told,
}

impl Rerun {
    pub(super) fn at(&self) -> At {
        At::of(self.trigger, self.trigger_in)
    }

    /// Whether it is the implementor's build that was not run by the event at
    /// this place.
    pub(super) fn built_at(&self, seq: u64) -> bool {
        !self.test && self.trigger == seq && self.worker.role == "impl"
    }

    /// Find the EVT of its event if an earlier version saved it without.
    pub(in crate::dispatch) async fn date(&mut self, hub: &dyn Hub) -> Result<()> {
        if self.trigger_in.is_none() {
            let found = not_run_in(hub, self.test, &self.id, self.trigger).await?;
            self.trigger_in = Some(found);
        }
        Ok(())
    }

    /// It as a Ready build that the builder refused.
    fn refused(&self) -> Refused<'_> {
        Refused {
            worker: &self.worker,
            build: &self.id,
            at: self.at(),
            head: self.head.as_deref(),
            reason: &self.reason,
        }
    }

    fn what(&self) -> &'static str {
        if self.test { "test run" } else { "build" }
    }

    fn unit(&self) -> &'static str {
        if self.test { "tester" } else { "builder" }
    }

    fn request_id(&self) -> String {
        format!("again-{}", self.id)
    }

    /// The same work again, for the same asker.
    fn request(&self) -> Draft {
        let (kind, v) = if self.test {
            ("req.tester.again", 1)
        } else {
            ("req.builder.again", 2)
        };
        Draft::new(kind, json!({"id":self.id}))
            .v(v)
            .id(self.request_id())
            .about(About {
                repo: Some(self.worker.task.repo.clone()),
                issue: Some(self.worker.task.issue),
                head: self.head.clone(),
                ask: self.ask.clone(),
                ..About::default()
            })
    }

    /// The tries so far, with one whose reply did not come in time.
    fn tries(&self) -> usize {
        self.done + usize::from(self.sent)
    }

    /// It runs again. A request of ours counts as a try, answered or not.
    fn runs(&mut self) {
        self.done = self.tries();
        self.sent = false;
        self.next = Next::Runs;
    }

    /// Tell the controller, and ask no more.
    fn give_up(&mut self, why: &str, to: Option<Seat>, tuning: &Tuning) -> Report {
        self.next = Next::Told;
        let (what, id) = (self.what(), &self.id);
        let name = self.worker.seat().written();
        let command = if self.test { "test" } else { "build" };
        let halted = Halted {
            at: self.at(),
            rule: "not-run",
            worker: self.worker.clone(),
            head: self.head.clone(),
            what: format!(
                "{what} {id} of {name} was not run, {why}, and nothing runs for it now. \
                 Once the cause is gone: hgl-ai {command} again {id}"
            ),
            said: vec![("reason".to_owned(), self.reason.clone())],
            message: None,
        };
        Report::new(halted, Decides::Control(to), tuning)
    }
}

/// What the records say of a wait that is due.
enum Wait {
    Stands,
    /// The worker no longer waits for it, or somebody asked for it again.
    Over,
    /// State has yet to fold the event.
    Hidden,
}

impl Handling<'_> {
    /// Keep a worker's work that was not run. The caller saves the row.
    pub(in crate::dispatch) async fn not_run(
        &self,
        hub: &dyn Hub,
        row: &mut Row,
        at: At,
        work: NotRun,
    ) -> Result<()> {
        // Check before touching a newer run's retry on a delayed event.
        // A fenced release run has no usable local pack on another host.
        // Its builder owns the linked rebuild, including recovery on restart.
        if work.test
            && let Some(run) = hub.doc_get(&format!("{RUNS}{}", work.id)).await?
            && run.value["ready_rebuild"] == true
            && run.value["id"] == work.id
            && run.value["status"] == "not-run"
            && run.value["purpose"] == "ready"
            && run.value["kind"] == "release"
            && run.value["asked"]["event"]["ask"].as_str() == work.ask.as_deref()
        {
            return Ok(());
        }
        // A later one of any ask stands for it: the row keeps both as they are.
        let last = row.refused_builds.as_ref();
        if work.refused_change()
            && work.worker == row.task.worker("impl")
            && last.is_some_and(|last| !at.newer(&last.at()))
        {
            return Ok(());
        }
        let old = row
            .reruns
            .iter()
            .position(|r| r.test == work.test && r.ask == work.ask && r.worker == work.worker);
        let mut done = 0;
        if let Some(old) = old {
            let r = &row.reruns[old];
            if r.id == work.id || !at.newer(&r.at()) {
                return Ok(());
            }
            if r.test && r.predecessors(hub).await?.contains(&work.id) {
                return Ok(());
            }
            // After the last word on it, only a hand began it.
            if !matches!(r.next, Next::Told) {
                // It can end again before its late start was seen.
                done = r.tries();
            }
            row.reruns.remove(old);
        }
        let rules = self.reading.rules(hub).await?;
        let rules = &rules.rules;
        let tuning = self.tuning.get();
        let limits = Limits::new(rules, &tuning);
        let due = limits.due(hub.clock().now(), done);
        let refused_change = work.refused_change();
        let mut rerun = Rerun {
            worker: work.worker,
            test: work.test,
            id: work.id,
            trigger: at.seq,
            trigger_in: at.origin,
            retry_of: work.retry_of,
            head: work.head,
            reason: single_line(&work.reason, tuning.lander_text_bytes),
            done,
            sent: false,
            next: Next::Told,
            ask: work.ask,
        };
        let invalid = work.cause.as_deref() == Some("invalid-request");
        let mut in_a_row = None;
        if refused_change {
            let back = self.ready_back(hub, row, &rerun.refused()).await?;
            match back {
                Back::Kept => {
                    row.reruns.push(rerun);
                    return Ok(());
                }
                Back::Unbound => (),
                Back::Again(times) => in_a_row = Some(times),
            }
        }
        let why = if let Some(times) = in_a_row {
            Err(format!(
                "since the builder refused the change of its Ready, {times} times in a row"
            ))
        } else if invalid {
            // The same request would be refused again.
            Err("since its request is invalid".to_owned())
        } else if rerun.ask.is_none() {
            // Without the ask no try can be counted.
            Err("and its report names no ask".to_owned())
        } else {
            due.ok_or_else(|| format!("also after it was asked for again {done} times"))
        };
        match why {
            Ok(due) => rerun.next = Next::Due(due),
            Err(why) => {
                let wait = if !invalid && in_a_row.is_none() && rerun.ask.is_some() {
                    rerun.wait(hub, &self.kept.sets).await?
                } else {
                    Wait::Stands
                };
                match wait {
                    Wait::Over => rerun.runs(),
                    Wait::Hidden => rerun.next = Next::Due(hub.clock().now()),
                    Wait::Stands => {
                        let report = rerun.give_up(&why, control(rules, "controller"), &tuning);
                        if !report.told(hub).await? {
                            row.reports.push(report);
                        }
                    }
                }
            }
        }
        row.reruns.push(rerun);
        Ok(())
    }

    /// Ask again for each work whose time has come, and list the next time.
    /// The task's end takes back what is still to come.
    pub(super) async fn run_again(
        &self,
        hub: &dyn Hub,
        j: &mut Journal,
        rev: &mut Revision,
        trigger: u64,
    ) -> Result<()> {
        let task = j.row.task.clone();
        let mut pending = Vec::new();
        if j.row.work.ended {
            again::set(&RUN, hub, &task, trigger, None).await?;
            if !j.row.reruns.is_empty() {
                j.row.reruns.clear();
                *rev = j.save(hub, Some(*rev)).await?;
            }
            return Ok(());
        }
        if self.landing.followed(&task.repo) || j.row.held {
            // Kept in the row until the repository is served, or the owner has
            // answered.
            if again::set(&RUN, hub, &task, trigger, None).await? {
                self.sync_wait(hub, &task).await?;
            }
            return Ok(());
        }
        for i in 0..j.row.reruns.len() {
            if let Some(later) = Box::pin(self.rerun(hub, j, rev, i, trigger)).await? {
                pending.push(later);
            }
            if j.row.held {
                if again::set(&RUN, hub, &task, trigger, None).await? {
                    self.sync_wait(hub, &task).await?;
                }
                return Ok(());
            }
        }
        // The request of a turn that ended busy waits here too (failed.rs).
        // One time for both: a pause that is not over by it has to be listed.
        let now = hub.clock().now();
        self.end_review_pause(hub, j, rev, now).await?;
        for pause in j.row.pauses(now) {
            crate::wake::not_run(hub, &task, pause.at, pause.why).await?;
            pending.push(Later::NotRun(pause.due));
        }
        if again::set_all(&RUN, hub, &task, trigger, &pending).await? {
            self.sync_wait(hub, &task).await?;
        }
        Ok(())
    }

    /// Stop a superseded retry, or leave it pending until the seat catches up.
    async fn retry_stands(
        &self,
        hub: &dyn Hub,
        j: &mut Journal,
        rev: &mut Revision,
        i: usize,
        due: impl FnOnce() -> Time,
        new_intent: bool,
    ) -> Result<ControlFlow<Option<Later>>> {
        let wait = j.row.reruns[i].wait(hub, &self.kept.sets).await;
        // An earlier send may still be taken. Only withdraw an intent
        // created by this invocation, before it reached the producer.
        if new_intent && !matches!(wait, Ok(Wait::Stands)) {
            j.row.reruns[i].sent = false;
            if !matches!(wait, Ok(Wait::Over)) {
                *rev = j.save(hub, Some(*rev)).await?;
            }
        }
        match wait? {
            Wait::Stands => Ok(ControlFlow::Continue(())),
            Wait::Hidden => Ok(ControlFlow::Break(Some(Later::Waiting(
                due(),
                j.row.reruns[i].request_id(),
                "waiting for seat fold",
            )))),
            Wait::Over => {
                j.row.reruns[i].runs();
                *rev = j.save(hub, Some(*rev)).await?;
                Ok(ControlFlow::Break(None))
            }
        }
    }

    /// Gives when this work is looked at again, if it is.
    async fn rerun(
        &self,
        hub: &dyn Hub,
        j: &mut Journal,
        rev: &mut Revision,
        i: usize,
        trigger: u64,
    ) -> Result<Option<Later>> {
        let r = &j.row.reruns[i];
        let Next::Due(at) = r.next else {
            return Ok(None);
        };
        let tuning = self.tuning.get();
        let clock = hub.clock();
        if at > clock.now() {
            let limits = Limits::new(&self.reading.rules(hub).await?.rules, &tuning);
            let what = format!("{} {} was not run ({})", r.what(), r.id, r.reason);
            let why = limits.waits(&what, at, r.done);
            crate::wake::not_run(hub, &j.row.task, r.trigger, why).await?;
            return Ok(Some(Later::NotRun(at)));
        }
        let due = || clock.now() + chrono::Duration::seconds(tuning.land_retry_seconds as i64);
        if let ControlFlow::Break(later) = self.retry_stands(hub, j, rev, i, due, false).await? {
            return Ok(later);
        }
        // The figure can have dropped since the wait began. A request that went
        // out is still settled under its own ID.
        let r = &j.row.reruns[i];
        if !r.sent && r.done >= Limits::new(&self.reading.rules(hub).await?.rules, &tuning).tries {
            let why = format!(
                "no try is left after it was asked for again {} times",
                r.done
            );
            tell(hub, &self.reading, j, rev, i, &why, &tuning).await?;
            return Ok(None);
        }
        if let Some(at) = again::quiet(&RUN, hub, None).await? {
            return Ok(Some(Later::Held(at)));
        }
        if self.held_now(hub, j, rev, trigger).await? {
            return Ok(None);
        }
        // Saved first: the builder or the tester can take it after our wait.
        let new_intent = !j.row.reruns[i].sent;
        if new_intent {
            j.row.reruns[i].sent = true;
            *rev = j.save(hub, Some(*rev)).await?;
        }
        // Saving the intent can race a replacement or the end of a wait.
        if let ControlFlow::Break(later) =
            self.retry_stands(hub, j, rev, i, due, new_intent).await?
        {
            return Ok(later);
        }
        let sent = clock.now();
        let valid = chrono::Duration::seconds(tuning.land_valid_seconds as i64);
        let wait = std::time::Duration::from_secs(tuning.land_ask_seconds as u64);
        let request = j.row.reruns[i].request();
        let id = request.id.clone();
        let answer = tokio::select! {
            biased;
            answer = hub.request(request, sent + valid) => Some(answer),
            () = clock.until(sent + wait) => None,
        };
        // As after `Reading::ask`: anything can have changed during the wait.
        self.reading.end();
        let answer = answer.transpose()?;
        let Some(Answer::Reply(answer)) = answer else {
            return Ok(Some(Later::Unanswered(due())));
        };
        let (reply_id, reply) = Reply::of(&answer.body).context("invalid reply to a new try")?;
        ensure!(Some(reply_id) == id, "reply to another request");
        match reply.state {
            State::Done | State::Accepted => {
                j.row.reruns[i].runs();
            }
            // It answers an earlier try. The one just sent can still be taken.
            State::Refused if reply.reason.as_deref() == Some(LATE) => {
                return Ok(Some(Later::Waiting(
                    due(),
                    j.row.reruns[i].request_id(),
                    "late producer reply",
                )));
            }
            State::Refused => {
                let reason = reply.reason.unwrap_or_default();
                let reason = single_line(&reason, tuning.lander_text_bytes);
                let why = format!(
                    "the {} refused to run it again ({reason})",
                    j.row.reruns[i].unit()
                );
                tell(hub, &self.reading, j, rev, i, &why, &tuning).await?;
                return Ok(None);
            }
        }
        *rev = j.save(hub, Some(*rev)).await?;
        Ok(None)
    }
}

/// Give this work up, and keep the controller's report of it in the row.
async fn tell(
    hub: &dyn Hub,
    reading: &Reading,
    j: &mut Journal,
    rev: &mut Revision,
    i: usize,
    why: &str,
    tuning: &Tuning,
) -> Result<()> {
    let to = control(&reading.rules(hub).await?.rules, "controller");
    let report = j.row.reruns[i].give_up(why, to, tuning);
    if !report.told(hub).await? {
        j.row.reports.push(report);
    }
    *rev = j.save(hub, Some(*rev)).await?;
    Ok(())
}

pub(super) const RUNS: &str = "doc.tester.run.";

const BUILDS: &str = "doc.builder.build.";

/// Keep the producer's identity and timestamp checks within the ask.
fn made_since<'a>(
    docs: &'a [std::sync::Arc<Doc>],
    prefix: &str,
    since: &str,
    ours: impl Fn(&Value) -> bool,
) -> Vec<&'a Value> {
    docs.iter()
        .filter_map(|doc| {
            let id = doc.name.strip_prefix(prefix)?;
            (id.get(..15) >= since.get(..15) && doc.value["id"] == id && ours(&doc.value))
                .then_some(&doc.value)
        })
        .collect()
}

/// The attempt that no other one follows. The links order those made in the same
/// second: `again_of` of a Ready build, `retry_of` of a test run.
fn newest_try<'a>(tries: &[&'a Value]) -> Option<&'a Value> {
    let over = |old: &Value| {
        tries.iter().any(|r| {
            let links = [&r["again_of"], &r["retry_of"], &r["replaces"]];
            r["id"] != old["id"]
                && (links.contains(&&old["id"]) || r["id"] == old["replaced"]["by"])
        })
    };
    let last = tries.iter().copied().filter(|r| !over(r));
    last.max_by_key(|r| r["id"].as_str())
}

/// The head of a Ready build that this open ask still waits for, by its active
/// attempt: the bridge keeps the first reference while others take over. None if
/// that attempt or its release run was stopped or given up. One that failed
/// counts: its own note is on the way to the worker.
pub(super) async fn builds_at(
    hub: &dyn Hub,
    ask: &Value,
    reruns: &[Rerun],
    sets: &Sets,
) -> Result<Option<String>> {
    let (Some(id), Some(first)) = (ask["id"].as_str(), ask["ref"].as_str()) else {
        return Ok(None);
    };
    let ours = |b: &Value| b["asked"]["request"]["env"]["id"] == id;
    let docs = sets.builds.attempts(hub, id).await?;
    let builds = made_since(&docs, BUILDS, first, ours);
    let build = newest_try(&builds);
    let mut over = build.is_some_and(|b| b["status"] == "stopped")
        || reruns.iter().any(|r| r.given_up(false, id, build));
    if let Some(made) = build.filter(|b| b["status"] == "pass")
        && let Some(made) = made["id"].as_str()
    {
        let ours = |r: &Value| {
            let event = &r["asked"]["event"];
            event["ask"] == id && event["build"] == made
        };
        let docs = sets.runs.attempts(hub, id).await?;
        let runs = made_since(&docs, RUNS, made, ours);
        if let Some(run) = newest_try(&runs) {
            over |= run["status"] == "stopped"
                || reruns.iter().any(|r| r.given_up(true, id, Some(run)));
        }
    }
    let head = ask["head"].as_str();
    let head = head.or_else(|| build?["head"].as_str());
    Ok(head.filter(|_| !over).map(str::to_owned))
}

/// The EVT of the event that says of this build or test run that it was not run,
/// where an earlier version saved its place alone.
pub(super) async fn not_run_in(hub: &dyn Hub, test: bool, id: &str, seq: u64) -> Result<Origin> {
    let kind = if test {
        "evt.tester.not_run"
    } else {
        "evt.builder.not_run"
    };
    let same = |m: &Message| m.body["id"] == id;
    Origin::of_place(hub, &[kind], seq, same).await
}

impl Rerun {
    /// Follow the test retry chain. Saved rows can predate the retry link
    /// field, so recover the first link from the producer too.
    async fn predecessors(&self, hub: &dyn Hub) -> Result<BTreeSet<String>> {
        let mut seen = BTreeSet::from([self.id.clone()]);
        let mut previous = self.retry_of.clone();
        let mut id = self.id.clone();
        loop {
            if previous.is_none() {
                previous = hub.doc_get(&format!("{RUNS}{id}")).await?.and_then(|doc| {
                    doc.value["retry_of"]
                        .as_str()
                        .filter(|id| hgl_ai_kit::hub::is_id(id))
                        .map(str::to_owned)
                });
            }
            let Some(old) = previous.take() else {
                break;
            };
            if !seen.insert(old.clone()) {
                break;
            }
            id = old;
        }
        seen.remove(&self.id);
        Ok(seen)
    }

    /// Whether the worker still waits for this very work. State shows one wait
    /// of a seat, the newest that was not run, and shows it until a result
    /// comes. The bridge records which asks are still open, and the
    /// producer records which work has taken over.
    async fn wait(&self, hub: &dyn Hub, sets: &Sets) -> Result<Wait> {
        // The bridge can settle the ask before state folds the turn start.
        if let Some(ask) = self.ask.as_deref()
            && let Some(bridge) = closing::worker_doc(hub, &self.worker).await?
            && let Some(asks) = bridge["asks"].as_array()
            && !asks.iter().any(|a| a["id"] == ask)
        {
            return Ok(Wait::Over);
        }
        let seat = self.worker.seat().key().map_err(anyhow::Error::msg)?;
        let doc = hub.doc_get(&format!("doc.state.seat.{seat}")).await?;
        let folded = doc.filter(|doc| {
            let place = doc.value["folded"]["place"].as_u64();
            place.is_some_and(|place| place >= self.trigger)
        });
        if let Some(doc) = &folded
            && doc.value["waits"]["result"] != "not-run"
        {
            return Ok(Wait::Over);
        }
        if self.replaced(hub, sets).await? {
            return Ok(Wait::Over);
        }
        Ok(folded.map_or(Wait::Hidden, |_| Wait::Stands))
    }

    /// Whether this was the last word on the active attempt at this ask. Without
    /// a record of any attempt it is of the ask.
    fn given_up(&self, test: bool, ask: &str, active: Option<&Value>) -> bool {
        self.test == test
            && self.ask.as_deref() == Some(ask)
            && matches!(self.next, Next::Told)
            && active.is_none_or(|active| active["id"] == self.id.as_str())
    }

    /// Whether the same ask has newer work on record: the same again, or for a
    /// test run a newer build, whose own tests follow it.
    async fn replaced(&self, hub: &dyn Hub, sets: &Sets) -> Result<bool> {
        let Some(ask) = self.ask.as_deref() else {
            return Ok(false);
        };
        let predecessors = if self.test {
            self.predecessors(hub).await?
        } else {
            BTreeSet::new()
        };
        for test in [true, false] {
            if test && !self.test {
                continue;
            }
            let same_kind = self.test == test;
            let (prefix, docs) = if test {
                (RUNS, sets.runs.attempts(hub, ask).await?)
            } else {
                (BUILDS, sets.builds.attempts(hub, ask).await?)
            };
            for doc in docs {
                // An ID starts with the second in which it was made. A build of
                // the run's own second can be the one that it tests.
                let id = doc.name.strip_prefix(prefix).unwrap_or_default();
                let (made, ours) = (id.get(..15), self.id.get(..15));
                // The retry link orders attempts made in the same second.
                if same_kind && predecessors.contains(id) {
                    continue;
                }
                let newer = made > ours || (same_kind && made == ours && id != self.id);
                if newer {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }
}
