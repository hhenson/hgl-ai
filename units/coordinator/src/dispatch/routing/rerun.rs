//! A worker's own build or test run that was not run (#3729). No note comes of
//! it, so the worker would wait for good. The coordinator asks the builder or
//! the tester for the same work again, as `unrun` sets the waits and the
//! tries, and then tells the controller once, as `report` does.
//!
//! A Ready that the builder refuses for the change itself goes back to its
//! implementor (#4507), kept and sent as a repeated request is (quota.rs). The
//! builder gives the same cause where its own check of a change is broken, so
//! after `BACK` in a row the controller is told.
//!
//! What to do is saved in the task's row with the event. The request's ID
//! comes from the build or the run that it repeats, so that a stop between
//! two steps, or the same event again, starts nothing twice.
use super::report::{self, Decides, Halted};
use super::sendback::{Item, fit};
use super::*;
use crate::{
    again::{self, Later, RUN},
    events::{NotRun, Resent},
    redact::quoted,
};
use hgl_ai_kit::Time;

/// How many refused Readies in a row go back to the implementor.
const BACK: usize = 2;

/// The implementor's refused Readies since the last one that passed.
#[derive(Default, Serialize, Deserialize)]
pub(in crate::dispatch) struct RefusedBuilds {
    /// The EVT place of the last refusal.
    at: u64,
    times: usize,
}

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
    fn what(&self) -> &'static str {
        if self.test { "test run" } else { "build" }
    }

    fn unit(&self) -> &'static str {
        if self.test { "tester" } else { "builder" }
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
            .id(format!("again-{}", self.id))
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
            trigger: self.trigger,
            rule: "not-run",
            worker: self.worker.clone(),
            head: self.head.clone(),
            what: format!(
                "{what} {id} of {name} was not run, {why}, and nothing runs for it now. \
                 Once the cause is gone: hgl-ai {command} again {id}"
            ),
            said: vec![("reason".to_owned(), self.reason.clone())],
        };
        Report::new(halted, Decides::Control(to), tuning)
    }
}

/// What becomes of a Ready that the builder refused for its change.
enum Back {
    /// Its implementor is told.
    Kept,
    /// No implementor is bound.
    Unbound,
    /// So many in a row: the worker does not mend it.
    Again(usize),
}

/// What the records say of a wait that is due.
enum Wait {
    Stands,
    /// The worker no longer waits for it, or somebody asked for it again.
    Over,
    /// State has yet to fold the event.
    Hidden,
}

impl Dispatch {
    /// Keep a worker's work that was not run. The caller saves the row.
    pub(in crate::dispatch) async fn not_run(
        &self,
        hub: &dyn Hub,
        row: &mut Row,
        trigger: u64,
        work: NotRun,
    ) -> Result<()> {
        let old = row
            .reruns
            .iter()
            .position(|r| r.test == work.test && r.ask == work.ask && r.worker == work.worker);
        let mut done = 0;
        if let Some(old) = old {
            let r = &row.reruns[old];
            if r.id == work.id || r.trigger >= trigger {
                return Ok(());
            }
            // After the last word on it, only a hand began it.
            if !matches!(r.next, Next::Told) {
                // It can end again before its late start was seen.
                done = r.tries();
            }
            row.reruns.remove(old);
        }
        let rules = rules(hub).await?;
        let tuning = self.tuning.get();
        let limits = Limits::new(&rules, &tuning);
        let due = limits.due(hub.clock().now(), done);
        let mut rerun = Rerun {
            worker: work.worker,
            test: work.test,
            id: work.id,
            trigger,
            head: work.head,
            reason: single_line(&work.reason, tuning.lander_text_bytes),
            done,
            sent: false,
            next: Next::Told,
            ask: work.ask,
        };
        let invalid = work.cause.as_deref() == Some("invalid-request");
        let mut in_a_row = None;
        if invalid && work.ready {
            match self.ready_back(hub, row, &rerun).await? {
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
                let report = rerun.give_up(&why, control(&rules, "controller"), &tuning);
                if hub.fetch(&report.id()).await?.is_none() {
                    row.reports.push(report);
                }
            }
        }
        row.reruns.push(rerun);
        Ok(())
    }

