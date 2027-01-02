//! Admission from routing/cap.rs and its pending reservations. The bridge owns
//! binding history. Only the repository cap looks at open work in state.
use crate::{Binding, Complexity, Pool, Refusal, Risk, Worker};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
pub struct Task {
    pub repo: String,
    pub issue: u64,
}

impl Task {
    pub fn worker(&self, role: &str) -> Worker {
        Worker {
            task: self.clone(),
            role: role.into(),
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct Work {
    /// The control seat that works the task itself. It is read from the turns
    /// with each snapshot (`Row::control`), and never saved.
    #[serde(skip)]
    pub control: Option<String>,
    pub class: Option<Complexity>,
    // Absent in rows from before #3470, until the task's labels change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub risk: Option<Risk>,
    #[serde(default)]
    pub labels_at: u64,
    pub writers: BTreeSet<String>,
    pub asks: BTreeMap<String, BTreeSet<String>>,
    pub ended: bool,
    // By role, the last binding of the task's earlier lifetimes that the
    // bridge had not cleared when the issue opened again.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub prior: BTreeMap<String, u64>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct History {
    pub last_number: u64,
    pub(crate) written: BTreeMap<u64, Binding>,
    // A reservation restored from a decision is insufficient for effort.
    pub(crate) observed: Option<u64>,
    pub hosts: BTreeSet<String>,
    pub current: Option<Binding>,
    pub owed: Option<String>,
    // It holds nothing: the bridge cleared it, or it is set aside.
    pub cleared: bool,
    // The task was opened again since, so a cleared one can be bound anew.
    pub(crate) again: bool,
    // Of an earlier lifetime, and the bridge has yet to clear it.
    pub(crate) set_aside: bool,
    // It asked the owner, and no turn has taken the answer yet.
    asks_owner: bool,
    // A turn runs, or it waits for a build, a test run or a helper.
    busy: bool,
}

#[derive(Deserialize)]
struct Entry {
    #[serde(flatten)]
    binding: Binding,
    left_work: Option<String>,
    #[serde(default)]
    void: bool,
    #[serde(default)]
    released: bool,
    #[serde(default)]
    wrote: Vec<String>,
}

#[derive(Deserialize)]
struct Seat {
    bindings: Option<Vec<Entry>>,
    #[serde(default)]
    voided: Vec<u64>,
    #[serde(default)]
    cleared: bool,
    #[serde(default)]
    turns: Vec<serde_json::Value>,
}

/// Whether a task in hand keeps places for its coming reviews (#7194).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stand {
    /// A worker of it runs a turn or waits for a build, a test run or a helper,
    /// or its author has a note to take.
    Works,
    /// Its Ready waits for review, sign-off or landing.
    Asked,
    /// Neither: it is blocked, held, or waits for a person.
    Parked,
}

impl Stand {
    pub(crate) fn text(self) -> &'static str {
        match self {
            Self::Works => "in work",
            Self::Asked => "review asked for",
            Self::Parked => "parked",
        }
    }
}

#[derive(Clone, Default, Debug)]
pub struct Snapshot {
    pub(crate) labels: BTreeMap<Task, Vec<String>>,
    pub tasks: BTreeMap<Task, Work>,
    pub workers: BTreeMap<Worker, History>,
    pub pending: BTreeMap<Worker, Binding>,
    pub pulls: BTreeMap<String, BTreeSet<u64>>,
    pub pr_tasks: BTreeMap<String, BTreeMap<u64, Task>>,
    pub slots: BTreeSet<Task>,
    pub task_prs: BTreeMap<Task, u64>,
    /// What usage held back at the last pick, if that alone could be short.
    pub(crate) spent: BTreeSet<crate::allowance::Offered>,
    /// Refused stage offers each task is on record as waiting for an allowance
    /// on, keyed by worker role and kept until its review binds (allowance.rs).
    pub waiting_offers: BTreeMap<Task, BTreeMap<String, BTreeSet<crate::allowance::Offered>>>,
    /// Offers accepted by the receipt policy for the current missing stage.
    /// An empty map for a task means the policy yielded no missing stage.
    /// An empty set for a role means its stage accepts no configured offer.
    pub(crate) review_offers: BTreeMap<Task, BTreeMap<String, BTreeSet<crate::allowance::Offered>>>,
    /// The tasks with a worker that an open question to the owner holds,
    /// whoever asked it (question.rs).
    pub(crate) asked: BTreeSet<Task>,
    /// How the other tasks in hand stand. One that is not in it keeps its places.
    pub stands: BTreeMap<Task, Stand>,
    /// Hosts whose bridge gave no answer to a bind of another task.
    pub(crate) silent: BTreeSet<String>,
    /// By its seat, where each standing role serves (place.rs). One that is not in
    /// it serves at its row's own account.
    pub(crate) serves: BTreeMap<String, crate::allowance::Offered>,
    /// The tasks with a seat document that cannot be read, and why. Each goes
    /// no further until it can. No other task waits for it.
    pub(crate) unread: BTreeMap<Task, String>,
    /// Every seat document that cannot be read, also one of no task.
    pub(crate) faults: Vec<String>,
}

pub(crate) fn turn_task(body: &serde_json::Value) -> serde_json::Result<Task> {
    let task = body
        .get("task")
        .unwrap_or_else(|| match body["seat"]["kind"].as_str() {
            Some("worker" | "topic") => &body["seat"],
            _ => &body["target"],
        });
    serde_json::from_value(task.clone())
}

/// The entries of this task's workers, which lie together. Each task in hand asks for
/// its own, so a walk over all of them costs the square of what is open (#8273).
pub(crate) fn of_task<'a, T>(
    all: &'a BTreeMap<Worker, T>,
    task: &'a Task,
) -> impl Iterator<Item = (&'a Worker, &'a T)> {
    all.range(task.worker("")..)
        .take_while(move |(w, _)| w.task == *task)
}

