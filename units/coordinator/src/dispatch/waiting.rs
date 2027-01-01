//! A task that waits sleeps (#7240). Its implementor or a reviewer named what it
//! waits for, so nobody is told and no turn starts until every entry is over. Then
//! that worker gets one more turn, by the same step as an operator's (step.rs), under
//! IDs made from the blocked event. So a cut start is finished and never made twice.
//!
//! The rows of the tasks say what has landed. The coordinator folds a landing before
//! it looks here, and a wait that is written later finds the row.
use super::step::{Stepped, at_rest, held};
use super::*;
use crate::{
    events::AskedBy,
    pull::{Observation, Owner},
    redact::single_line,
    waits_for::{self, Entry, Thread, Wait},
};

/// Where one entry of a wait stands.
enum Stands {
    Open,
    /// Over, with the words for the worker.
    Over(String),
    /// Closed with no landing, so it can stay so for ever.
    Closed,
}

/// The task's saved row, if it has one. This only reads.
async fn saved(hub: &dyn Hub, task: &Task) -> Result<Option<Box<Row>>> {
    Ok(match beside::<Journal>(hub, KEY).await? {
        Some(journal) if journal.row.task == *task => Some(journal.row),
        _ => beside::<Archive>(hub, &Row::key(task))
            .await?
            .map(|archive| archive.row),
    })
}

async fn issue_stands(hub: &dyn Hub, task: &Task) -> Result<Stands> {
    let Task { repo, issue } = task;
    let landed = |commit: &str| Stands::Over(format!("{repo}#{issue} has landed as {commit}"));
    if let Some(pull) = Observation::seen(hub, (repo, *issue)).await? {
        if let Some(commit) = &pull.landed {
            return Ok(landed(commit));
        }
        let (mut merged, mut gone) = (pull.merged, pull.gone);
        if let Some(owner) = &pull.task
            && let Some(row) = saved(hub, owner).await?
        {
            if let Some(commit) = row.closing.landed_pull(*issue) {
                return Ok(landed(commit));
            }
            merged |= row.closing.merged_pull(*issue);
            if let Some(now) = row.review.pull_now(*issue) {
                (merged, gone) = (merged || now.0, now.1);
            }
        }
        match (merged, gone) {
            (true, _) => return Ok(Stands::Over(format!("{repo}#{issue} has merged"))),
            (_, true) => return Ok(Stands::Closed),
            _ => (),
        }
    }
    // A landing that names the task too ends that, and says nothing here of a pull
    // request that the forge has not proved to be its.
    let pull = hub.doc_get(&format!("doc.state.pr.{}", task.key())).await?;
    if let Some(pull) = pull {
        return Ok(match pull.value["landed"]["merge"].as_str() {
            Some(commit) => landed(commit),
            None => Stands::Open,
        });
    }
    if let Some(row) = saved(hub, task).await? {
        return Ok(match row.ending() {
            None => Stands::Open,
            Some(closing::Ending::Landed(commit)) => landed(commit),
            Some(closing::Ending::Merged(pulls)) => Stands::Over(format!(
                "{repo}#{issue} is closed, and its change {pulls} has merged"
            )),
            Some(closing::Ending::Closed) => Stands::Closed,
        });
    }
    // One that ended before this unit had a row of it.
    let doc = hub
        .doc_get(&format!("doc.state.task.{}", task.key()))
        .await?;
    let doc = doc.map(|d| d.value).unwrap_or_default();
    let Some(place) = doc["landed"]["place"].as_u64() else {
        return Ok(if doc["closed_at"].is_string() {
            Stands::Closed
        } else {
            Stands::Open
        });
    };
    let event = hub.read_at(&Place::new(EVENTS, place)).await?;
    let commit = event
        .filter(|m| m.env.kind == "evt.lander.landed" && named(m).contains(task))
        .and_then(|m| Some(m.body["merge"]["merge_commit"].as_str()?.to_owned()));
    Ok(match commit {
        Some(commit) => landed(&commit),
        None => Stands::Over(format!("{repo}#{issue} has landed")),
    })
}

async fn stands(hub: &dyn Hub, entry: &Entry) -> Result<Stands> {
    Ok(match entry {
        Entry::Issue(task) => Box::pin(issue_stands(hub, task)).await?,
        Entry::Thread(id) => {
            let thread = Thread::read(hub, id).await?;
            match thread.as_ref().and_then(Thread::over) {
                Some(state) => Stands::Over(format!("{id} is {state}")),
                None => Stands::Open,
            }
        }
        // Only a person says that these are over.
        Entry::Operator(_) | Entry::Other(_) => Stands::Open,
    })
}