    /// Keep the builder's refusal of this Ready for its implementor, if one is
    /// bound that can still put it right. The caller saves the row.
    async fn ready_back(&self, hub: &dyn Hub, row: &mut Row, r: &Rerun) -> Result<Back> {
        if r.worker != row.task.worker("impl") {
            return Ok(Back::Unbound);
        }
        let Some(doc) = closing::worker_doc(hub, &r.worker).await? else {
            return Ok(Back::Unbound);
        };
        if doc.get("ended").is_some() {
            return Ok(Back::Unbound);
        }
        let mut seats = Snapshot::default();
        seats.seat(doc)?;
        seats.set_aside(&row.task, &row.work.prior, row.reopened());
        let history = seats.workers.get(&r.worker);
        if history.is_none_or(|h| h.cleared || h.current.is_none()) {
            return Ok(Back::Unbound);
        }
        let passed = row.review.newest_ready().map(|(at, _)| at);
        let last = row.refused_builds.get_or_insert_default();
        if passed.is_some_and(|at| at > last.at) {
            last.times = 0;
        }
        last.at = r.trigger;
        last.times += 1;
        let times = last.times;
        if times > BACK {
            return Ok(Back::Again(times));
        }
        // A cut repeat before it still owes its decision.
        self.finish_repeat(hub, row).await?;
        let Task { repo, issue } = &row.task;
        let at = r.head.as_ref().map(|h| format!(" at {h}"));
        let title = format!(
            "[coord] Assign {repo}#{issue}: the builder refused your Ready{}, so its build {} \
             did not run. It stays refused: put the change right and send a new Ready.\n",
            at.unwrap_or_default(),
            r.id
        );
        let item = Item {
            seq: r.trigger,
            head: format!("\nThe builder's words at EVT {}:\n", r.trigger),
            parts: vec![format!("\n{}", quoted(&r.reason, usize::MAX))],
        };
        let text = fit(title, &[item], self.tuning.get().sendback_note_bytes);
        let request = Resent {
            at: r.trigger,
            // The bridge holds every other note behind the wait for the build.
            kind: "note.assign".into(),
            body: json!({"text":text}),
            pr: None,
            head: None,
            supersedes: None,
            again: None,
            refused: false,
            build: Some(r.id.clone()),
        };
        // A row that was made anew does not know that it is out.
        if hub.fetch(&request.id(&row.task)).await?.is_none()
            && hub
                .fetch(&report::id(&row.task, r.trigger))
                .await?
                .is_none()
        {
            row.spent = Some(Box::new(Spent {
                request,
                notes: Vec::new(),
                tried: 0,
                short: None,
            }));
        }
        Ok(Back::Kept)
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
        let mut next: Option<Later> = None;
        if j.row.work.ended {
            again::set(&RUN, hub, &task, trigger, None).await?;
            if !j.row.reruns.is_empty() {
                j.row.reruns.clear();
                *rev = j.save(hub, Some(*rev)).await?;
            }
            return Ok(());
        }
        if self.landing.followed(&task.repo) {
            // Kept in the row until the repository is served.
            return again::set(&RUN, hub, &task, trigger, None).await;
        }
        for i in 0..j.row.reruns.len() {
            if let Some(later) = Box::pin(self.rerun(hub, j, rev, i)).await?
                && next.is_none_or(|n| later.at() < n.at())
            {
                next = Some(later);
            }
        }
        again::set(&RUN, hub, &task, trigger, next).await
    }