impl Snapshot {
    pub fn seat(&mut self, doc: serde_json::Value) -> anyhow::Result<()> {
        self.read(&doc)
    }

    /// Take in the document with this key. One that cannot be read holds its
    /// own task alone, and its worker still counts as far as it shows a place.
    pub fn take(&mut self, key: &str, doc: &serde_json::Value) {
        use hgl_ai_kit::Seat;
        let named = key.strip_prefix("doc.bridge.seat.");
        let named = named.and_then(|key| Seat::from_key(key).ok());
        let parts = Seat::deserialize(&doc["seat"]).ok();
        // The key says whose place it is. Other parts would hide that worker.
        let read = match (&named, &parts) {
            (Some(_), _) if parts != named => Err(anyhow::anyhow!(
                "its seat is not the one that its key names"
            )),
            (None, None) => Err(anyhow::anyhow!("it names no seat")),
            _ => self.read(doc),
        };
        if let Err(why) = read {
            self.hold(key, doc, named.or(parts), &why);
        }
    }

    /// Take over what the snapshot of one document says of this task.
    pub(crate) fn join(&mut self, one: &Self, task: &Task) {
        if let Some(work) = one.tasks.get(task) {
            let own = self.tasks.entry(task.clone()).or_default();
            own.writers.extend(work.writers.iter().cloned());
        }
        let workers = one.workers.iter().filter(|(w, _)| w.task == *task);
        self.workers
            .extend(workers.map(|(w, h)| (w.clone(), h.clone())));
    }

    /// The labels of this task and its workers alone: all that its review's claims go
    /// by of a snapshot.
    pub(crate) fn alone(&self, task: &Task) -> Self {
        let labels = self.labels.get_key_value(task);
        let workers = of_task(&self.workers, task);
        Self {
            labels: labels
                .map(|(t, l)| (t.clone(), l.clone()))
                .into_iter()
                .collect(),
            workers: workers.map(|(w, h)| (w.clone(), h.clone())).collect(),
            ..Self::default()
        }
    }

    /// Whether [`Self::alone`] gives this.
    pub(crate) fn is_alone(&self, task: &Task, one: &Self) -> bool {
        self.labels.get(task) == one.labels.get(task)
            && of_task(&self.workers, task).eq(&one.workers)
    }

