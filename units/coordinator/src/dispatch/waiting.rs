//! A task that waits sleeps (#7240). Its implementor or a reviewer named what it
//! waits for, so nobody is told and no turn starts until every entry is over. Then
//! that worker gets one more turn, by the same step as an operator's (step.rs), under
//! IDs made from the blocked event. So a cut start is finished and never made twice.
//!
//! The rows of the tasks say what has landed. The coordinator folds a landing before
//! it looks here, and a wait that is written later finds the row.
use super::routing::NotAgain;
use super::step::{Stepped, at_rest, held};
use super::*;
use crate::{
    events::AskedBy,
    pull::{Observation, Owner},
    redact::single_line,
    waits_for::{self, Entry, Owed, Thread, Wait},
};
use std::collections::VecDeque;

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
    let mut closed = false;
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
            (_, true) => closed = true,
            _ => (),
        }
    }
    // A landing that names the task too ends that, and says nothing here of a pull
    // request that the forge has not proved to be its. It goes before a close.
    let pull = hub.doc_get(&format!("doc.state.pr.{}", task.key())).await?;
    let commit = pull
        .as_ref()
        .and_then(|p| p.value["landed"]["merge"].as_str());
    if let Some(commit) = commit {
        return Ok(landed(commit));
    }
    if closed {
        return Ok(Stands::Closed);
    }
    if pull.is_some() {
        return Ok(Stands::Open);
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
    links: Vec<String>,
    /// The controller knows of these, or of these and more.
    told: bool,
}

fn shown(task: &Task) -> String {
    format!("{}#{}", task.repo, task.issue)
}

/// A task that waits, and those that it waits for.
struct Node {
    wait: Wait,
    next: BTreeSet<Task>,
    /// The one by which the search came here first.
    from: Option<Task>,
}