    /// Gives when this work is looked at again, if it is.
    async fn rerun(
        &self,
        hub: &dyn Hub,
        j: &mut Journal,
        rev: &mut Revision,
        i: usize,
    ) -> Result<Option<Later>> {
        let r = &j.row.reruns[i];
        let Next::Due(at) = r.next else {
            return Ok(None);
        };
        let tuning = self.tuning.get();
        let clock = hub.clock();
        if at > clock.now() {
            let limits = Limits::new(&rules(hub).await?, &tuning);
            let what = format!("{} {} was not run ({})", r.what(), r.id, r.reason);
            let why = limits.waits(&what, at, r.done);
            crate::wake::not_run(hub, &j.row.task, r.trigger, why).await?;
            return Ok(Some(Later::NotRun(at)));
        }
        let due = || clock.now() + chrono::Duration::seconds(tuning.land_retry_seconds as i64);
        match r.wait(hub).await? {
            Wait::Stands => (),
            Wait::Hidden => return Ok(Some(Later::Record(due()))),
            Wait::Over => {
                j.row.reruns[i].runs();
                *rev = j.save(hub, Some(*rev)).await?;
                return Ok(None);
            }
        }
        if let Some(at) = again::quiet(&RUN, hub).await? {
            return Ok(Some(Later::Held(at)));
        }
        // Saved first: the builder or the tester can take it after our wait.
        if !j.row.reruns[i].sent {
            j.row.reruns[i].sent = true;
            *rev = j.save(hub, Some(*rev)).await?;
        }
        let sent = clock.now();
        let valid = chrono::Duration::seconds(tuning.land_valid_seconds as i64);
        let wait = std::time::Duration::from_secs(tuning.land_ask_seconds as u64);
        let request = j.row.reruns[i].request();
        let id = request.id.clone();
        let answer = tokio::select! {
            biased;
            answer = hub.request(request, sent + valid) => Some(answer?),
            () = clock.until(sent + wait) => None,
        };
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
                return Ok(Some(Later::Record(due())));
            }
            State::Refused => {
                let to = control(&rules(hub).await?, "controller");
                let r = &mut j.row.reruns[i];
                let reason = reply.reason.unwrap_or_default();
                let reason = single_line(&reason, tuning.lander_text_bytes);
                let why = format!("the {} refused to run it again ({reason})", r.unit());
                let report = r.give_up(&why, to, &tuning);
                if hub.fetch(&report.id()).await?.is_none() {
                    j.row.reports.push(report);
                }
            }
        }
        *rev = j.save(hub, Some(*rev)).await?;
        Ok(None)
    }
}

impl Rerun {
    /// Whether the worker still waits for this very work. State shows one wait
    /// of a seat, the newest that was not run, and shows it until a result
    /// comes. So another wait there says nothing of this one, and a new try
    /// that runs is in its record alone.
    async fn wait(&self, hub: &dyn Hub) -> Result<Wait> {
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
        if self.replaced(hub).await? {
            return Ok(Wait::Over);
        }
        Ok(folded.map_or(Wait::Hidden, |_| Wait::Stands))
    }

    /// Whether the same ask has newer work on record: the same again, or for a
    /// test run a newer build, whose own tests follow it.
    async fn replaced(&self, hub: &dyn Hub) -> Result<bool> {
        const BUILDS: &str = "doc.builder.build.";
        const RUNS: &str = "doc.tester.run.";
        let prefixes: &[&str] = if self.test {
            &[RUNS, BUILDS]
        } else {
            &[BUILDS]
        };
        for &prefix in prefixes {
            let same_kind = self.test == (prefix == RUNS);
            for key in hub.doc_keys(prefix).await? {
                // An ID starts with the second in which it was made. A build of
                // the run's own second can be the one that it tests.
                let id = key.strip_prefix(prefix).unwrap_or_default();
                let (made, ours) = (id.get(..15), self.id.get(..15));
                let newer = made > ours || (same_kind && made == ours && id != self.id);
                if !newer {
                    continue;
                }
                let Some(doc) = hub.doc_get(&key).await? else {
                    continue;
                };
                let asked = &doc.value["asked"];
                let ask = [&asked["request"]["env"]["id"], &asked["event"]["ask"]];
                if ask
                    .iter()
                    .any(|id| id.is_string() && id.as_str() == self.ask.as_deref())
                {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }
}