    fn hold(
        &mut self,
        key: &str,
        doc: &serde_json::Value,
        seat: Option<hgl_ai_kit::Seat>,
        why: &anyhow::Error,
    ) {
        use hgl_ai_kit::Seat;
        let why = format!("{key} cannot be read: {why}");
        self.faults.push(why.clone());
        // Its turns can name writers of any task. One bad turn hides no other.
        for turn in doc["turns"].as_array().into_iter().flatten() {
            let _ = self.record_turn(&turn["body"]);
        }
        let (task, role) = match seat {
            Some(Seat::Worker { role, repo, issue }) => (Task { repo, issue }, Some(role)),
            Some(Seat::Topic { repo, issue, .. }) => (Task { repo, issue }, None),
            // It is of no task, and the rules count the control seats. The
            // health check names it.
            Some(Seat::Control { .. }) | None => return,
        };
        if let Some(role) = role {
            self.workers.insert(task.worker(&role), shown(doc));
        }
        self.unread.entry(task).or_insert(why);
    }

    fn read(&mut self, doc: &serde_json::Value) -> anyhow::Result<()> {
        let parts = &doc["seat"];
        let seat = Seat::deserialize(doc)?;
        let mut history = History {
            cleared: seat.cleared,
            last_number: seat.voided.iter().copied().max().unwrap_or_default(),
            busy: doc["turn"].is_object(),
            ..History::default()
        };
        for ask in doc["asks"].as_array().into_iter().flatten() {
            if ask["kind"] == "question" {
                history.asks_owner = true;
            } else {
                history.busy = true;
            }
        }
        let bindings = seat.bindings.unwrap_or_default();
        for turn in seat.turns {
            self.record_turn(&turn["body"])?;
            if let Some(host) = turn["owed"]["host"].as_str()
                && turn["owed"].get("done").is_none()
            {
                // Voiding an unproven handover does not undo its --over.
                // A later turn on the same host can owe a round end of its own.
                if let Some(number) = turn["body"]["binding"].as_u64()
                    && bindings.iter().any(|entry| {
                        entry.binding.number > number && entry.left_work.as_deref() == Some(host)
                    })
                {
                    continue;
                }
                history.owed = Some(host.into());
            }
        }
        // A topic can carry writers from v2 just like a worker. Neither
        // a topic nor a control seat is itself a bound worker.
        for entry in &bindings {
            if !entry.wrote.is_empty() {
                let task: Task = serde_json::from_value(parts.clone())?;
                self.tasks
                    .entry(task)
                    .or_default()
                    .writers
                    .extend(entry.wrote.iter().cloned());
            }
        }
        if parts["kind"] != "worker" {
            return Ok(());
        }
        let worker: Worker = serde_json::from_value(parts.clone())?;
        for entry in bindings {
            let b = entry.binding;
            history.last_number = history.last_number.max(b.number);
            if !entry.void {
                anyhow::ensure!(
                    !seat.voided.contains(&b.number)
                        && history.written.insert(b.number, b.clone()).is_none(),
                    "conflicting worker bindings"
                );
                history.hosts.insert(b.host.clone());
            }
            if !entry.void
                && history
                    .current
                    .as_ref()
                    .is_none_or(|last| b.number > last.number)
            {
                anyhow::ensure!(
                    worker.role == "pin" || (b.account.is_some() && b.model.is_some()),
                    "incomplete worker binding"
                );
                history.observed = (!entry.released).then_some(b.number);
                history.current = Some(b);
            }
        }
        self.workers.insert(worker, history);
        Ok(())
    }

    pub fn record_turn(&mut self, body: &serde_json::Value) -> anyhow::Result<()> {
        if body["can_write"] == true {
            let task = turn_task(body)?;
            let writers = &mut self.tasks.entry(task).or_default().writers;
            if let Some(family) = body["family"].as_str() {
                writers.insert(family.into());
            }
            if let Some(wrote) = body.get("wrote") {
                writers.extend(serde_json::from_value::<Vec<String>>(wrote.clone())?);
            }
        }
        Ok(())
    }