/// All the tasks that wait for each other with this one. Rings that share a task are
/// one, so they are told of once. The rows say who waits, since a document can be
/// behind. What is over or closed is no link.
async fn ring(hub: &dyn Hub, row: &Row) -> Result<Option<Ring>> {
    let task = &row.task;
    let mut nodes = BTreeMap::new();
    let mut open = VecDeque::from([(task.clone(), row.waits.now.clone(), None)]);
    // The nearest one that waits for this task again.
    let mut last = None;
    while let Some((at, wait, from)) = open.pop_front() {
        let Some(wait) = wait else {
            continue;
        };
        if nodes.contains_key(&at) {
            continue;
        }
        let mut next = BTreeSet::new();
        for entry in wait.entries() {
            let Entry::Issue(named) = &entry else {
                continue;
            };
            if !matches!(stands(hub, &entry).await?, Stands::Open) {
                continue;
            }
            // A pull request stands for its task.
            let owner = Observation::task_of(hub, (&named.repo, named.issue)).await?;
            let to = match owner {
                Owner::Task(owner) => owner,
                _ => named.clone(),
            };
            if to == *task {
                last.get_or_insert_with(|| at.clone());
            } else if !nodes.contains_key(&to) {
                let wait = saved(hub, &to).await?.and_then(|row| row.waits.now);
                open.push_back((to.clone(), wait, Some(at.clone())));
            }
            next.insert(to);
        }
        nodes.insert(at, Node { wait, next, from });
    }
    let Some(last) = last else {
        return Ok(None);
    };
    let mut path = vec![task, &last];
    while let Some(from) = nodes
        .get(path[path.len() - 1])
        .and_then(|n| n.from.as_ref())
    {
        path.push(from);
    }
    path.reverse();
    let path: Vec<_> = path.into_iter().map(shown).collect();
    let mut text = path.join(" -> ");

    // All were reached from this task. Those that lead back to it are in the ring.
    let mut group = BTreeSet::from([task]);
    loop {
        let more: Vec<_> = nodes
            .iter()
            .filter(|(t, n)| !group.contains(t) && n.next.iter().any(|to| group.contains(to)))
            .map(|(t, _)| t)
            .collect();
        if more.is_empty() {
            break;
        }
        group.extend(more);
    }
    if group.len() >= path.len() {
        let all: Vec<_> = group.iter().map(|t| shown(t)).collect();
        text += &format!(" (in all {})", all.join(", "));
    }
    let members = group
        .iter()
        .filter_map(|t| Some((*t, &nodes.get(*t)?.wait)));
    let links: Vec<_> = members
        .clone()
        .map(|(t, w)| format!("{} {}", shown(t), w.since))
        .collect();
    let told = members
        .map(|(_, w)| &w.ring)
        .any(|known| links.iter().all(|link| known.contains(link)));
    Ok(Some(Ring {
        shown: text,
        links,
        told,
    }))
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

fn not_started(worker: &Worker, why: &str) -> String {
    let name = worker.seat().written();
    format!("what {name} waited for is over, but it was not started: {why}")
}

impl Row {
    /// Keep that the start of this worker was refused, until the controller knows.
    pub(super) fn owe_refused(&mut self, role: String, why: &str) {
        let prior_note = self.work_note(&role);
        self.waits.owed = Some(Owed {
            role,
            why: why.to_owned(),
            prior_note,
        });
    }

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

    /// End a wait, and settle a refused start, whose worker was given work since. True
    /// if it did.
    pub(super) fn drop_stale_wait(&mut self) -> bool {
        let stale = self
            .waits
            .now
            .as_ref()
            .is_some_and(|w| self.work_note(&w.role) != w.prior_note);
        if stale {
            self.waits.now = None;
        }
        let owed = self.waits.owed.as_ref();
        let moot = owed.is_some_and(|o| self.work_note(&o.role) != o.prior_note);
        if moot {
            self.waits.owed = None;
        }
        stale || moot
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

    /// After a route, which can have given the worker other work: that ends its wait,
    /// and settles a start that was refused. What is left of one is told here.
    pub(super) async fn settle_wait(&self, hub: &dyn Hub, task: &Task, trigger: u64) -> Result<()> {
        if Row::newest(hub, task).await?.waits.settled() {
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
        self.state_wait(hub, &mut j, &mut rev).await?;
        self.tell_refused(hub, &mut j, &mut rev, trigger).await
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
            *rev = next;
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
            let order = match Box::pin(again).await? {
                Ok(order) => order,
                // The end of what stands in the way comes here again.
                Err(NotAgain::Busy(_)) => return Ok(None),
                // This does not end by itself, unless the route asks anew. The wait
                // stays, in case it does.
                Err(NotAgain::Refused(why)) => {
                    if wait.refused.as_ref() != Some(&why) {
                        j.row.owe_refused(wait.role, &why);
                        *rev = j.save(hub, Some(*rev)).await?;
                    }
                    return Ok(None);
                }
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
        // Another of its tasks can have told of the ring. Each keeps that, since the
        // wait of the one that told can end first.
        let known = |r: &Ring| r.links.iter().all(|link| wait.ring.contains(link));
        if closed == wait.told && ring.as_ref().is_none_or(known) {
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
        if let Some(ring) = ring.as_ref().filter(|r| !r.told) {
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
            wait.ring = ring.links;
        }
        *rev = j.save(hub, Some(*rev)).await?;
        self.tell_controller(hub, j, rev).await
    }

    /// Tell the controller once of a start that was refused. The row keeps it until
    /// then, since nothing else starts the worker.
    async fn tell_refused(
        &self,
        hub: &dyn Hub,
        j: &mut Journal,
        rev: &mut Revision,
        trigger: u64,
    ) -> Result<()> {
        let Some(owed) = j.row.waits.owed.clone() else {
            return Ok(());
        };
        let worker = j.row.task.worker(&owed.role);
        let mut moot = j.row.work_note(&owed.role) != owed.prior_note;
        if crate::worker::review(&owed.role) && !moot {
            // Its receipt can be what refused the start.
            moot = match j.row.requests_of(&worker).next().cloned() {
                Some(order) => j.row.answered(hub, &order).await?,
                None => true,
            };
        }
        if !moot {
            let Some((_, binding)) = j.row.bound_now(hub, &worker).await? else {
                return Ok(());
            };
            let at = self.place_of(hub, trigger).await?;
            let what = not_started(&worker, &owed.why);
            let of = (worker, binding.number);
            if !self.tell_of_wait(hub, &mut j.row, at, of, what).await? {
                // This event has told something else of the task. The next one does it.
                return Ok(());
            }
        }
        j.row.waits.owed = None;
        if let Some(wait) = j.row.waits.now.as_mut().filter(|_| !moot) {
            wait.refused = Some(owed.why);
        }
        *rev = j.save(hub, Some(*rev)).await?;
        self.tell_controller(hub, j, rev).await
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
