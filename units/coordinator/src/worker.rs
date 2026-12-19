//! The read-only picker from routing/worker.rs. Each offer in the mix is
//! an ordered group of eligible accounts, in place of a standing seat pool.
use crate::{Complexity, Counts, Policy, Snapshot, Task, UsageRecord};
use hgl_ai_kit::Time;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
pub struct Worker {
    #[serde(flatten)]
    pub task: Task,
    pub role: String,
}

impl Worker {
    pub fn parts(&self) -> Value {
        json!({"kind":"worker","role":self.role,"repo":self.task.repo,"issue":self.task.issue})
    }
    pub(crate) fn helper(&self) -> bool {
        matches!(self.role.as_str(), "debug" | "test")
    }
    pub fn priority(&self) -> u8 {
        match self.role.as_str() {
            "review-final" => 0,
            role if review(role) => 1,
            "debug" | "test" => 2,
            _ => 3,
        }
    }
}

fn review(role: &str) -> bool {
    role == "review" || role.starts_with("review-")
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct Binding {
    pub number: u64,
    pub host: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

#[derive(Default, Debug, Deserialize)]
#[serde(default)]
pub struct Rules {
    pub tasks_in_hand: Option<usize>,
    pub accounts: BTreeMap<String, Account>,
    pub mix: Vec<Row>,
    pub fleet: Fleet,
    pub seat: Vec<Control>,
    pub dispatch_hold: Holds,
    pub usage_dispatch: Policy,
}

#[derive(Default, Debug, Deserialize)]
pub struct Fleet {
    #[serde(default)]
    pub open_prs: BTreeMap<String, usize>,
}

#[derive(Debug, Deserialize)]
pub struct Account {
    pub host: String,
    pub user: String,
    pub runtime: String,
    pub workers: Option<usize>,
    #[serde(default)]
    pub models: BTreeMap<String, Limit>,
}

#[derive(Debug, Deserialize)]
pub struct Limit {
    pub workers: usize,
}

#[derive(Debug, Deserialize)]
pub struct Row {
    pub role: String,
    pub class: Complexity,
    pub models: Vec<Offer>,
}

#[derive(Debug, Deserialize)]
pub struct Offer {
    pub model: String,
    pub accounts: Vec<String>,
}

#[derive(Debug, Deserialize)]
pub struct Control {
    pub name: String,
    pub account: Option<String>,
    pub model: Option<String>,
}

#[derive(Default, Debug, Deserialize)]
pub struct Holds {
    #[serde(default)]
    pub holds: Vec<Value>,
}

impl Holds {
    fn covers(&self, worker: &Worker, host: &str, login: Option<&str>) -> bool {
        // Rules owns expiry. Only the revision removing a hold releases it.
        self.holds.iter().any(|hold| {
            let target = &hold["covers"];
            match target["kind"].as_str() {
                Some("fleet") => true,
                Some("host") => target["host"] == host,
                Some("account") => target["account"].as_str() == login,
                Some("role") => target["role"] == worker.role,
                Some("task") => {
                    target["task"]["repo"] == worker.task.repo
                        && target["task"]["issue"] == worker.task.issue
                }
                Some("seat") => {
                    target["seat"]["kind"] == "worker"
                        && serde_json::from_value::<Worker>(target["seat"].clone())
                            .is_ok_and(|w| w == *worker)
                }
                _ => {
                    hold["seats"].as_array().is_none_or(Vec::is_empty)
                        && hold["host"].as_str().is_none_or(|h| h == host)
                }
            }
        })
    }
}

pub struct Pool<'a> {
    pub rules: &'a Rules,
    pub families: &'a BTreeMap<String, String>,
    pub snapshot: &'a Snapshot,
    pub usage: &'a [UsageRecord],
    pub now: Time,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Recommendation {
    pub binding: Binding,
    pub reason: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Request {
    /// First binding, or another ask of a helper already bound.
    Bind,
    /// An account ran out. Try the same model and runtime, then the runtime.
    Failover,
    /// A class change, or a build that the helper must see on this host.
    Rebind,
}

#[derive(Debug)]
struct Candidate {
    binding: Binding,
    continuity: u8,
    order: usize,
    used: f64,
    host_rank: (bool, bool, usize),
}

// First reviews must preserve an existing landing order. Failovers favor
// plans that let all tasks land, then runnable finals and whole tasks.
#[derive(Default, PartialEq, Eq, PartialOrd, Ord)]
struct ReviewCapacity {
    all_can_land: bool,
    protected_finals: usize,
    ready_tasks: usize,
    finals: usize,
    reviews: usize,
}

#[derive(Default)]
struct ReviewPlan {
    capacity: ReviewCapacity,
    // Tasks whose own remaining stages cannot fit even in isolation.
    blocked: BTreeSet<Task>,
}

impl ReviewPlan {
    fn check_progress(&self, before: &Self, task: &Task, failover: bool) -> Result<(), String> {
        if failover && self.capacity.all_can_land {
            return Ok(());
        }
        if self.capacity.protected_finals < before.capacity.protected_finals {
            return Err("reserved for a final review".into());
        }
        // A first review can use scarce room to finish its own task. If
        // it cannot, leave every other feasible review sequence intact.
        let trade = failover && !before.blocked.is_subset(&self.blocked);
        if self.blocked.contains(task)
            && let Some(lost) = self
                .blocked
                .difference(&before.blocked)
                .find(|lost| *lost != task || !trade)
        {
            return Err(format!(
                "would block reviews for {}#{}",
                lost.repo, lost.issue
            ));
        }
        if before.capacity.all_can_land && !self.capacity.all_can_land {
            return Err("would leave no order in which all tasks can land".into());
        }
        Ok(())
    }
}

impl Pool<'_> {
    fn family(&self, model: &str) -> Result<&str, String> {
        self.families
            .get(model)
            .map(String::as_str)
            .ok_or_else(|| format!("unknown family for {model}"))
    }

    fn writers(&self, task: &Task) -> Result<BTreeSet<String>, String> {
        let work = self.snapshot.tasks.get(task);
        let mut writers = work.map(|w| w.writers.clone()).unwrap_or_default();
        for binding in self.snapshot.bindings(&task.worker("impl")) {
            writers.insert(
                self.family(
                    binding
                        .model
                        .as_deref()
                        .ok_or("missing implementor model")?,
                )?
                .into(),
            );
        }
        if let Some(name) = work.and_then(|w| w.control.as_ref()) {
            let model = self
                .rules
                .seat
                .iter()
                .find(|s| s.name == *name)
                .and_then(|s| s.model.as_ref())
                .ok_or("missing control model")?;
            writers.insert(self.family(model)?.into());
        }
        Ok(writers)
    }

    /// Resolve eligibility before preference, including the role9 check from
    /// bridge/completion.rs. A refused candidate cannot win by its rank.
    fn pick(
        &self,
        w: &Worker,
        class: Complexity,
        request: Request,
        counts: &Counts,
        writers: &BTreeSet<String>,
        required_host: Option<&str>,
    ) -> Result<Vec<Binding>, String> {
        let history = self.snapshot.workers.get(w);
        if history.is_some_and(|h| h.cleared) {
            return Err("worker cleared".into());
        }
        let number = history
            .map_or(0, |h| h.last_number)
            .checked_add(1)
            .ok_or("no next binding number")?;
        let last = history.and_then(|h| h.current.as_ref());
        if request != Request::Bind && last.is_none() {
            return Err("no previous binding".into());
        }
        let owed = history.and_then(|h| h.owed.as_deref());
        let permitted =
            |host: &str| owed.is_none_or(|h| h == host) && required_host.is_none_or(|h| h == host);
        let load = |host: &str| counts.hosts.get(host).copied().unwrap_or_default();
        if w.role == "pin" {
            let host = self
                .rules
                .accounts
                .values()
                .map(|a| &a.host)
                .filter(|h| permitted(h) && !self.rules.dispatch_hold.covers(w, h, None))
                .min_by_key(|h| (load(h), *h))
                .ok_or("no host for pin")?;
            return Ok(vec![Binding {
                number,
                host: host.clone(),
                account: None,
                model: None,
            }]);
        }
        let offers = self
            .rules
            .mix
            .iter()
            .filter(|row| row.role == w.role && row.class == class)
            .flat_map(|row| &row.models);
        let mut eligible = Vec::new();
        let mut skipped = BTreeSet::new();
        for (order, offer) in offers.enumerate() {
            let model = &offer.model;
            for login in &offer.accounts {
                let candidate = || -> Result<Candidate, String> {
                    let account = self.rules.accounts.get(login).ok_or("unknown account")?;
                    let host = &account.host;
                    let family = self.family(model)?;
                    if review(&w.role) && writers.contains(family) {
                        return Err(format!("family {family} wrote the change"));
                    }
                    if !permitted(host) {
                        return Err(format!(
                            "host required: {}",
                            owed.or(required_host).unwrap_or_default()
                        ));
                    }
                    if self.rules.dispatch_hold.covers(w, host, Some(login)) {
                        return Err("dispatch hold".into());
                    }
                    let mut continuity = 0;
                    if let Some(old) = last {
                        if request == Request::Bind
                            && (old.account.as_ref() != Some(login)
                                || old.model.as_ref() != Some(model))
                        {
                            return Err("worker already bound elsewhere".into());
                        }
                        if request == Request::Failover {
                            if old.account.as_ref() == Some(login) {
                                return Err("spent binding".into());
                            }
                            let runtime = old
                                .account
                                .as_ref()
                                .and_then(|a| self.rules.accounts.get(a))
                                .map(|a| &a.runtime);
                            continuity = if runtime != Some(&account.runtime) {
                                2
                            } else {
                                u8::from(old.model.as_ref() != Some(model))
                            };
                        }
                    }
                    if account.workers.is_some_and(|n| counts.account(login) >= n) {
                        return Err("account limit".into());
                    }
                    if account
                        .models
                        .get(model)
                        .is_some_and(|l| counts.model(login, model) >= l.workers)
                    {
                        return Err(format!("model limit for {model}"));
                    }
                    let used = self
                        .rules
                        .usage_dispatch
                        .profile_usage(login, account, model, self.usage, self.now)?;
                    let familiar = self
                        .snapshot
                        .workers
                        .iter()
                        .any(|(other, h)| other.task == w.task && h.hosts.contains(host));
                    let host_rank = (
                        !familiar,
                        !last.is_some_and(|b| b.host == *host),
                        load(host),
                    );
                    let binding = Binding {
                        host: host.clone(),
                        model: Some(model.clone()),
                        account: Some(login.clone()),
                        number: if request == Request::Bind {
                            last.map_or(number, |b| b.number)
                        } else {
                            number
                        },
                    };
                    Ok(Candidate {
                        binding,
                        continuity,
                        order,
                        used,
                        host_rank,
                    })
                };
                match candidate() {
                    Ok(c) => eligible.push(c),
                    Err(why) => {
                        skipped.insert(format!("{login}: {why}"));
                    }
                }
            }
        }
        if eligible.is_empty() {
            let why = if skipped.is_empty() {
                "no mix".to_owned()
            } else {
                skipped.into_iter().collect::<Vec<_>>().join(", ")
            };
            return Err(format!("{} {class:?}: {why}", w.role));
        }
        eligible.sort_by(|a, b| {
            (a.continuity, a.order)
                .cmp(&(b.continuity, b.order))
                .then_with(|| a.used.total_cmp(&b.used))
                .then_with(|| {
                    (a.host_rank, &a.binding.host, &a.binding.account).cmp(&(
                        b.host_rank,
                        &b.binding.host,
                        &b.binding.account,
                    ))
                })
        });
        Ok(eligible.into_iter().map(|c| c.binding).collect())
    }

    pub fn recommend(
        &self,
        w: &Worker,
        class: Complexity,
        request: Request,
        host: Option<&str>,
    ) -> Result<Recommendation, String> {
        let s = self.snapshot;
        if s.ended(&w.task) {
            return Err("task ended".into());
        }
        if s.pending.contains_key(w) {
            return Err("binding pending".into());
        }
        if request != Request::Failover && w.helper() && s.ask_open(w) {
            return Err("earlier ask open".into());
        }
        let mut active = s.in_hand();
        if w.role == "impl" && request == Request::Bind {
            self.check_admission(&w.task, &active)?;
            active.insert(w.task.clone());
        }
        let counts = self.counts(w, &BTreeSet::new());
        let writers = match w.role.as_str() {
            "pin" => BTreeSet::new(),
            // Replace the prospective author. Actual writers survive a rebind.
            "impl" => s
                .tasks
                .get(&w.task)
                .map(|work| work.writers.clone())
                .unwrap_or_default(),
            _ => self.writers(&w.task)?,
        };
        let eligible = self.pick(w, class, request, &counts, &writers, host)?;
        // Preserve runnable finals and room to finish this task. Reserving
        // every future final after a cut can prevent any first review.
        let reviewing = review(&w.role) && active.contains(&w.task);
        let failover = reviewing && request == Request::Failover;
        let before = if reviewing && w.role != "review-final" {
            // counts(w) leaves room for the replacement. Until it takes
            // effect, other tasks still compete with the current reviewer.
            let mut occupied = counts.clone();
            for current in s.bindings(w) {
                occupied.bind(current);
            }
            let first_bind = request == Request::Bind && s.bindings(w).next().is_none();
            let mut prior =
                self.review_room(&active, w, class, &writers, &occupied, !first_bind)?;
            if first_bind {
                prior.capacity.all_can_land =
                    self.can_land_all(&active, w, class, &writers, None, &prior.blocked)?;
            }
            Some(prior)
        } else {
            None
        };
        let mut best = None;
        let mut refusal = String::new();
        for binding in eligible {
            let mut room = ReviewCapacity::default();
            if w.role == "impl" || reviewing {
                let mut after = counts.clone();
                after.bind(&binding);
                let mut authors = writers.clone();
                if w.role == "impl" {
                    authors.insert(
                        self.family(binding.model.as_deref().expect("model worker"))?
                            .into(),
                    );
                }
                let capacity = self
                    .review_room(&active, w, class, &authors, &after, true)
                    .and_then(|mut plan| {
                        if failover {
                            plan.capacity.ready_tasks = active.len() - plan.blocked.len();
                        }
                        if failover || before.as_ref().is_some_and(|p| p.capacity.all_can_land) {
                            plan.capacity.all_can_land = self.can_land_all(
                                &active,
                                w,
                                class,
                                &authors,
                                Some(&binding),
                                &plan.blocked,
                            )?;
                        }
                        if let Some(prior) = &before {
                            plan.check_progress(prior, &w.task, failover)?;
                        }
                        Ok(plan.capacity)
                    });
                match capacity {
                    Ok(score) => room = score,
                    Err(why) => {
                        if refusal.is_empty() {
                            refusal = why;
                        }
                        continue;
                    }
                }
            }
            let reason = match (&binding.account, &binding.model) {
                (Some(login), Some(model)) => format!(
                    "{} {class:?}: {model} on {login} at {} has room",
                    w.role, binding.host
                ),
                _ => format!("pin: least loaded host {}", binding.host),
            };
            let pick = Recommendation { binding, reason };
            if !reviewing {
                return Ok(pick);
            }
            // Keep the order from pick for ties.
            if best.as_ref().is_none_or(|(score, _)| room > *score) {
                best = Some((room, pick));
            }
        }
        best.map(|(_, pick)| pick).ok_or(refusal)
    }

    // Each task that can fit its own remaining stages can finish in turn.
    // Landing only releases capacity, so no ordering search is needed.
    fn can_land_all(
        &self,
        active: &BTreeSet<Task>,
        worker: &Worker,
        class: Complexity,
        authors: &BTreeSet<String>,
        binding: Option<&Binding>,
        blocked: &BTreeSet<Task>,
    ) -> Result<bool, String> {
        let mut remaining = active.len();
        let mut waiting = blocked.clone();
        while !waiting.is_empty() && waiting.len() < remaining {
            remaining = waiting.len();
            let landed = active.difference(&waiting).cloned().collect();
            let mut counts = self.counts(worker, &landed);
            if let Some(binding) = binding
                && waiting.contains(&worker.task)
            {
                counts.bind(binding);
            }
            waiting = self
                .review_room(&waiting, worker, class, authors, &counts, binding.is_some())?
                .blocked;
        }
        Ok(waiting.is_empty())
    }

    fn review_room(
        &self,
        active: &BTreeSet<Task>,
        candidate: &Worker,
        class: Complexity,
        authors: &BTreeSet<String>,
        counts: &Counts,
        candidate_charged: bool,
    ) -> Result<ReviewPlan, String> {
        let s = self.snapshot;
        let task = &candidate.task;
        let mut stages = Vec::new();
        let mut awaiting_review = BTreeSet::new();
        let mut plan = ReviewPlan::default();
        let reviewing = review(&candidate.role);
        for t in active {
            let class = if t == task {
                class
            } else {
                s.tasks
                    .get(t)
                    .and_then(|w| w.class)
                    .ok_or_else(|| format!("missing class for {}#{}", t.repo, t.issue))?
            };
            let writers = if t == task {
                authors.clone()
            } else {
                self.writers(t)?
            };
            // A class change does not release a bound or pending reviewer.
            let current = s
                .workers
                .keys()
                .chain(s.pending.keys())
                .filter(|w| w.task == *t && review(&w.role) && s.bindings(w).next().is_some())
                .map(|w| &w.role);
            let roles: BTreeSet<_> = self
                .rules
                .mix
                .iter()
                .filter(|r| review(&r.role) && r.class == class)
                .map(|r| &r.role)
                .chain(current)
                .collect();
            let mut own_room = crate::cap::Room::default();
            for role in roles {
                let w = t.worker(role);
                // Before a first bind the candidate still needs a slot,
                // including in later passes after other tasks land.
                if candidate_charged && w == *candidate {
                    continue;
                }
                let mut bound = false;
                for b in s.bindings(&w) {
                    bound = true;
                    let model = b.model.as_deref().ok_or("missing review model")?;
                    if writers.contains(self.family(model)?) {
                        return Err(format!("{role}: {model} no longer independent"));
                    }
                }
                if !bound {
                    if role != "review-final" {
                        awaiting_review.insert(t);
                    }
                    let options = self.pick(&w, class, Request::Bind, counts, &writers, None);
                    // A global count can hide the loss of one task's only
                    // review pair. Match its stages against the same limits.
                    if reviewing
                        && !options
                            .as_ref()
                            .is_ok_and(|choices| own_room.reserve(self.rules, counts, &w, choices))
                    {
                        plan.blocked.insert(t.clone());
                    }
                    stages.push((w, writers.clone(), options));
                }
            }
        }
        stages.sort_by_key(|(w, ..)| (w.priority(), awaiting_review.contains(&w.task)));
        let mut room = crate::cap::Room::default();
        let score = &mut plan.capacity;
        for (w, writers, options) in stages {
            let context = format!(
                "{}#{} {} needs an independent family outside {:?}",
                w.task.repo, w.task.issue, w.role, writers
            );
            let available = options.and_then(|options| {
                room.reserve(self.rules, counts, &w, &options)
                    .then_some(())
                    .ok_or_else(|| "no room in limits".into())
            });
            match available {
                Err(why) if candidate.role == "impl" => return Err(format!("{context}: {why}")),
                Err(_) => continue,
                Ok(()) if w.role == "review-final" => {
                    score.finals += 1;
                    if !awaiting_review.contains(&w.task) {
                        score.protected_finals += 1;
                    }
                }
                Ok(()) => score.reviews += 1,
            }
        }
        Ok(plan)
    }
}

impl Worker {
    pub fn address(&self) -> String {
        format!("worker.{}.{}", self.role, self.task.key())
    }
}

impl Task {
    // key-token.v1 until the kit exposes its encoder (#2493).
    pub(crate) fn key(&self) -> String {
        use std::fmt::Write;
        let mut key = String::new();
        for byte in self.repo.bytes() {
            if byte.is_ascii_alphanumeric() || byte == b'-' {
                key.push(char::from(byte));
            } else {
                write!(key, "_{byte:02x}").unwrap();
            }
        }
        format!("{key}.{}", self.issue)
    }
}

/// Resolve simultaneous first binds in landing order. A later choice sees
/// each reservation made before it, even while the bridge has yet to answer.
pub fn plan(
    pool: &Pool<'_>,
    mut ready: Vec<(Worker, Complexity)>,
) -> Vec<(Worker, Result<Recommendation, String>)> {
    let mut snapshot = pool.snapshot.clone();
    ready.sort_by_key(|(w, _)| w.priority());
    ready
        .into_iter()
        .map(|(worker, class)| {
            let result = Pool {
                snapshot: &snapshot,
                ..*pool
            }
            .recommend(&worker, class, Request::Bind, None);
            if let Ok(pick) = &result {
                snapshot
                    .pending
                    .insert(worker.clone(), pick.binding.clone());
                snapshot.tasks.entry(worker.task.clone()).or_default().class = Some(class);
            }
            (worker, result)
        })
        .collect()
}