    // A pending handover can still be refused. Both families must remain
    // independent until the bridge changes the binding in force.
    pub(crate) fn bindings(&self, worker: &Worker) -> impl Iterator<Item = &Binding> {
        self.workers
            .get(worker)
            .filter(|h| !h.cleared)
            .and_then(|h| h.current.as_ref())
            .into_iter()
            .chain(self.pending.get(worker))
    }

    /// A worker of an earlier lifetime holds nothing of this one. Its bridge
    /// may not have cleared it yet. `again`: this is not the task's first.
    pub(crate) fn set_aside(&mut self, task: &Task, prior: &BTreeMap<String, u64>, again: bool) {
        let own = self.workers.range_mut(task.worker("")..);
        for (w, h) in own.take_while(|(w, _)| w.task == *task) {
            h.again = again;
            if !h.cleared
                && prior
                    .get(&w.role)
                    .is_some_and(|last| h.last_number <= *last)
            {
                h.cleared = true;
                h.set_aside = true;
            }
        }
    }

    pub(crate) fn ask_open(&self, worker: &Worker) -> bool {
        self.tasks
            .get(&worker.task)
            .and_then(|work| work.asks.get(&worker.role))
            .is_some_and(|asks| !asks.is_empty())
    }

    /// The tasks that hold a place of `tasks_in_hand`: those with a worker,
    /// but for one that only waits for the owner's answer.
    pub fn in_hand(&self) -> BTreeSet<Task> {
        let mut tasks = self.staffed();
        tasks.retain(|t| !self.waits_for_owner(t));
        tasks
    }

    /// Whether the task waits for the owner's answer while nothing of it goes
    /// on: a worker of it asked, or a question of any seat holds it. A worker
    /// whose document cannot be read is in doubt, and so at work.
    pub(crate) fn waits_for_owner(&self, task: &Task) -> bool {
        let own = of_task(&self.workers, task).filter(|(_, h)| !h.cleared);
        let mut asks = self.asked.contains(task);
        for (_, h) in own {
            asks |= h.asks_owner;
        }
        asks && !self.at_work(task)
    }

    /// Whether a worker of the task runs a turn, waits for a build, a test run or
    /// a helper, or is about to be bound.
    pub(crate) fn at_work(&self, task: &Task) -> bool {
        let mut own = of_task(&self.workers, task);
        own.any(|(w, h)| !h.cleared && (h.busy || self.ask_open(w)))
            || of_task(&self.pending, task).next().is_some()
    }

    /// The tasks with a worker bound or about to be. The implementor's binding
    /// counts. A task that a control seat works has none, so there any worker
    /// but the pin updater's does.
    pub(crate) fn staffed(&self) -> BTreeSet<Task> {
        let control = |t: &Task| self.tasks.get(t).is_some_and(|w| w.control.is_some());
        let bound = self
            .workers
            .iter()
            .filter(|(_, h)| !h.cleared && h.current.is_some())
            .map(|(w, _)| w);
        bound
            .chain(self.pending.keys())
            .filter(|w| w.role == "impl" || (w.role != "pin" && control(&w.task)))
            .map(|w| &w.task)
            .filter(|t| !self.ended(t))
            .cloned()
            .collect()
    }

    /// Whether a pick for this task keeps room for its other reviews, though
    /// the task may hold no place: it can wait for the owner, or a control seat
    /// works it and no worker is bound yet. A pin update has none kept.
    pub(crate) fn worked(&self, task: &Task) -> bool {
        let control = self.tasks.get(task).is_some_and(|w| w.control.is_some());
        control || self.staffed().contains(task)
    }

    /// Those of these tasks that can go on to land. A pick keeps no room for
    /// the reviews of the others, which still hold the places they have.
    pub(crate) fn readable(&self, mut tasks: BTreeSet<Task>) -> BTreeSet<Task> {
        tasks.retain(|t| !self.unread.contains_key(t));
        tasks
    }