/// Tasks that wait for each other.
struct Ring {
    shown: String,
    /// Each of its tasks with the time of its wait. A wait that ended and came again
    /// makes another ring.
    key: String,
}

fn shown(task: &Task) -> String {
    format!("{}#{}", task.repo, task.issue)
}

/// A ring through this task that nobody was told of. The rows say who waits, since
/// a document can be behind. What is over or closed is no link.
async fn ring(hub: &dyn Hub, row: &Row) -> Result<Option<Ring>> {
    let Some(first) = row.waits.now.clone() else {
        return Ok(None);
    };
    let task = &row.task;
    let mut seen = BTreeSet::new();
    let mut open = vec![vec![(task.clone(), first)]];
    while let Some(path) = open.pop() {
        let Some((_, last)) = path.last() else {
            continue;
        };
        for entry in last.entries() {
            let Entry::Issue(named) = &entry else {
                continue;
            };
            if !matches!(stands(hub, &entry).await?, Stands::Open) {
                continue;
            }
            // A pull request stands for its task.
            let owner = Observation::task_of(hub, (&named.repo, named.issue)).await?;
            let next = match owner {
                Owner::Task(owner) => owner,
                _ => named.clone(),
            };
            if next == *task {
                let mut links: Vec<_> = path
                    .iter()
                    .map(|(t, w)| format!("{} {}", shown(t), w.since))
                    .collect();
                links.sort();
                let key = links.join(", ");
                if path.iter().any(|(_, w)| w.ring.as_ref() == Some(&key)) {
                    continue;
                }
                let tasks = path.iter().map(|(t, _)| t).chain([task]);
                let shown: Vec<_> = tasks.map(shown).collect();
                return Ok(Some(Ring {
                    shown: shown.join(" -> "),
                    key,
                }));
            }
            if seen.insert(next.clone())
                && let Some(row) = saved(hub, &next).await?
                && let Some(wait) = row.waits.now
            {
                let mut path = path.clone();
                path.push((next, wait));
                open.push(path);
            }
        }
    }
    Ok(None)
}

/// The pull request that this event is of. Any of them can end it, open it again or
/// prove whose it is.
fn pull_named(m: &Message) -> Option<Task> {
    let of = matches!(m.env.kind.as_str(), "evt.lander.landed" | "evt.forge.pr");
    let about = m.env.about.as_ref().filter(|_| of)?;
    Some(Task {
        repo: about.repo.clone()?,
        issue: about.pr?,
    })
}

impl Row {
    /// The last note that gave this worker its work. Another one ends its wait. None
    /// for a reviewer whose request stands no longer.
    fn work_note(&self, role: &str) -> Option<String> {
        if crate::worker::review(role) {
            let worker = self.task.worker(role);
            return self
                .requests_of(&worker)
                .next()
                .map(routing::Order::note_id);
        }
        self.last_note.clone()
    }

    /// End a wait whose worker was given work since. True if it did.
    pub(super) fn drop_stale_wait(&mut self) -> bool {
        let stale = self
            .waits
            .now
            .as_ref()
            .is_some_and(|w| self.work_note(&w.role) != w.prior_note);
        if stale {
            self.waits.now = None;
        }
        stale
    }
}

