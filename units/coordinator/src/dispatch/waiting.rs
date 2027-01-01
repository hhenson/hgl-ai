//! A task that waits sleeps (#7240). Its implementor named what it waits for, so
//! nobody is told and no turn starts until every entry is over. Then it gets one
//! more turn, by the same step as an operator's (step.rs), under IDs made from the
//! blocked event. So a cut start is finished and never made twice.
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

/// What a blocked event of an implementor comes to.
pub(super) enum Word {
    /// It is kept as a wait, and nobody is told.
    Asleep,
    /// It is kept, but the tasks of this ring wait for each other.
    Ring(String),
    /// It names nothing to wait for.
    Plain,
}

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
    if let Some(pull) = Observation::seen(hub, (repo, *issue)).await? {
        let (mut merged, mut gone) = (pull.merged, pull.gone);
        if let Some(owner) = &pull.task
            && let Some(row) = saved(hub, owner).await?
        {
            if let Some(commit) = row.closing.landed_pull(*issue) {
                return Ok(Stands::Over(format!(
                    "{repo}#{issue} has landed as {commit}"
                )));
            }
            merged |= row.closing.merged_pull(*issue);
            if let Some(now) = row.review.pull_now(*issue) {
                (merged, gone) = (merged || now.0, now.1);
            }
        }
        return Ok(match (merged, gone) {
            (true, _) => Stands::Over(format!("{repo}#{issue} has merged")),
            (_, true) => Stands::Closed,
            _ => Stands::Open,
        });
    }
    if let Some(row) = saved(hub, task).await? {
        return Ok(match row.ending() {
            None => Stands::Open,
            Some(closing::Ending::Landed(commit)) => {
                Stands::Over(format!("{repo}#{issue} has landed as {commit}"))
            }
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
    Ok(Stands::Over(match commit {
        Some(commit) => format!("{repo}#{issue} has landed as {commit}"),
        None => format!("{repo}#{issue} has landed"),
    }))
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

/// The tasks that wait for each other through this one, from it and back to it.
async fn ring(hub: &dyn Hub, task: &Task, entries: Vec<Entry>) -> Result<Option<String>> {
    let shown = |t: &Task| format!("{}#{}", t.repo, t.issue);
    let mut seen = BTreeSet::new();
    let mut open = vec![(entries, vec![shown(task)])];
    while let Some((entries, path)) = open.pop() {
        for entry in entries {
            let Entry::Issue(named) = entry else {
                continue;
            };
            // A pull request stands for its task.
            let owner = Observation::task_of(hub, (&named.repo, named.issue)).await?;
            let next = match owner {
                Owner::Task(owner) => owner,
                _ => named,
            };
            let mut path = path.clone();
            path.push(shown(&next));
            if next == *task {
                return Ok(Some(path.join(" -> ")));
            }
            if seen.insert(next.clone())
                && let Some(Ok(waiting)) = waits_for::of(hub, &next).await?
            {
                open.push((waiting.entries(), path));
            }
        }
    }
    Ok(None)
}

/// The pull request of an event that can end one.
fn pull_named(m: &Message) -> Option<Task> {
    let ends = match m.env.kind.as_str() {
        "evt.lander.landed" => true,
        "evt.forge.pr" => matches!(
            m.body["kind"].as_str(),
            Some("pull-request-closed" | "pull-request-merged")
        ),
        _ => false,
    };
    let about = m.env.about.as_ref().filter(|_| ends)?;
    Some(Task {
        repo: about.repo.clone()?,
        issue: about.pr?,
    })
}

impl Handling<'_> {
    /// Keep what this blocked event of the implementor waits for. The caller saves
    /// the row.
    pub(super) async fn wait_said(
        &self,
        hub: &dyn Hub,
        row: &mut Row,
        m: &Message,
        at: At,
    ) -> Result<Word> {
        let Some(list) = waits_for::listed(m) else {
            return Ok(Word::Plain);
        };
        if row.waits.at.is_some_and(|last| !at.newer(&last)) {
            return Ok(Word::Asleep);
        }
        let entries = waits_for::entries(&list);
        // It was started for this list and names it again, so its words count: one
        // more start would only give the same answer.
        if row.waits.woke == list {
            let mut over = true;
            for entry in &entries {
                over &= matches!(stands(hub, entry).await?, Stands::Over(_));
            }
            if over {
                row.waits.now = None;
                return Ok(Word::Plain);
            }
        }
        let wait = Wait::of(m, list, row.waits.now.as_ref(), row.last_note.clone());
        row.waits.now = Some(wait);
        row.waits.at = Some(at);
        Ok(match Box::pin(ring(hub, &row.task, entries)).await? {
            Some(ring) => Word::Ring(ring),
            None => Word::Asleep,
        })
    }

    /// Look at the wait of this task. Gives the step that starts its worker, once
    /// every entry is over and nothing stands in the way. The controller is told
    /// once of an issue that closed with no landing.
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
        let Some(wait) = j.row.waits.now.clone() else {
            return Ok(None);
        };
        if j.row.last_note != wait.prior_note {
            // Somebody has given it work since.
            j.row.waits.now = None;
            *rev = j.save(hub, Some(*rev)).await?;
            self.tell_controller(hub, j, rev).await?;
            return Ok(None);
        }
        let entries = wait.entries();
        let (mut over, mut closed) = (Vec::new(), Vec::new());
        for entry in &entries {
            match (stands(hub, entry).await?, entry) {
                (Stands::Over(what), _) => over.push(what),
                (Stands::Closed, Entry::Issue(task)) => closed.push(task.clone()),
                _ => (),
            }
        }
        if closed != wait.told {
            self.tell_closed(hub, j, rev, trigger, closed).await?;
        }
        if over.len() < entries.len()
            || j.row.pending.is_some()
            || j.row.stepped.as_ref().is_some_and(Stepped::open)
            || self.held_now(hub, j, rev, trigger).await?
        {
            return Ok(None);
        }
        let worker = j.row.task.worker("impl");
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
        let Some(binding) = self.bound_now(hub, &j.row, &worker).await? else {
            return Ok(None);
        };
        // The end of the turn that runs, or of the note's, comes here again.
        if at_rest(hub, &j.row, &worker, false).await?.is_err() {
            return Ok(None);
        }
        let aside = held(hub, &worker, &binding).await?.into_iter().collect();
        let asked = AskedBy {
            request: format!("wait-{}", wait.event),
            reason: single_line(&over.join("; "), tuning.step_reason_bytes),
            seat: None,
            supersedes: None,
            conflict: None,
            failed: j.row.failed_lead(),
            over: false,
            keeps: None,
            wait: true,
        };
        // Saved together with the step.
        j.row.waits.now = None;
        j.row.waits.woke = wait.waits_for;
        Ok(Some(Stepped::turn(asked, j.row.work.class, aside, None)))
    }

    /// The binding in force of this worker. None also while its document cannot be
    /// read.
    async fn bound_now(
        &self,
        hub: &dyn Hub,
        row: &Row,
        worker: &Worker,
    ) -> Result<Option<Binding>> {
        if unread_worker(hub, worker).await?.is_some() {
            return Ok(None);
        }
        let Some(doc) = closing::worker_doc(hub, worker).await? else {
            return Ok(None);
        };
        let mut seats = Snapshot::default();
        seats.seat(doc)?;
        seats.set_aside(&row.task, &row.work.prior, row.reopened());
        let bound = seats.workers.get(worker).filter(|h| !h.cleared);
        Ok(bound.and_then(|h| h.current.clone()))
    }

    /// Tell the controller once of each of these that it does not know yet. One that
    /// was opened again is news if it closes again.
    async fn tell_closed(
        &self,
        hub: &dyn Hub,
        j: &mut Journal,
        rev: &mut Revision,
        trigger: u64,
        closed: Vec<Task>,
    ) -> Result<()> {
        let wait = j.row.waits.now.as_ref().context("no wait")?;
        let new: Vec<_> = closed
            .iter()
            .filter(|t| !wait.told.contains(t))
            .map(|t| format!("{}#{}", t.repo, t.issue))
            .collect();
        if !new.is_empty() {
            let worker = j.row.task.worker("impl");
            let Some(binding) = self.bound_now(hub, &j.row, &worker).await? else {
                return Ok(());
            };
            let at = self.place_of(hub, trigger).await?;
            let what = format!(
                "{} waits for {}, closed with no landing: it waits until somebody assigns the \
                 task, or until that is opened again and lands",
                worker.seat().written(),
                new.join(", ")
            );
            let of = (worker, binding.number);
            if !self.tell_of_wait(hub, &mut j.row, at, of, what).await? {
                // This event has told something else of the task. The next one does it.
                return Ok(());
            }
        }
        let wait = j.row.waits.now.as_mut().context("no wait")?;
        wait.told = closed;
        *rev = j.save(hub, Some(*rev)).await?;
        self.tell_controller(hub, j, rev).await
    }

    /// Look again at each task that waits for one of these, which this event has
    /// ended, or at all of which something is over.
    pub(super) async fn wake_waiting(
        &self,
        hub: &dyn Hub,
        ended: Option<&Task>,
        trigger: u64,
    ) -> Result<()> {
        for waiting in waits_for::all(hub).await? {
            let entries = waiting.entries();
            let mut due = false;
            for entry in &entries {
                due |= match ended {
                    Some(ended) => matches!(entry, Entry::Issue(task) if task == ended),
                    None => !matches!(stands(hub, entry).await?, Stands::Open),
                };
            }
            if due {
                Box::pin(self.route(hub, &waiting.task, trigger)).await?;
            }
        }
        Ok(())
    }

    /// The same for the pull request that this event ends, if it is of one.
    pub(super) async fn wake_for_pull(&self, hub: &dyn Hub, m: &Message) -> Result<()> {
        match pull_named(m) {
            Some(pull) => Box::pin(self.wake_waiting(hub, Some(&pull), m.place.seq)).await,
            None => Ok(()),
        }
    }
}