    /// Those of these tasks that a pick for `own` keeps review places for. A
    /// parked one takes its places again when it goes on.
    pub(crate) fn keeping(&self, tasks: BTreeSet<Task>, own: &Task) -> BTreeSet<Task> {
        let mut tasks = self.readable(tasks);
        tasks.retain(|t| t == own || self.stands.get(t) != Some(&Stand::Parked));
        tasks
    }

    pub(crate) fn ended(&self, task: &Task) -> bool {
        self.tasks.get(task).is_some_and(|w| w.ended)
    }

    pub(crate) fn waiting_for(&self, stage: &Worker) -> Option<&BTreeSet<crate::Offered>> {
        self.waiting_offers
            .get(&stage.task)
            .and_then(|roles| roles.get(&stage.role))
            .filter(|offers| !offers.is_empty())
    }
}

/// What a document that cannot be read still shows of its worker's place. What
/// is in doubt counts as taken.
fn shown(doc: &serde_json::Value) -> History {
    let list = |name: &str| doc[name].as_array().into_iter().flatten();
    let number = |entry: &serde_json::Value| entry["number"].as_u64();
    let garbled = !doc["bindings"].is_null() && !doc["bindings"].is_array();
    let last = list("bindings")
        .filter(|entry| entry["void"] != true)
        .max_by_key(|entry| number(entry).unwrap_or(u64::MAX));
    // The binding's own turns name its account as well.
    let bound = last.and_then(number);
    let turn = list("turns")
        .map(|turn| &turn["body"])
        .rfind(|body| bound.is_some() && body["binding"].as_u64() == bound);
    let text = |field: &str| {
        let own = last.and_then(|entry| entry[field].as_str());
        let own = own.or_else(|| turn.and_then(|body| body[field].as_str()));
        own.map(str::to_owned)
    };
    let current = (garbled || last.is_some()).then(|| Binding {
        // Below any that is reserved, whose place then counts too.
        number: bound.unwrap_or_default(),
        host: text("host").unwrap_or_default(),
        account: text("account"),
        model: text("model"),
        effort: last
            .and_then(|entry| entry["effort"].as_str())
            .map(str::to_owned),
    });
    let numbers = list("bindings").map(|entry| number(entry).unwrap_or(u64::MAX));
    let numbers = numbers.chain(list("voided").filter_map(serde_json::Value::as_u64));
    let released = last.is_some_and(|entry| entry["released"] == true);
    History {
        last_number: numbers
            .chain(garbled.then_some(u64::MAX))
            .max()
            .unwrap_or_default(),
        observed: bound.filter(|_| !released),
        hosts: current.iter().map(|b| b.host.clone()).collect(),
        cleared: doc["cleared"] == true,
        busy: true,
        current,
        ..History::default()
    }
}

#[derive(Clone, Default, Debug)]
pub(crate) struct Counts {
    pub(crate) hosts: BTreeMap<String, usize>,
    accounts: BTreeMap<String, usize>,
    models: BTreeMap<(String, String), usize>,
    account_holders: BTreeMap<String, BTreeSet<Worker>>,
    model_holders: BTreeMap<(String, String), BTreeSet<Worker>>,
}

impl Counts {
    fn add(&mut self, account: &str, model: &str) {
        *self.accounts.entry(account.into()).or_default() += 1;
        *self
            .models
            .entry((account.into(), model.into()))
            .or_default() += 1;
    }
    pub(crate) fn bind(&mut self, b: &Binding) {
        *self.hosts.entry(b.host.clone()).or_default() += 1;
        match (&b.account, &b.model) {
            (Some(login), Some(model)) => self.add(login, model),
            // Of a document that cannot be read.
            (Some(login), None) => *self.accounts.entry(login.clone()).or_default() += 1,
            (None, _) => (),
        }
    }
    pub(crate) fn bind_worker(&mut self, w: &Worker, b: &Binding) {
        self.bind(b);
        if let Some(login) = &b.account {
            self.account_holders
                .entry(login.clone())
                .or_default()
                .insert(w.clone());
            if let Some(model) = &b.model {
                self.model_holders
                    .entry((login.clone(), model.clone()))
                    .or_default()
                    .insert(w.clone());
            }
        }
    }
    pub(crate) fn account(&self, login: &str) -> usize {
        self.accounts.get(login).copied().unwrap_or_default()
    }
    pub(crate) fn model(&self, login: &str, model: &str) -> usize {
        self.models
            .get(&(login.into(), model.into()))
            .copied()
            .unwrap_or_default()
    }
    pub(crate) fn account_holders(&self, login: &str) -> Option<&BTreeSet<Worker>> {
        self.account_holders.get(login)
    }
    pub(crate) fn model_holders(&self, login: &str, model: &str) -> Option<&BTreeSet<Worker>> {
        self.model_holders.get(&(login.into(), model.into()))
    }
}