impl Handling<'_> {
    /// Keep what this blocked event of the implementor or a reviewer waits for. False
    /// if it gives no wait, so that its words count. The caller saves the row, and the
    /// route that follows looks at the wait.
    pub(super) async fn wait_said(
        &self,
        hub: &dyn Hub,
        row: &mut Row,
        (worker, m): (&Worker, &Message),
        at: At,
    ) -> Result<bool> {
        let reviews = crate::worker::review(&worker.role);
        // Nothing starts a helper again, and a pin updater's block has its own check.
        if !reviews && worker.role != "impl" {
            return Ok(false);
        }
        let Some(list) = waits_for::listed(m) else {
            return Ok(false);
        };
        if row.waits.at.is_some_and(|last| !at.newer(&last)) {
            return Ok(true);
        }
        let note = row.work_note(&worker.role);
        // Without a request there is nothing that could start the reviewer.
        if reviews && note.is_none() {
            return Ok(false);
        }
        // It was started for this list and names it again, so its words count: one
        // more start would only give the same answer.
        if row.waits.woken(&worker.role, &list) {
            let mut over = true;
            for entry in &waits_for::entries(&list) {
                over &= matches!(stands(hub, entry).await?, Stands::Over(_));
            }
            if over {
                row.waits.now = None;
                return Ok(false);
            }
        }
        let wait = Wait::of(m, &worker.role, list, row.waits.now.as_ref(), note);
        row.waits.now = Some(wait);
        row.waits.at = Some(at);
        Ok(true)
    }

    /// State the row's wait in its document, or that there is none.
    pub(super) async fn state_wait(
        &self,
        hub: &dyn Hub,
        j: &mut Journal,
        rev: &mut Revision,
    ) -> Result<()> {
        let row = &mut *j.row;
        if row.waits.state(hub, &row.task).await? {
            *rev = j.save(hub, Some(*rev)).await?;
        }
        Ok(())
    }

    /// After a route, which can have given the worker other work. Only a task that
    /// waits costs more than one read.
    pub(super) async fn settle_wait(&self, hub: &dyn Hub, task: &Task) -> Result<()> {
        if waits_for::of(hub, task).await?.is_none() {
            return Ok(());
        }
        let reads = self.tuning.get().history_reads;
        let (mut j, rev) = Journal::load(hub, &self.reading, task, None, reads).await?;
        let Some(mut rev) = rev else {
            return Ok(());
        };
        if j.row.drop_stale_wait() {
            rev = j.save(hub, Some(rev)).await?;
        }
        self.state_wait(hub, &mut j, &mut rev).await
    }

    /// Look at the wait of this task. Gives the step that starts its worker, once
    /// every entry is over and nothing stands in the way. The controller is told
    /// once of an issue that closed with no landing, and of a ring.
    pub(super) async fn wait_over(
        &self,
        hub: &dyn Hub,
        j: &mut Journal,
        rev: &mut Revision,
        trigger: u64,
    ) -> Result<Option<Stepped>> {
        if j.row.work.ended {
            return Ok(None);
        }
        // A start that a stop cut short. The timer of the steps would do it later.
        if j.row.stepped.as_ref().is_some_and(Stepped::wakes) {
            let (_, next) = Box::pin(self.resume(hub, j, *rev, Some(trigger))).await?;
            *rev = self.park(hub, j, next).await?;
        }
        if j.row.drop_stale_wait() {
            *rev = j.save(hub, Some(*rev)).await?;
            self.state_wait(hub, j, rev).await?;
        }
        let Some(wait) = j.row.waits.now.clone() else {
            return Ok(None);
        };
        let entries = wait.entries();
        let (mut over, mut closed) = (Vec::new(), Vec::new());
        for entry in &entries {
            match (stands(hub, entry).await?, entry) {
                (Stands::Over(what), _) => over.push(what),
                (Stands::Closed, Entry::Issue(task)) => closed.push(task.clone()),
                _ => (),
            }
        }
        let worker = j.row.task.worker(&wait.role);
        let Some((_, binding)) = j.row.bound_now(hub, &worker).await? else {
            return Ok(None);
        };
        self.tell_wait(hub, j, rev, (trigger, &worker, binding.number), closed)
            .await?;
        if over.len() < entries.len()
            || j.row.pending.is_some()
            || j.row.stepped.as_ref().is_some_and(Stepped::open)
            || self.held_now(hub, j, rev, trigger).await?
        {
            return Ok(None);
        }
        let tuning = self.tuning.get();
        let now = hub.clock().now();
        for entry in &entries {
            if let Entry::Thread(id) = entry
                && let Some(thread) = Thread::read(hub, id).await?
            {
                let limit = tuning.worker_stop_reminder_seconds;
                if thread.starts(&worker.seat(), &wait.since, now, limit) {
                    return Ok(None);
                }
            }
        }
        let reviews = crate::worker::review(&worker.role);
        let asked = AskedBy {
            request: format!("wait-{}", wait.event),
            reason: single_line(&over.join("; "), tuning.step_reason_bytes),
            seat: None,
            supersedes: None,
            conflict: None,
            failed: j.row.failed_lead().filter(|_| !reviews),
            over: false,
            keeps: None,
            wait: true,
        };
        let step = if reviews {
            let Some(order) = j.row.requests_of(&worker).next().cloned() else {
                return Ok(None);
            };
            // Its receipt answers the request, so there is nothing to ask again.
            if j.row.answered(hub, &order).await? {
                j.row.waits.now = None;
                *rev = j.save(hub, Some(*rev)).await?;
                self.state_wait(hub, j, rev).await?;
                return Ok(None);
            }
            let seats = j.taken(hub).await?;
            let change = order.change();
            let again = self.again(hub, &mut j.row, &seats, change, asked.clone());
            // The end of what stands in the way comes here again.
            let Ok(order) = Box::pin(again).await? else {
                return Ok(None);
            };
            let aside = order.set_aside().to_vec();
            Stepped::turn(asked, None, aside, Some(order))
        } else {
            // The same: the end of the turn that runs, or of the note's.
            if at_rest(hub, &j.row, &worker, false).await?.is_err() {
                return Ok(None);
            }
            let aside = held(hub, &worker, &binding).await?.into_iter().collect();
            Stepped::turn(asked, j.row.work.class, aside, None)
        };
        // Saved together with the step.
        j.row.waits.now = None;
        j.row.waits.wake(wait.role, wait.waits_for);
        Ok(Some(step))
    }

    /// Tell the controller of each closure and of a ring that it does not know yet, in
    /// one escalation. An issue that was opened again is news if it closes again.
    async fn tell_wait(
        &self,
        hub: &dyn Hub,
        j: &mut Journal,
        rev: &mut Revision,
        (trigger, worker, binding): (u64, &Worker, u64),
        closed: Vec<Task>,
    ) -> Result<()> {
        let ring = Box::pin(ring(hub, &j.row)).await?;
        let wait = j.row.waits.now.as_ref().context("no wait")?;
        if closed == wait.told && ring.is_none() {
            return Ok(());
        }
        let new = closed.iter().filter(|t| !wait.told.contains(t));
        let new: Vec<_> = new.map(shown).collect();
        let name = worker.seat().written();
        let mut news = Vec::new();
        if !new.is_empty() {
            news.push(format!(
                "{name} waits for {}, closed with no landing: it waits until somebody gives it \
                 work, or until that is opened again and lands",
                new.join(", ")
            ));
        }
        if let Some(ring) = &ring {
            news.push(format!(
                "{name} is blocked, and these wait for each other: {}",
                ring.shown
            ));
        }
        if !news.is_empty() {
            let at = self.place_of(hub, trigger).await?;
            let of = (worker.clone(), binding);
            let what = news.join("; ");
            if !self.tell_of_wait(hub, &mut j.row, at, of, what).await? {
                // This event has told something else of the task. The next one does it.
                return Ok(());
            }
        }
        let wait = j.row.waits.now.as_mut().context("no wait")?;
        wait.told = closed;
        if let Some(ring) = ring {
            wait.ring = Some(ring.key);
        }
        *rev = j.save(hub, Some(*rev)).await?;
        self.tell_controller(hub, j, rev).await
    }

    /// Start the worker. Where that is refused nothing else starts it, so the
    /// controller is told.
    pub(super) async fn start_waiting(
        &self,
        hub: &dyn Hub,
        j: Journal,
        rev: Revision,
        step: Stepped,
        trigger: u64,
    ) -> Result<()> {
        let task = j.row.task.clone();
        let role = step.role();
        let Err(why) = self.take_up(hub, j, rev, step).await? else {
            return Ok(());
        };
        let reads = self.tuning.get().history_reads;
        let (mut j, rev) = Journal::load(hub, &self.reading, &task, None, reads).await?;
        let worker = task.worker(&role);
        // A request that stands no longer is replaced by the route.
        if j.row.work.ended || (role != "impl" && j.row.work_note(&role).is_none()) {
            return Ok(());
        }
        if let Some(mut rev) = rev
            && let Some((_, binding)) = j.row.bound_now(hub, &worker).await?
        {
            let at = self.place_of(hub, trigger).await?;
            let name = worker.seat().written();
            let what = format!("what {name} waited for is over, but it was not started: {why}");
            let of = (worker, binding.number);
            if self.tell_of_wait(hub, &mut j.row, at, of, what).await? {
                rev = j.save(hub, Some(rev)).await?;
                self.tell_controller(hub, &mut j, &mut rev).await?;
            }
        }
        Ok(())
    }

    /// Look again at each task that waits for this one, which this event ends or
    /// opens, or at all.
    pub(super) async fn wake_waiting(
        &self,
        hub: &dyn Hub,
        moved: Option<&Task>,
        trigger: u64,
    ) -> Result<()> {
        for waiting in waits_for::all(hub).await? {
            let names = |moved: &Task| {
                let mut entries = waiting.entries().into_iter();
                entries.any(|e| matches!(e, Entry::Issue(task) if task == *moved))
            };
            if moved.is_none_or(names) {
                Box::pin(self.route(hub, &waiting.task, trigger)).await?;
            }
        }
        Ok(())
    }

    /// The same for the pull request that this event is of, if it is of one.
    pub(super) async fn wake_for_pull(&self, hub: &dyn Hub, m: &Message) -> Result<()> {
        match pull_named(m) {
            Some(pull) => Box::pin(self.wake_waiting(hub, Some(&pull), m.place.seq)).await,
            None => Ok(()),
        }
    }
}