impl Pool<'_> {
    /// The places that control seats hold. No end of a task frees them.
    pub(crate) fn seats(&self) -> Counts {
        self.seats_but(None)
    }

    /// The same without the place of this one.
    pub(crate) fn seats_but(&self, without: Option<&str>) -> Counts {
        let mut counts = Counts::default();
        for seat in &self.rules.seat {
            if let (Some(account), Some(model)) = (&seat.account, &seat.model)
                && Some(seat.name.as_str()) != without
            {
                match self.snapshot.serves.get(&seat.name) {
                    Some(at) => counts.add(&at.account, &at.model),
                    None => counts.add(account, model),
                }
            }
        }
        counts
    }

    /// The places taken by all but this standing role.
    pub(crate) fn counts_but(&self, seat: &str) -> Counts {
        self.counted(self.seats_but(Some(seat)), None, &BTreeSet::new())
    }

    /// The places taken, without those of a worker that is to be replaced.
    pub(crate) fn counts(&self, replacing: Option<&Worker>, landed: &BTreeSet<Task>) -> Counts {
        self.counted(self.seats(), replacing, landed)
    }

    /// These places, and those of the workers.
    fn counted(
        &self,
        mut counts: Counts,
        replacing: Option<&Worker>,
        landed: &BTreeSet<Task>,
    ) -> Counts {
        let s = self.snapshot;
        for (w, h) in &s.workers {
            if Some(w) == replacing || h.cleared || s.ended(&w.task) || landed.contains(&w.task) {
                continue;
            }
            let Some(b) = &h.current else { continue };
            if w.helper() && !s.pending.contains_key(w) && !s.ask_open(w) {
                *counts.hosts.entry(b.host.clone()).or_default() += 1;
            } else {
                counts.bind_worker(w, b);
            }
        }
        for (w, b) in &s.pending {
            if !s.ended(&w.task)
                && !landed.contains(&w.task)
                && !s
                    .workers
                    .get(w)
                    .and_then(|h| h.current.as_ref())
                    .is_some_and(|current| current.number >= b.number)
            {
                counts.bind_worker(w, b);
            }
        }
        counts
    }

    pub(crate) fn check_admission(
        &self,
        task: &Task,
        active: &BTreeSet<Task>,
    ) -> Result<(), Refusal> {
        let staffed = self.snapshot.staffed();
        if active.contains(task) || staffed.contains(task) {
            return Err(Refusal::plain("task already held"));
        }
        let limit = self
            .rules
            .tasks_in_hand
            .ok_or_else(|| Refusal::wrong("no tasks_in_hand configured"))?;
        if limit == 0 {
            return Err(Refusal::new(
                crate::Cause::Pause,
                "dispatch paused (tasks_in_hand is zero)",
            ));
        }
        if active.len() >= limit {
            let mut why = format!("tasks in hand: {} of {limit}", active.len());
            if !active.is_empty() {
                let names = active.iter().map(|t| format!("{}#{}", t.repo, t.issue));
                why += &format!(" ({})", names.collect::<Vec<_>>().join(", "));
            }
            return Err(Refusal::limit(limit, why));
        }
        let repo = &task.repo;
        let Some(&limit) = self.rules.fleet.open_prs.get(repo) else {
            return Ok(());
        };
        let s = self.snapshot;
        // Reserve exact identities first. The state scans can see a link
        // on only one side. Each pair consumes one task and one open PR.
        let mut pulls = s.pulls.get(repo).cloned().unwrap_or_default();
        let open = pulls.len();
        // One that waits for the owner keeps its pull request, or its claim to one.
        let mut tasks: BTreeSet<_> = staffed
            .union(&s.slots)
            .filter(|t| t.repo == *repo && !s.ended(t) && !pulls.remove(&t.issue))
            .collect();
        if let Some(links) = s.pr_tasks.get(repo) {
            for (number, task) in links {
                if pulls.contains(number) && tasks.remove(task) {
                    pulls.remove(number);
                }
            }
        }
        tasks.retain(|t| !s.task_prs.get(t).is_some_and(|p| pulls.remove(p)));
        let count = open + tasks.len();
        if count >= limit {
            let why = format!(
                "cap reached: {repo} {count} of {limit} open pull requests, \
                 with the started tasks that have none yet"
            );
            return Err(if limit == 0 {
                Refusal::limit(limit, why)
            } else {
                Refusal::new(crate::Cause::RepoFull, why)
            });
        }
        Ok(())
    }
}

// A stage needs one model slot and one slot of its account. Keep residual
// capacity in both directions so a later, less flexible stage can displace
// a tentative choice without taking a place twice.
#[derive(Clone, Default)]
pub(crate) struct Room(BTreeMap<Node, BTreeMap<Node, usize>>);

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Node {
    Stage(Worker, usize),
    Model(String, String),
    Account(String),
    Free,
}

impl Room {
    fn edge(&mut self, from: Node, to: Node, capacity: usize) {
        self.0
            .entry(from)
            .or_default()
            .entry(to)
            .or_insert(capacity);
    }

    pub(crate) fn reserve(
        &mut self,
        rules: &crate::Rules,
        counts: &Counts,
        w: &Worker,
        options: &[Binding],
    ) -> bool {
        self.reserve_claim(rules, counts, w, 0, options).is_ok()
    }

    /// Reserve one slot for `w` (distinguished by `claim` when one stage holds
    /// separate claims per waiting account). On failure, returns the stages
    /// occupying the bottleneck accounts or models.
    pub(crate) fn reserve_claim(
        &mut self,
        rules: &crate::Rules,
        counts: &Counts,
        w: &Worker,
        claim: usize,
        options: &[Binding],
    ) -> Result<(), BTreeSet<Worker>> {
        use Node::*;
        let start = Stage(w.clone(), claim);
        for b in options {
            let (Some(login), Some(model)) = (&b.account, &b.model) else {
                continue;
            };
            let Some(row) = rules.accounts.get(login) else {
                continue;
            };
            let model_room = row
                .models
                .get(model)
                .map_or(usize::MAX, |l| l.workers)
                .saturating_sub(counts.model(login, model));
            let account_room = row
                .workers
                .unwrap_or(usize::MAX)
                .saturating_sub(counts.account(login));
            let offer = Model(login.clone(), model.clone());
            self.edge(start.clone(), offer.clone(), 1);
            self.edge(offer, Account(login.clone()), model_room);
            self.edge(Account(login.clone()), Free, account_room);
        }
        let mut parent = BTreeMap::new();
        let mut queue = std::collections::VecDeque::from([start.clone()]);
        while let Some(from) = queue.pop_front() {
            if from == Free {
                let mut child = Free;
                while child != start {
                    let prev = parent.remove(&child).expect("visited from start");
                    *self.0.get_mut(&prev).unwrap().get_mut(&child).unwrap() -= 1;
                    *self
                        .0
                        .entry(child)
                        .or_default()
                        .entry(prev.clone())
                        .or_default() += 1;
                    child = prev;
                }
                return Ok(());
            }
            for (to, &room) in self.0.get(&from).into_iter().flatten() {
                if room > 0 && !parent.contains_key(to) {
                    parent.insert(to.clone(), from.clone());
                    queue.push_back(to.clone());
                }
            }
        }
        let blockers = parent
            .into_keys()
            .filter_map(|node| match node {
                Stage(other, _) if other != *w => Some(other),
                _ => None,
            })
            .collect();
        Err(blockers)
    }
}
